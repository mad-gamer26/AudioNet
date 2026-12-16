//! A local route that feeds one of this Mac's microphones into the AudioNet
//! virtual microphone, so a call app that picked "AudioNet" as its microphone
//! hears the person speaking as well as whatever stream is playing into it.
//!
//! Capture → resample to the virtual mic's 48 kHz stereo → mixed in by the
//! virtual-mic writer (which already sums every source feeding it). macOS
//! only, and only when the virtual mic is installed. "Pick a mic each time":
//! nothing is remembered; [`start`] replaces any monitor already running and
//! [`stop`] (or quitting the app) ends it.

use std::collections::VecDeque;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use audionet_audio::render::RenderSource;
use audionet_audio::ring::RingConsumer;
use audionet_engine::adapt::StreamAdapter;

use crate::audio::{NodeAudio, OpenCapture, StreamGuard};
use crate::coreaudio_virtmic;
use crate::cpal_audio::CpalNodeAudio;

/// The virtual microphone's fixed format.
const OUT_CHANNELS: usize = 2;
const OUT_RATE: u32 = 48_000;
/// Buffered audio is capped so latency and clock drift stay bounded: on
/// overflow the oldest frames are dropped, on underflow silence is emitted.
/// 50 ms is comfortable for speech on a call without adding much delay.
const MAX_FIFO_FRAMES: usize = OUT_RATE as usize / 20;

static MONITOR: Mutex<Option<Box<dyn StreamGuard>>> = Mutex::new(None);

/// The gain applied to the microphone as it is sent, as the bits of an `f32`
/// in `0.0..=1.0` (the UI sets it in 5 % steps). It lives on past `stop` so
/// the chosen level is kept for the next time the microphone is sent; it is
/// read afresh on every render, so a change takes effect at once.
static MIC_VOLUME: AtomicU32 = AtomicU32::new(1.0f32.to_bits());

/// Sets the volume of the microphone being sent into the virtual microphone,
/// `0.0` (silent) to `1.0` (full). Takes effect immediately, whether or not a
/// monitor is running.
pub fn set_volume(volume: f32) {
    MIC_VOLUME.store(volume.clamp(0.0, 1.0).to_bits(), Ordering::Relaxed);
}

/// Whether the sent microphone is muted — silence, but the route stays open.
/// Independent of the volume, so unmuting restores the chosen level.
static MIC_MUTED: AtomicBool = AtomicBool::new(false);

/// Mutes or unmutes the microphone being sent into the virtual microphone,
/// without changing its volume. Takes effect immediately.
pub fn set_muted(muted: bool) {
    MIC_MUTED.store(muted, Ordering::Relaxed);
}

/// Starts feeding `source_id` (an `input:` id from `local_audio`) into the
/// virtual microphone, replacing any monitor already running.
pub fn start(source_id: &str) -> Result<(), String> {
    if !coreaudio_virtmic::is_installed() {
        return Err("Install AudioNet in Settings first.".into());
    }
    let capture = CpalNodeAudio.open_source(source_id)?;
    let bridge = MicBridge::new(capture)?;
    let (guard, _description) = coreaudio_virtmic::open(Box::new(bridge))?;
    // Install the new guard; dropping the old one stops the previous monitor.
    *MONITOR.lock().unwrap_or_else(|e| e.into_inner()) = Some(guard);
    Ok(())
}

/// Stops the running monitor, if any.
pub fn stop() {
    *MONITOR.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

/// Whether a microphone is currently being fed into the virtual microphone.
pub fn is_running() -> bool {
    MONITOR.lock().map(|s| s.is_some()).unwrap_or(false)
}

/// Bridges a capture stream to the virtual microphone's render pulls: the
/// capture callback fills a ring at the device's rate; `render` (on the
/// writer thread, not a real-time device callback) drains it through the
/// resampler into 48 kHz stereo.
struct MicBridge {
    consumer: RingConsumer,
    channels: usize,
    adapter: StreamAdapter,
    read_buf: Vec<f32>,
    block_frames: usize,
    fifo: VecDeque<f32>,
    // Keeps the capture stream open for the monitor's lifetime.
    _capture: Box<dyn StreamGuard>,
}

impl MicBridge {
    fn new(capture: OpenCapture) -> Result<MicBridge, String> {
        let channels = capture.consumer.channels().max(1);
        // 40 ms blocks, as the send path uses.
        let block_frames = (capture.sample_rate / 100) as usize * 4;
        let adapter = StreamAdapter::new(capture.sample_rate, channels, block_frames)?;
        // Room for the cap plus one resampled block, so `render` never grows
        // (and so never allocates) the fifo.
        let capacity = (MAX_FIFO_FRAMES + block_frames * 2) * OUT_CHANNELS;
        Ok(MicBridge {
            consumer: capture.consumer,
            channels,
            adapter,
            read_buf: vec![0.0; block_frames * channels],
            block_frames,
            fifo: VecDeque::with_capacity(capacity),
            _capture: capture.guard,
        })
    }
}

impl RenderSource for MicBridge {
    fn prepare(
        &mut self,
        _device_rate: u32,
        _channels: usize,
        _max_frames: usize,
    ) -> Result<(), String> {
        // The virtual microphone is always 48 kHz stereo; nothing to set up.
        Ok(())
    }

    fn render(&mut self, out: &mut [f32], _now_ns: u64) {
        let MicBridge {
            consumer,
            channels,
            adapter,
            read_buf,
            block_frames,
            fifo,
            ..
        } = self;
        let cap = MAX_FIFO_FRAMES * OUT_CHANNELS;
        // Pull whatever the microphone has captured, resample it to 48 kHz
        // stereo and buffer it, until there is enough to fill this request.
        while fifo.len() < out.len() {
            let frames = consumer.available_frames().min(*block_frames);
            if frames == 0 {
                break;
            }
            let got = consumer.read(&mut read_buf[..frames * *channels]);
            if got == 0 {
                break;
            }
            adapter.process(&read_buf[..got * *channels], |s| {
                fifo.extend(s.iter().copied())
            });
            if fifo.len() > cap {
                let drop = fifo.len() - cap;
                fifo.drain(..drop);
            }
        }
        // Fill the output at the chosen volume; silence whatever the
        // microphone has not supplied.
        let gain = if MIC_MUTED.load(Ordering::Relaxed) {
            0.0
        } else {
            f32::from_bits(MIC_VOLUME.load(Ordering::Relaxed))
        };
        for sample in out.iter_mut() {
            *sample = fifo.pop_front().unwrap_or(0.0) * gain;
        }
    }
}
