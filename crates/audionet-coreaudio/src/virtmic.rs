//! Feeds the AudioNet virtual-microphone driver on macOS.
//!
//! The driver (apps/macos-driver) publishes an input-only "AudioNet" device
//! whose audio comes from a POSIX shared-memory ring. This module is the
//! writer: when a stream is played to the virtual microphone, its audio is
//! mixed here and written into that ring, so other apps capture it as a
//! microphone. The layout mirrors apps/macos-driver/audionet_shm.h exactly.
//!
//! One background thread owns the ring and mixes every stream routed to the
//! microphone. It blocks when nothing is routed (the microphone then falls
//! silent, which the driver handles), and paces itself to the audio clock
//! when streams are active.
//!
//! This is unsafe, Core Audio-adjacent code, so it lives here rather than in
//! the node crate (which forbids `unsafe`). It exposes a safe API: a
//! [`VirtMicHandle`] that stops its stream when dropped.

use audionet_audio::clock;
use audionet_audio::render::RenderSource;
use std::ffi::CStr;
use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant};

const SHM_NAME: &CStr = c"/audionet-mic";
const MAGIC: u32 = 0x414E_4D31; // 'ANM1'
const VERSION: u32 = 1;
const RATE: u32 = 48_000;
const CHANNELS: usize = 2;
const RING_FRAMES: usize = 48_000;
const RING_SAMPLES: usize = RING_FRAMES * CHANNELS;
/// One write is 10 ms; also the largest `render` request we make.
const CHUNK: usize = (RATE as usize) / 100;

/// The installed driver bundle; the virtual microphone only exists when it
/// is present.
pub const DRIVER_PATH: &str = "/Library/Audio/Plug-Ins/HAL/AudioNet.driver";

/// Mirrors `audionet_shm_t` in apps/macos-driver/audionet_shm.h. Shared
/// across processes, so the layout is a fixed ABI.
#[repr(C)]
struct Shm {
    magic: u32,
    version: u32,
    sample_rate: u32,
    channels: u32,
    ring_frames: u32,
    _pad: u32,
    write_frame: u64,
    host_time: u64,
    writer_epoch: u64,
    _reserved: [u64; 5],
    samples: [f32; RING_SAMPLES],
}

/// Is the driver installed? The virtual microphone is offered only then.
pub fn is_installed() -> bool {
    Path::new(DRIVER_PATH).exists()
}

/// A command to the writer thread.
enum Cmd {
    Add(u64, Box<dyn RenderSource>),
    Remove(u64),
}

static WRITER: Mutex<Option<Sender<Cmd>>> = Mutex::new(None);
static NEXT_ID: AtomicU64 = AtomicU64::new(1);

/// A running stream into the virtual microphone. Dropping it stops that
/// stream; the microphone falls silent when the last one is dropped.
#[derive(Debug)]
pub struct VirtMicHandle {
    id: u64,
    tx: Sender<Cmd>,
}

impl Drop for VirtMicHandle {
    fn drop(&mut self) {
        let _ = self.tx.send(Cmd::Remove(self.id));
    }
}

/// Starts playing `source` into the virtual microphone.
pub fn open(mut source: Box<dyn RenderSource>) -> Result<VirtMicHandle, String> {
    if !is_installed() {
        return Err("Install the AudioNet microphone in Settings first.".into());
    }
    source.prepare(RATE, CHANNELS, CHUNK)?;
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);

    let tx = {
        let mut writer = WRITER.lock().unwrap_or_else(|e| e.into_inner());
        if writer.is_none() {
            let shm = ShmWriter::create()?;
            let (tx, rx) = channel();
            std::thread::Builder::new()
                .name("audionet-virtmic".into())
                .spawn(move || writer_loop(shm, rx))
                .map_err(|e| format!("could not start the virtual microphone: {e}"))?;
            *writer = Some(tx);
        }
        writer.as_ref().unwrap().clone()
    };

    tx.send(Cmd::Add(id, source))
        .map_err(|_| "the virtual microphone stopped".to_owned())?;
    Ok(VirtMicHandle { id, tx })
}

/// A mapped writable view of the shared ring. The raw pointer is only ever
/// touched by the one writer thread that owns this value.
struct ShmWriter(*mut Shm);
// SAFETY: the pointer is used solely by the thread this value is moved into.
unsafe impl Send for ShmWriter {}

impl ShmWriter {
    fn create() -> Result<ShmWriter, String> {
        Self::create_named(SHM_NAME)
    }

    fn create_named(name: &CStr) -> Result<ShmWriter, String> {
        let size = std::mem::size_of::<Shm>();
        // SAFETY: standard POSIX shared-memory setup; every call is checked.
        unsafe {
            let mut fd = libc::shm_open(
                name.as_ptr(),
                libc::O_CREAT | libc::O_RDWR,
                0o666 as libc::c_uint,
            );
            if fd < 0 {
                return Err("could not create the virtual microphone channel".into());
            }
            // A fresh object has size 0 and is sized once. macOS rounds a
            // shm object's size up to a whole page, so a reopened object
            // reports MORE than `size` (e.g. 384088 bytes becomes 393216);
            // that is the same, usable ring and must be kept as is, so a
            // relaunch (or a leftover from a past run) continues on the very
            // same object. Recreating it whenever the reported size is not
            // exactly `size` would unlink and remake it on every launch,
            // orphaning the driver's existing mapping (it would keep reading a
            // dead object and the microphone would be silent until the driver
            // was reloaded). Only an object genuinely too small — an older,
            // smaller layout — is removed and remade fresh.
            let mut st: libc::stat = std::mem::zeroed();
            if libc::fstat(fd, &mut st) != 0 {
                libc::close(fd);
                return Err("could not size the virtual microphone channel".into());
            }
            let have = st.st_size as usize;
            if have < size {
                if have != 0 {
                    libc::close(fd);
                    libc::shm_unlink(name.as_ptr());
                    fd = libc::shm_open(
                        name.as_ptr(),
                        libc::O_CREAT | libc::O_RDWR,
                        0o666 as libc::c_uint,
                    );
                    if fd < 0 {
                        return Err("could not create the virtual microphone channel".into());
                    }
                }
                if libc::ftruncate(fd, size as libc::off_t) != 0 {
                    libc::close(fd);
                    return Err("could not size the virtual microphone channel".into());
                }
            }
            // World-readable so coreaudiod (the _coreaudio user) can read it.
            libc::fchmod(fd, 0o666 as libc::mode_t);
            let p = libc::mmap(
                std::ptr::null_mut(),
                size,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd,
                0,
            );
            libc::close(fd); // the mapping outlives the descriptor
            if p == libc::MAP_FAILED {
                return Err("could not map the virtual microphone channel".into());
            }
            let shm = p as *mut Shm;
            // Initialise the header on a fresh or incompatible object; keep a
            // compatible one as it is, so a relaunch continues seamlessly.
            if (*shm).magic != MAGIC || (*shm).ring_frames != RING_FRAMES as u32 {
                std::ptr::write_bytes(p as *mut u8, 0, size);
                (*shm).version = VERSION;
                (*shm).sample_rate = RATE;
                (*shm).channels = CHANNELS as u32;
                (*shm).ring_frames = RING_FRAMES as u32;
            }
            (*shm).writer_epoch = (*shm).writer_epoch.wrapping_add(1);
            // Publish the header last.
            atomic_u32(&(*shm).magic).store(MAGIC, Ordering::Release);
            Ok(ShmWriter(shm))
        }
    }

    /// Writes one chunk of interleaved stereo frames into the ring.
    fn write(&self, mix: &[f32]) {
        let frames = mix.len() / CHANNELS;
        // SAFETY: self.0 is a valid mapping for the life of this thread.
        unsafe {
            let shm = self.0;
            let wf = atomic_u64(&(*shm).write_frame);
            let w = wf.load(Ordering::Relaxed);
            let samples = (*shm).samples.as_mut_ptr();
            for i in 0..frames {
                let slot = (((w + i as u64) % RING_FRAMES as u64) as usize) * CHANNELS;
                *samples.add(slot) = mix[i * CHANNELS];
                *samples.add(slot + 1) = mix[i * CHANNELS + 1];
            }
            atomic_u64(&(*shm).host_time).store(mach_now(), Ordering::Relaxed);
            // Release so the driver sees the samples before the new count.
            wf.store(w + frames as u64, Ordering::Release);
        }
    }
}

fn apply(cmd: Cmd, sources: &mut Vec<(u64, Box<dyn RenderSource>)>) {
    match cmd {
        Cmd::Add(id, src) => sources.push((id, src)),
        Cmd::Remove(id) => sources.retain(|(i, _)| *i != id),
    }
}

fn writer_loop(shm: ShmWriter, rx: Receiver<Cmd>) {
    let mut sources: Vec<(u64, Box<dyn RenderSource>)> = Vec::new();
    let mut mix = vec![0.0f32; CHUNK * CHANNELS];
    let mut scratch = vec![0.0f32; CHUNK * CHANNELS];
    let mut anchor = Instant::now();
    let mut produced: u64 = 0;

    loop {
        if sources.is_empty() {
            // Idle: block with no CPU until something is routed. The driver
            // sees the ring go stale and plays silence meanwhile.
            match rx.recv() {
                Ok(cmd) => apply(cmd, &mut sources),
                Err(_) => return, // every sender dropped (process shutting down)
            }
            while let Ok(cmd) = rx.try_recv() {
                apply(cmd, &mut sources);
            }
            if sources.is_empty() {
                continue;
            }
            anchor = Instant::now();
            produced = 0;
        } else {
            while let Ok(cmd) = rx.try_recv() {
                apply(cmd, &mut sources);
            }
            if sources.is_empty() {
                continue;
            }
        }

        // Mix every routed stream at the audio clock.
        for m in mix.iter_mut() {
            *m = 0.0;
        }
        let now = clock::now_ns();
        for (_, src) in sources.iter_mut() {
            for s in scratch.iter_mut() {
                *s = 0.0;
            }
            src.render(&mut scratch, now);
            for (m, s) in mix.iter_mut().zip(scratch.iter()) {
                *m += *s;
            }
        }
        for m in mix.iter_mut() {
            *m = m.clamp(-1.0, 1.0);
        }
        shm.write(&mix);

        // Pace to real time.
        produced += CHUNK as u64;
        let due = Duration::from_nanos(produced * 1_000_000_000 / RATE as u64);
        let elapsed = anchor.elapsed();
        if due > elapsed {
            std::thread::sleep(due - elapsed);
        }
    }
}

/// Views a shared `u64` field as an atomic for cross-process ordering.
#[inline]
fn atomic_u64(field: &u64) -> &AtomicU64 {
    // SAFETY: AtomicU64 has the same layout as u64; the field is suitably
    // aligned, and both processes only ever touch it atomically.
    unsafe { &*(field as *const u64 as *const AtomicU64) }
}

#[inline]
fn atomic_u32(field: &u32) -> &AtomicU32 {
    // SAFETY: as atomic_u64, for the header's magic word.
    unsafe { &*(field as *const u32 as *const AtomicU32) }
}

/// mach_absolute_time, the clock the driver compares against for freshness
/// (its ticks, not nanoseconds). Declared directly: libc's wrapper is
/// deprecated and we want no `mach2` dependency.
#[inline]
fn mach_now() -> u64 {
    unsafe extern "C" {
        fn mach_absolute_time() -> u64;
    }
    // SAFETY: a plain read of the mach timebase counter.
    unsafe { mach_absolute_time() }
}

#[cfg(test)]
mod tests {
    use super::ShmWriter;
    use std::ffi::CStr;

    /// Regression: opening a channel that already exists must keep the very
    /// same shm object, not recreate it. macOS page-rounds a shm object's
    /// size, so `fstat` reports more than `sizeof(Shm)` on reopen; a naive
    /// "size must equal sizeof" check used to unlink and remake the object on
    /// every relaunch, which orphaned the driver's existing mapping and left
    /// the microphone silent until the driver was reloaded. The object's
    /// inode must be stable across reopens.
    #[test]
    fn reopening_an_existing_channel_reuses_the_same_object() {
        let name: &CStr = c"/audionet-mic-test";
        // SAFETY: just removing any stale test object by name.
        unsafe { libc::shm_unlink(name.as_ptr()) };

        // The inode of the named object, to tell reuse from recreation.
        fn inode_of(name: &CStr) -> u64 {
            // SAFETY: opens the named object read-only and reads its inode; it
            // exists because create_named made it.
            unsafe {
                let fd = libc::shm_open(name.as_ptr(), libc::O_RDONLY, 0);
                assert!(fd >= 0, "the channel was not created");
                let mut st: libc::stat = std::mem::zeroed();
                assert_eq!(libc::fstat(fd, &mut st), 0);
                libc::close(fd);
                st.st_ino as u64
            }
        }

        let first = ShmWriter::create_named(name);
        assert!(first.is_ok(), "first create failed: {:?}", first.err());
        let first_inode = inode_of(name);

        let second = ShmWriter::create_named(name);
        assert!(
            second.is_ok(),
            "reopening the existing channel failed: {:?}",
            second.err()
        );
        let second_inode = inode_of(name);

        assert_eq!(
            first_inode, second_inode,
            "the channel was recreated (new inode), which would orphan the driver's mapping"
        );

        // SAFETY: remove the throwaway object the test created.
        unsafe { libc::shm_unlink(name.as_ptr()) };
    }
}
