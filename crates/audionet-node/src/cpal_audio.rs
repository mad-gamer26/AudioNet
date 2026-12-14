//! [`NodeAudio`] for macOS, Linux and other non-Windows platforms, using
//! cpal (Core Audio on macOS, PipeWire/ALSA on Linux, AAudio on Android).
//!
//! On Android only the devices an app can use are offered, named by what
//! they are ([`crate::android_names`]), after the system's own choice of
//! microphone and output (cpal's default device, id `-1`).
//!
//! Source ids are `input:<cpal device id>`, and on macOS also
//! `loopback:<cpal device id>` for what an output device plays (system
//! audio); destination ids are `output:<cpal device id>`.
//!
//! macOS system audio: an input stream on an output device makes cpal
//! create a Core Audio process tap of every process's output to that device
//! (unmuted: the sound still plays) inside a private aggregate device
//! (macOS 14.2 or later). macOS asks once for "System Audio Recording"
//! permission; until it is given the tap delivers silence. Like Windows
//! loopback, this includes what AudioNet itself plays on that device.
//! With "mute this Mac's sound while it is streamed" on, the stream's
//! thread also holds an [`audionet_coreaudio::OutputMute`] on the device
//! (AudioNet's own muting tap; the system volume and mute are untouched).
//!
//! Real-time rules: the cpal data callbacks only write into / read from the
//! bounded rings and the playout (no allocation, locks or I/O). Each stream
//! lives on its own thread because cpal streams are not `Send` on every
//! platform; the thread builds the stream, keeps it alive, and exits when
//! its guard is dropped.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::JoinHandle;
use std::time::Duration;

use audionet_audio::clock;
use audionet_audio::render::RenderSource;
use audionet_audio::ring::audio_ring;
use audionet_protocol::signal::{
    ControlAction, DestinationInfo, EndpointControl, SourceInfo, SourceType,
};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};

#[cfg(target_os = "macos")]
use crate::audio;
use crate::audio::{
    FORMAT_CHANGED, MICROPHONE_CHANGED, NodeAudio, OpenCapture, StreamGuard, StreamUse,
};

#[derive(Debug, Default)]
pub struct CpalNodeAudio;

struct ThreadGuard {
    stop: Arc<AtomicBool>,
    failure: Arc<Mutex<Option<String>>>,
    /// Underruns and overruns the platform reported and recovered from.
    glitches: Arc<AtomicU64>,
    thread: Option<JoinHandle<()>>,
    /// Android's "Microphone" capture: the generation of the chosen
    /// microphone it records from (it switches when the choice changes).
    microphone: Option<Arc<AtomicU64>>,
}

impl StreamGuard for ThreadGuard {
    fn failure(&mut self) -> Option<String> {
        if self
            .microphone
            .as_ref()
            .is_some_and(|g| g.load(Relaxed) != MICROPHONE_GENERATION.load(Relaxed))
        {
            return Some(MICROPHONE_CHANGED.into());
        }
        self.failure.lock().ok().and_then(|mut f| f.take())
    }

    fn device_glitches(&self) -> u64 {
        self.glitches.load(Relaxed)
    }
}

/// An open stream: it closes before its [`StreamUse`] ends (fields drop in
/// order).
struct CountedGuard {
    stream: ThreadGuard,
    _use: StreamUse,
}

impl StreamGuard for CountedGuard {
    fn failure(&mut self) -> Option<String> {
        self.stream.failure()
    }

    fn device_glitches(&self) -> u64 {
        self.stream.device_glitches()
    }
}

impl Drop for ThreadGuard {
    fn drop(&mut self) {
        self.stop.store(true, Relaxed);
        if let Some(t) = self.thread.take() {
            t.thread().unpark();
            let _ = t.join();
        }
    }
}

/// The audio host, one for the whole process.
///
/// cpal's PulseAudio host is a connection to the sound server whose thread
/// never ends, even when the host is dropped: a new host for each look at
/// the devices (every 5 seconds) leaked a connection each time. Measured on
/// Linux: 65 open connections and 69 threads after six minutes, and
/// PulseAudio, at its limit of 64 clients, then refused every program's
/// new connection ("Too many connections"), AudioNet's included.
static HOST: Mutex<Option<Arc<cpal::Host>>> = Mutex::new(None);

fn host() -> Arc<cpal::Host> {
    let mut host = HOST.lock().unwrap_or_else(|e| e.into_inner());
    Arc::clone(host.get_or_insert_with(|| Arc::new(cpal::default_host())))
}

/// Forgets the audio host; the next [`host`] connects again. Streams open
/// now keep the connection they were built on.
fn reset_host() {
    HOST.lock().unwrap_or_else(|e| e.into_inner()).take();
}

/// Linux: whether AudioNet fell back to ALSA (no sound server when it
/// started) and a PulseAudio (or PipeWire) server is there now.
fn sound_server_appeared(host: &cpal::Host) -> bool {
    #[cfg(target_os = "linux")]
    if host.id() != cpal::HostId::PulseAudio {
        return cpal::available_hosts().contains(&cpal::HostId::PulseAudio);
    }
    let _ = host;
    false
}

/// Whether a device is one of the private aggregate devices this process
/// makes on macOS while it streams: cpal's for recording what an output
/// plays ("Cpal loopback aggregate PID.N") and AudioNet's own for muting an
/// output (`audionet-coreaudio`, "AudioNet output mute"). Core Audio lists a
/// private aggregate to the process that made it, so without this they
/// would be offered as sources and outputs while a stream runs.
fn is_own_aggregate(uid: &str, name: &str) -> bool {
    uid.starts_with("com.cpal.LoopbackRecordAggregateDevice.")
        || uid.starts_with("org.audionet.output-mute.")
        || name.starts_with("Cpal loopback aggregate")
        || name == "AudioNet output mute"
}

fn device_name(d: &cpal::Device) -> String {
    d.description()
        .map(|desc| desc.name().to_owned())
        .unwrap_or_else(|_| "Unnamed device".into())
}

/// The configuration a stream opens `device` with: its own format, and on
/// PulseAudio (PipeWire too, through its Pulse server) a buffer of 20 ms
/// chunks, the playback stream holding two.
///
/// Left to the server, PulseAudio's playback target is 2 seconds: measured
/// on Linux ("Buffer Latency: 2000000 usec"), it pulled audio far faster
/// than real time, AudioNet's playout ran dry over and over (9 underruns in
/// 15 seconds) and most of what played was the silence that fills an
/// underrun. AudioNet's own playout buffer absorbs network jitter; the
/// device side only needs to ride out scheduling.
fn stream_config(
    device: &cpal::Device,
    config: &cpal::SupportedStreamConfig,
) -> cpal::StreamConfig {
    #[allow(unused_mut)]
    let mut c = config.config();
    #[cfg(target_os = "linux")]
    if device
        .id()
        .is_ok_and(|id| id.host() == cpal::HostId::PulseAudio)
    {
        c.buffer_size = cpal::BufferSize::Fixed(config.sample_rate() / 50);
    }
    let _ = device;
    c
}

/// A PulseAudio (or PipeWire) monitor source: what an output plays. Returns
/// the output's id and name for a monitor ("Jason.monitor", "Monitor of
/// Jason"), `None` for anything else.
fn linux_monitor<'a>(id: &'a str, name: &'a str) -> Option<(&'a str, &'a str)> {
    let output = id.strip_suffix(".monitor")?;
    Some((output, name.strip_prefix("Monitor of ").unwrap_or(name)))
}

/// iOS has one "Default Device": the system routes it (built-in microphone
/// and speaker, headphones, Bluetooth). Names that say what it is, for
/// input and output.
const IOS_NAMES: (&str, &str) = ("Microphone", "Speaker, headphones or Bluetooth");

/// A stream's device, in words (on iOS, what the system routes).
fn stream_device_name(d: &cpal::Device, input: bool) -> String {
    match (cfg!(target_os = "ios"), input) {
        (true, true) => IOS_NAMES.0.to_owned(),
        (true, false) => IOS_NAMES.1.to_owned(),
        _ if cfg!(target_os = "android") => {
            if input {
                android_name(d).unwrap_or_else(|| crate::android_names::MICROPHONE.into())
            } else {
                crate::android_names::OUTPUT.into()
            }
        }
        _ => device_name(d),
    }
}

fn find(id: &str, input: bool) -> Result<cpal::Device, String> {
    let host = host();
    let parsed: cpal::DeviceId = id
        .parse()
        .map_err(|e| format!("unknown device {id}: {e}"))?;
    // The system's default device is not in every host's device list
    // (Android's is listed only by its default).
    let default = if input {
        host.default_input_device()
    } else {
        host.default_output_device()
    }
    .filter(|d| d.id().ok().as_ref() == Some(&parsed));
    let device = default
        .or_else(|| host.device_by_id(&parsed))
        .ok_or_else(|| format!("the audio device {id} is not available"))?;
    let ok = if input {
        device.supports_input()
    } else {
        device.supports_output()
    };
    if ok {
        Ok(device)
    } else {
        Err(format!(
            "the audio device {id} cannot be used for {}",
            if input { "input" } else { "output" }
        ))
    }
}

/// Handles a stream error from cpal: stores it as the stream's failure (the
/// session then reopens the stream), unless it is an iOS reroute the stream
/// survives. iOS moves a running stream to the new route by itself (a
/// microphone starting, a category change, headphones); cpal reports that
/// as "Audio route changed". Only a changed sample rate or channel count
/// needs a new stream: the ring, resampler and codec were set up for the
/// old format. Reopening for every reroute cost seconds of audio at the
/// start of each iPhone microphone stream.
///
/// An underrun or overrun (Android's AAudio reports each one) is a glitch
/// the platform already recovered from: it is counted in `glitches` and the
/// stream goes on. Treating it as a failure reopened the device after every
/// glitch ("waiting up to 30 seconds for the device to come back"). That
/// report can come from the audio callback itself, so it only touches the
/// atomic. Denied real-time priority is not a failure either. Everything
/// else arrives on a notification thread.
fn on_stream_error(
    failure: &Mutex<Option<String>>,
    glitches: &AtomicU64,
    e: &cpal::Error,
    format: (u32, u16),
    current: impl Fn() -> Option<(u32, u16)>,
) {
    match e.kind() {
        cpal::ErrorKind::Xrun => {
            glitches.fetch_add(1, Relaxed);
            return;
        }
        cpal::ErrorKind::RealtimeDenied => return,
        _ => {}
    }
    let mut why = e.to_string();
    if cfg!(target_os = "ios") {
        match e.kind() {
            cpal::ErrorKind::DeviceChanged => return,
            cpal::ErrorKind::StreamInvalidated => match current() {
                Some(now) if now == format => {
                    tracing::info!("iOS audio route changed; the stream continues ({e})");
                    return;
                }
                Some((rate, channels)) => {
                    why = format!(
                        "{FORMAT_CHANGED} ({} Hz, {} channels to {rate} Hz, {channels} channels)",
                        format.0, format.1
                    );
                }
                None => {}
            },
            _ => {}
        }
    }
    if let Ok(mut f) = failure.lock() {
        *f = Some(why);
    }
}

/// Runs `build` on a dedicated thread that owns the stream until `stop`.
/// Returns the build result (sample rate and description) or its error.
/// `tick` runs on that thread once the stream plays and then every 200 ms
/// until `stop` (never in an audio callback); it is dropped just before the
/// stream.
fn spawn_stream(
    name: &str,
    mut tick: impl FnMut() + Send + 'static,
    build: impl FnOnce(
        Arc<Mutex<Option<String>>>,
        Arc<AtomicU64>,
    ) -> Result<(cpal::Stream, u32, String), String>
    + Send
    + 'static,
) -> Result<(ThreadGuard, u32, String), String> {
    let stop = Arc::new(AtomicBool::new(false));
    let failure = Arc::new(Mutex::new(None));
    let glitches = Arc::new(AtomicU64::new(0));
    let (tx, rx) = mpsc::sync_channel(1);
    let thread_stop = Arc::clone(&stop);
    let thread_failure = Arc::clone(&failure);
    let thread_glitches = Arc::clone(&glitches);
    let thread = std::thread::Builder::new()
        .name(name.into())
        .spawn(move || match build(thread_failure, thread_glitches) {
            Ok((stream, rate, desc)) => {
                if let Err(e) = stream.play() {
                    let _ = tx.send(Err(format!("could not start the audio stream: {e}")));
                    return;
                }
                let _ = tx.send(Ok((rate, desc)));
                while !thread_stop.load(Relaxed) {
                    tick();
                    std::thread::park_timeout(Duration::from_millis(200));
                }
                drop(tick);
                drop(stream);
            }
            Err(e) => {
                let _ = tx.send(Err(e));
            }
        })
        .map_err(|e| format!("could not start an audio thread: {e}"))?;
    match rx.recv() {
        Ok(Ok((rate, desc))) => Ok((
            ThreadGuard {
                stop,
                failure,
                glitches,
                thread: Some(thread),
                microphone: None,
            },
            rate,
            desc,
        )),
        Ok(Err(e)) => {
            let _ = thread.join();
            Err(e)
        }
        Err(_) => Err("the audio thread stopped unexpectedly".into()),
    }
}

/// For a stream of what the output `device_id` plays: keeps that output
/// muted (AudioNet's own mute) while [`audio::mute_streamed_output`] is on.
/// Runs as the stream thread's tick, so turning the setting on or off takes
/// effect within 200 ms; the mute ends when the stream does.
#[cfg(target_os = "macos")]
fn output_mute(device_id: String) -> Box<dyn FnMut() + Send> {
    use audionet_coreaudio::OutputMute;
    // A cpal device id is "coreaudio:<Core Audio UID>".
    let device_uid = device_id
        .split_once(':')
        .map_or(device_id.clone(), |(_, uid)| uid.to_owned());
    let name = find(&device_id, false)
        .map(|d| device_name(&d))
        .unwrap_or_else(|_| device_uid.clone());
    let report = audio::OutputMuteReport::new();
    let mut mute: Option<OutputMute> = None;
    // After a failure, tried again only once the setting is turned off and
    // on (not every 200 ms).
    let mut failed = false;
    Box::new(move || {
        if !audio::mute_streamed_output() {
            if mute.take().is_some() {
                tracing::info!("{name} plays its own sound again (muting is off)");
            }
            failed = false;
            return;
        }
        // AudioNet began using audio since the mute was made: make it
        // again, leaving AudioNet's own sound out (the new one first, so
        // nothing leaks in between).
        let renew = mute.as_ref().is_some_and(|m| m.own_sound_changed());
        if (mute.is_none() || renew) && !failed {
            match OutputMute::new(&device_uid) {
                Ok(m) => {
                    mute = Some(m);
                    report.set(format!("Muting {name} while it is streamed."));
                    tracing::info!("{name} is muted while its sound is streamed");
                }
                Err(e) => {
                    report.set(format!("Could not mute {name}: {e}."));
                    tracing::warn!("could not mute {name} while streaming: {e}");
                    failed = true;
                }
            }
        }
    })
}

#[cfg(not(target_os = "macos"))]
fn output_mute(_device_id: String) -> Box<dyn FnMut() + Send> {
    Box::new(|| {})
}

/// Android: the microphone the one "Microphone" source records from (a
/// cpal device id), as chosen in the app; `None` is Android's own choice.
static CHOSEN_MICROPHONE: Mutex<Option<String>> = Mutex::new(None);
/// Counts changes of [`CHOSEN_MICROPHONE`]: a capture opened before the
/// latest change switches to the new choice.
static MICROPHONE_GENERATION: AtomicU64 = AtomicU64::new(0);

/// One microphone the phone can record from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Microphone {
    /// cpal's device id, for [`choose_microphone`].
    pub id: String,
    pub name: String,
}

/// Android's microphones an app can record from, named by what they are
/// ("Built-in microphone (bottom)", "Bluetooth headset microphone:
/// AirPods Pro"). Empty on other platforms.
pub fn microphones() -> Vec<Microphone> {
    if !cfg!(target_os = "android") {
        return Vec::new();
    }
    let Ok(devices) = host().devices() else {
        return Vec::new();
    };
    let mut found: Vec<Microphone> = devices
        .filter(|d| d.supports_input())
        .filter_map(|d| {
            let id = d.id().ok()?.to_string();
            let name = android_name(&d)?;
            Some(Microphone { id, name })
        })
        .collect();
    let mut names: Vec<String> = found.iter().map(|m| m.name.clone()).collect();
    crate::android_names::number_repeats(&mut names);
    for (m, n) in found.iter_mut().zip(names) {
        m.name = n;
    }
    found
}

/// Chooses the microphone the phone's "Microphone" source records from
/// (an id from [`microphones`]), or Android's choice with `None`. A
/// capture running now switches to it at once. Called from the app, never
/// an audio callback.
pub fn choose_microphone(id: Option<String>) {
    if let Ok(mut chosen) = CHOSEN_MICROPHONE.lock() {
        if *chosen == id {
            return;
        }
        *chosen = id;
    }
    MICROPHONE_GENERATION.fetch_add(1, Relaxed);
}

/// The name of an Android input device, or `None` for one no app can use
/// (call audio, the system's capture, tuners).
fn android_name(d: &cpal::Device) -> Option<String> {
    use crate::android_names::{self, Kind, Link};
    use cpal::{DeviceType, InterfaceType};
    let desc = d.description().ok()?;
    let kind = match desc.device_type() {
        DeviceType::Microphone => Kind::Microphone,
        DeviceType::Headset => Kind::Headset,
        _ => Kind::Other,
    };
    let link = match (desc.device_type(), desc.interface_type()) {
        (DeviceType::Tuner | DeviceType::Virtual, _) => Link::Other,
        (_, InterfaceType::BuiltIn) => Link::BuiltIn,
        (_, InterfaceType::Usb) => Link::Usb,
        (_, InterfaceType::Bluetooth) => Link::Bluetooth,
        (_, InterfaceType::Line) => Link::Line,
        _ => Link::Other,
    };
    // cpal names it "Product (Kind)": the product alone.
    let full = desc.name();
    let suffix = format!(" ({})", desc.device_type());
    let product = full.strip_suffix(suffix.as_str()).unwrap_or(full);
    android_names::name(kind, link, product, desc.address())
}

/// Android's sources and destinations: one microphone and one output,
/// which Android routes (cpal's default devices), like the iPhone.
fn android_endpoints(host: &cpal::Host) -> (Vec<SourceInfo>, Vec<DestinationInfo>) {
    use crate::android_names::{MICROPHONE, OUTPUT};
    let sources = host
        .default_input_device()
        .and_then(|d| d.id().ok())
        .map(|id| SourceInfo {
            id: format!("input:{id}"),
            name: MICROPHONE.into(),
            source_type: SourceType::Input,
            is_default: true,
            control: None,
        })
        .into_iter()
        .collect();
    let destinations = host
        .default_output_device()
        .and_then(|d| d.id().ok())
        .map(|id| DestinationInfo {
            id: format!("output:{id}"),
            name: OUTPUT.into(),
            is_default: true,
            control: None,
        })
        .into_iter()
        .collect();
    (sources, destinations)
}

/// Android: the device the "Microphone" source records from now (the
/// chosen one while it is connected, else Android's choice), and the
/// generation of that choice.
fn android_microphone(default: cpal::Device) -> (cpal::Device, u64) {
    let generation = MICROPHONE_GENERATION.load(Relaxed);
    let chosen = CHOSEN_MICROPHONE.lock().ok().and_then(|c| c.clone());
    let device = chosen
        .and_then(|id| id.parse::<cpal::DeviceId>().ok())
        .and_then(|id| host().device_by_id(&id))
        .filter(|d| d.supports_input())
        .unwrap_or(default);
    (device, generation)
}

impl NodeAudio for CpalNodeAudio {
    fn endpoints(&self) -> Result<(Vec<SourceInfo>, Vec<DestinationInfo>), String> {
        let mut host = host();
        // A sound server that restarted (or started after AudioNet) needs a
        // new connection: the old one only fails.
        if host.devices().is_err() || sound_server_appeared(&host) {
            drop(host);
            reset_host();
            host = self::host();
        }
        let default_in = host.default_input_device().and_then(|d| d.id().ok());
        let default_out = host.default_output_device().and_then(|d| d.id().ok());
        let mut sources = Vec::new();
        let mut destinations = Vec::new();
        let devices = host
            .devices()
            .map_err(|e| format!("could not list audio devices: {e}"))?;
        if cfg!(target_os = "android") {
            return Ok(android_endpoints(&host));
        }
        let settings = settings_snapshot();
        for d in devices {
            let Ok(id) = d.id() else { continue };
            let name = device_name(&d);
            if is_own_aggregate(id.id(), &name) {
                continue;
            }
            // Our own virtual microphone: it is fed as a destination (below),
            // never listed as a source (it would capture what we feed it).
            #[cfg(target_os = "macos")]
            if id.id().contains("AudioNetVirtualMicrophone") {
                continue;
            }
            let (input_name, output_name) = if cfg!(target_os = "ios") {
                (IOS_NAMES.0.to_owned(), IOS_NAMES.1.to_owned())
            } else {
                (name.clone(), name.clone())
            };
            if d.supports_input() {
                // Linux (PulseAudio, PipeWire): an output's monitor is the
                // sound that output plays (system audio), not a microphone.
                if let Some((output, output_name)) =
                    linux_monitor(id.id(), &name).filter(|_| cfg!(target_os = "linux"))
                {
                    sources.push(SourceInfo {
                        id: format!("input:{id}"),
                        name: format!("Sound playing on {output_name}"),
                        source_type: SourceType::Loopback,
                        is_default: default_out.as_ref().is_some_and(|o| o.id() == output),
                        control: None,
                    });
                } else {
                    sources.push(SourceInfo {
                        id: format!("input:{id}"),
                        name: input_name,
                        source_type: SourceType::Input,
                        is_default: default_in.as_ref() == Some(&id),
                        control: device_control(&settings, &id.to_string(), true),
                    });
                }
            }
            if d.supports_output() {
                #[cfg(target_os = "macos")]
                sources.push(SourceInfo {
                    id: format!("loopback:{id}"),
                    name: format!("Sound playing on {name}"),
                    source_type: SourceType::Loopback,
                    is_default: default_out.as_ref() == Some(&id),
                    control: None,
                });
                destinations.push(DestinationInfo {
                    id: format!("output:{id}"),
                    name: output_name,
                    is_default: default_out.as_ref() == Some(&id),
                    control: device_control(&settings, &id.to_string(), false),
                });
            }
        }
        // The AudioNet virtual microphone: a destination that plays into the
        // input-only "AudioNet" device other apps can pick as a microphone.
        // Offered only when its driver is installed.
        #[cfg(target_os = "macos")]
        if crate::coreaudio_virtmic::is_installed() {
            destinations.push(virtmic_destination());
        }
        Ok((sources, destinations))
    }

    fn control(&self, action: &ControlAction) -> Result<(), String> {
        control_device(action)
    }

    #[cfg(target_os = "linux")]
    fn extra_endpoints(
        &self,
    ) -> Result<
        (
            Vec<audionet_protocol::signal::DisabledEndpoint>,
            Vec<audionet_protocol::signal::DeviceVolume>,
        ),
        String,
    > {
        Ok((
            crate::pulse_settings::snapshot()
                .map(|s| s.disabled())
                .unwrap_or_default(),
            Vec::new(),
        ))
    }

    fn watch_changes(&self, changed: crate::audio::ChangeWaker) {
        #[cfg(target_os = "macos")]
        audionet_coreaudio::settings::watch(changed);
        #[cfg(target_os = "linux")]
        crate::pulse_settings::watch(changed);
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        let _ = changed;
    }

    fn open_source(&self, source_id: &str) -> Result<OpenCapture, String> {
        let (id, loopback) = if let Some(id) = source_id.strip_prefix("input:") {
            (id.to_owned(), false)
        } else if let Some(id) = source_id
            .strip_prefix("loopback:")
            .filter(|_| cfg!(target_os = "macos"))
        {
            (id.to_owned(), true)
        } else {
            return Err(format!("this device cannot capture {source_id}"));
        };
        let counted = StreamUse::begin(!loopback);
        // Android's "Microphone" records from the chosen microphone; the
        // generation of that choice is set when the stream opens.
        let follows = cfg!(target_os = "android") && !loopback;
        let generation = Arc::new(AtomicU64::new(0));
        let generation_seen = Arc::clone(&generation);
        let (ring_tx, ring_rx) = mpsc::sync_channel(1);
        let tick = if loopback {
            output_mute(id.clone())
        } else {
            Box::new(|| {}) as Box<dyn FnMut() + Send>
        };
        let (guard, rate, description) = spawn_stream(
            "audionet-capture",
            tick,
            move |failure, glitches| {
                let mut device = find(&id, !loopback)?;
                if follows {
                    let (chosen, g) = android_microphone(device);
                    device = chosen;
                    generation_seen.store(g, Relaxed);
                }
                // Loopback records in the output's own format.
                let config = if loopback {
                    device.default_output_config()
                } else {
                    device.default_input_config()
                }
                .map_err(|e| format!("could not read the input format: {e}"))?;
                let rate = config.sample_rate();
                let channels = usize::from(config.channels());
                let format = (rate, config.channels());
                let probe = device.clone();
                let (mut producer, consumer) = audio_ring((rate as usize) / 2, channels);
                let _ = ring_tx.send(consumer);
                let stream = device
                .build_input_stream::<f32, _, _>(
                    stream_config(&device, &config),
                    move |data: &[f32], _| {
                        let whole = data.len() - data.len() % channels;
                        let _ = producer.write(&data[..whole]);
                    },
                    move |e| {
                        on_stream_error(&failure, &glitches, &e, format, || {
                            let c = if loopback {
                                probe.default_output_config()
                            } else {
                                probe.default_input_config()
                            };
                            c.ok().map(|c| (c.sample_rate(), c.channels()))
                        })
                    },
                    None,
                )
                .map_err(|e| {
                    if loopback {
                        format!("could not record the sound playing on this output (system audio needs macOS 14.2 or later): {e}")
                    } else {
                        format!("could not open the input device: {e}")
                    }
                })?;
                let name = stream_device_name(&device, !loopback);
                // The format in words: whether a microphone records in stereo
                // is something to check, not assume.
                let layout = match channels {
                    1 => "mono".to_owned(),
                    2 => "stereo".to_owned(),
                    n => format!("{n} channels"),
                };
                Ok((
                    stream,
                    rate,
                    if loopback {
                        format!("sound playing on {name} ({layout}, {rate} Hz)")
                    } else {
                        format!("{name} ({layout}, {rate} Hz)")
                    },
                ))
            },
        )?;
        let mut guard = guard;
        guard.microphone = follows.then_some(generation);
        let consumer = ring_rx
            .recv()
            .map_err(|_| "the capture stream did not start".to_owned())?;
        Ok(OpenCapture {
            consumer,
            sample_rate: rate,
            guard: Box::new(CountedGuard {
                stream: guard,
                _use: counted,
            }),
            description,
        })
    }

    fn open_destination(
        &self,
        destination_id: &str,
        mut source: Box<dyn RenderSource>,
    ) -> Result<(Box<dyn StreamGuard>, String), String> {
        #[cfg(target_os = "macos")]
        if destination_id.starts_with("virtmic:") {
            return crate::coreaudio_virtmic::open(source);
        }
        let id = destination_id
            .strip_prefix("output:")
            .ok_or_else(|| format!("this device cannot play to {destination_id}"))?
            .to_owned();
        let counted = StreamUse::begin(false);
        let (guard, _rate, description) = spawn_stream(
            "audionet-render",
            || {},
            move |failure, glitches| {
                let device = find(&id, false)?;
                let config = device
                    .default_output_config()
                    .map_err(|e| format!("could not read the output format: {e}"))?;
                let rate = config.sample_rate();
                let channels = usize::from(config.channels());
                // Control path: allocate playout buffers for this device format.
                source.prepare(rate, channels, rate as usize)?;
                let format = (rate, config.channels());
                let probe = device.clone();
                let stream = device
                    .build_output_stream::<f32, _, _>(
                        stream_config(&device, &config),
                        move |data: &mut [f32], _| source.render(data, clock::now_ns()),
                        move |e| {
                            on_stream_error(&failure, &glitches, &e, format, || {
                                probe
                                    .default_output_config()
                                    .ok()
                                    .map(|c| (c.sample_rate(), c.channels()))
                            })
                        },
                        None,
                    )
                    .map_err(|e| {
                        format!(
                            "could not open the output device ({rate} Hz, {channels} channels): {e}"
                        )
                    })?;
                Ok((stream, rate, stream_device_name(&device, false)))
            },
        )?;
        Ok((
            Box::new(CountedGuard {
                stream: guard,
                _use: counted,
            }),
            description,
        ))
    }
}

/// A device's sound settings for the account's device control (macOS:
/// Core Audio's; elsewhere none yet). `cpal_id` is cpal's device id
/// ("coreaudio:<UID>" on macOS).
/// What `device_control` reads from, once per listing.
#[cfg(target_os = "linux")]
type SettingsSnapshot = Option<crate::pulse_settings::Snapshot>;
#[cfg(not(target_os = "linux"))]
type SettingsSnapshot = ();

#[cfg(target_os = "linux")]
fn settings_snapshot() -> SettingsSnapshot {
    crate::pulse_settings::snapshot().ok()
}

#[cfg(not(target_os = "linux"))]
fn settings_snapshot() -> SettingsSnapshot {}

#[cfg(target_os = "linux")]
fn device_control(s: &SettingsSnapshot, cpal_id: &str, input: bool) -> Option<EndpointControl> {
    s.as_ref()?
        .control(cpal_id.strip_prefix("pulseaudio:")?, input)
}

#[cfg(target_os = "macos")]
fn device_control(_: &SettingsSnapshot, cpal_id: &str, input: bool) -> Option<EndpointControl> {
    let uid = cpal_id.split_once(':').map_or(cpal_id, |(_, u)| u);
    let s = audionet_coreaudio::settings::settings(uid, input)?;
    Some(EndpointControl {
        volume: s.volume,
        muted: s.muted,
        enabled: true,
        is_default_communications: false,
        can_set_volume: s.can_set_volume,
        can_mute: s.can_mute,
        can_set_default: true,
        can_set_default_communications: false,
        // macOS can't turn a device off.
        can_enable: false,
    })
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn device_control(_: &SettingsSnapshot, _cpal_id: &str, _input: bool) -> Option<EndpointControl> {
    None
}

/// The AudioNet virtual microphone as a stream destination (a place to play
/// a stream into, which other apps then read as the "AudioNet" microphone).
/// Its `control` is always `None`: controllers list only endpoints that have
/// `control` among the sound settings the account can change, so the virtual
/// microphone never appears there — it is only a stream destination.
#[cfg(target_os = "macos")]
fn virtmic_destination() -> DestinationInfo {
    DestinationInfo {
        id: "virtmic:1".to_owned(),
        // Named like the device other apps see, not "AudioNet microphone".
        name: "AudioNet".to_owned(),
        is_default: false,
        control: None,
    }
}

/// Which device (cpal id) and direction an endpoint id names: `input:` a
/// microphone, `output:` an output, `loopback:` the output it plays.
fn endpoint_target(target: &str) -> Result<(&str, bool), String> {
    if let Some(id) = target.strip_prefix("input:") {
        Ok((id, true))
    } else if let Some(id) = target
        .strip_prefix("output:")
        .or_else(|| target.strip_prefix("loopback:"))
    {
        Ok((id, false))
    } else {
        Err("That isn't one of this device's sound devices.".into())
    }
}

#[cfg(target_os = "macos")]
fn control_device(action: &ControlAction) -> Result<(), String> {
    use audionet_coreaudio::settings;
    let (id, input) = endpoint_target(action.target())?;
    let uid = id.split_once(':').map_or(id, |(_, u)| u);
    match action {
        ControlAction::SetVolume { volume, .. } => settings::set_volume(uid, input, *volume),
        ControlAction::SetMuted { muted, .. } => settings::set_muted(uid, input, *muted),
        ControlAction::SetDefault {
            communications: false,
            ..
        } => settings::set_default(uid, input),
        ControlAction::SetDefault {
            communications: true,
            ..
        } => Err("A Mac has no separate default for communications.".into()),
        ControlAction::SetEnabled { .. } => Err("A Mac can't turn sound devices off.".into()),
    }
}

#[cfg(target_os = "linux")]
fn control_device(action: &ControlAction) -> Result<(), String> {
    use crate::pulse_settings as pulse;
    if let (Some(card), ControlAction::SetEnabled { enabled, .. }) =
        (action.target().strip_prefix("card:"), action)
    {
        return pulse::set_enabled(&format!("card:{card}"), false, *enabled);
    }
    let (id, input) = endpoint_target(action.target())?;
    let name = id
        .strip_prefix("pulseaudio:")
        .ok_or_else(|| "Without a sound server (PulseAudio or PipeWire), this computer's sound settings can't be changed.".to_owned())?;
    // A monitor ("Sound playing on …") is its output's: change that.
    let (name, input) = match linux_monitor(name, "") {
        Some((output, _)) => (output, false),
        None => (name, input),
    };
    match action {
        ControlAction::SetVolume { volume, .. } => pulse::set_volume(name, input, *volume),
        ControlAction::SetMuted { muted, .. } => pulse::set_muted(name, input, *muted),
        ControlAction::SetDefault {
            communications: false,
            ..
        } => pulse::set_default(name, input),
        ControlAction::SetDefault {
            communications: true,
            ..
        } => Err("Linux has no separate default for communications.".into()),
        ControlAction::SetEnabled { enabled, .. } => pulse::set_enabled(name, input, *enabled),
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn control_device(action: &ControlAction) -> Result<(), String> {
    endpoint_target(action.target())?;
    Err("This device can't change its sound settings.".into())
}

#[cfg(test)]
mod tests {

    #[test]
    fn own_aggregate_devices_are_not_offered() {
        // cpal's recording aggregate and AudioNet's mute aggregate.
        assert!(is_own_aggregate(
            "com.cpal.LoopbackRecordAggregateDevice.4242.0",
            "Cpal loopback aggregate 4242.0"
        ));
        assert!(is_own_aggregate(
            "org.audionet.output-mute.4242.3",
            "AudioNet output mute"
        ));
        // By name alone too (an id cpal could not read).
        assert!(is_own_aggregate("", "Cpal loopback aggregate 7.1"));
        assert!(is_own_aggregate("", "AudioNet output mute"));
        // Real devices, an aggregate the person made among them.
        for (uid, name) in [
            ("BuiltInSpeakerDevice", "MacBook Air Speakers"),
            ("~:AMS2_Aggregate:0", "Studio Aggregate"),
            ("AudioNet-Virtual", "AudioNet Speakers"),
        ] {
            assert!(!is_own_aggregate(uid, name), "{name}");
        }
    }

    // The virtual microphone is a stream destination only, never one of the
    // sound settings other devices can change: it carries no `control`, and
    // controllers list only endpoints that have one.
    #[cfg(target_os = "macos")]
    #[test]
    fn the_virtual_microphone_is_not_a_changeable_sound_setting() {
        assert!(super::virtmic_destination().control.is_none());
    }

    use super::{is_own_aggregate, linux_monitor};

    #[test]
    fn a_linux_monitor_is_the_sound_its_output_plays() {
        assert_eq!(
            linux_monitor(
                "alsa_output.pci.analog-stereo.monitor",
                "Monitor of Built-in Audio"
            ),
            Some(("alsa_output.pci.analog-stereo", "Built-in Audio"))
        );
        assert_eq!(
            linux_monitor("alsa_input.pci.analog-stereo", "Built-in Audio"),
            None
        );
    }
}
