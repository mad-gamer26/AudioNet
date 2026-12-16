//! AudioNet's native engine for apps written in other languages (Swift on
//! macOS and iOS), through [UniFFI](https://mozilla.github.io/uniffi-rs/).
//!
//! * [`sign_in`] adds this device to an account (account name and
//!   password; the returned [`Account`] holds the device token, which the
//!   app keeps in the system keychain, never the password).
//! * [`Client`] runs the device agent: this device's audio is shared while
//!   it runs, and it lists the account's devices and starts streams with
//!   them (listen to another device here, or send from here to it).
//! * Everything the app needs to show arrives through [`EventListener`] as
//!   plain values and plain-language text (for screen readers).
//! * Apps that are not AudioNet itself (TeamTalk NG) sign in as a visitor
//!   instead ([`visitor_sign_in`], [`Client::visitor`]): like the web
//!   client, no device is added to the account. They can listen into an
//!   [`AudioTap`] and pass the sound on, and send what they write into an
//!   [`AppSource`].
//!
//! The audio itself (capture, Opus, WebRTC, playout with drift and depth
//! control) is the same engine as on Windows; on Apple platforms it uses
//! Core Audio through cpal. No audio work happens on the app's threads.
//!
//! The only `unsafe` in this crate is UniFFI's generated FFI glue.

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use audionet_node::agent::{Agent, AppEvent, Command, Control};
use audionet_node::audio::NodeAudio;
use audionet_node::config::NodeConfig;
use audionet_node::session::LocalMedia;
use audionet_protocol::signal::{
    ControlAction, DestinationInfo, EndpointControl, EndpointKind, NodeSummary, SessionMedia,
    SessionState, SourceInfo, SourceType,
};
use audionet_protocol::{NodeId, Platform, SessionId};
use tokio::sync::{mpsc, oneshot};

uniffi::setup_scaffolding!();

mod platform_settings;
mod tap;

// Linked in for its JNI function (AudioNetAndroid.attach).
#[cfg(target_os = "android")]
use audionet_android as _;
pub use platform_settings::{
    PlatformSoundSettings, set_platform_sound_settings, sound_settings_changed,
};
pub use tap::{AppSource, AudioTap};

#[cfg(not(windows))]
use audionet_node::cpal_audio::CpalNodeAudio as PlatformAudio;
#[cfg(windows)]
use audionet_node::windows_audio::WasapiNodeAudio as PlatformAudio;

fn this_platform() -> Platform {
    if cfg!(target_os = "ios") {
        Platform::Ios
    } else if cfg!(target_os = "android") {
        Platform::Android
    } else if cfg!(target_os = "macos") {
        Platform::MacOs
    } else if cfg!(windows) {
        Platform::Windows
    } else {
        Platform::Linux
    }
}

/// A failure, in words for the person using the app.
#[derive(Debug, uniffi::Error)]
#[uniffi(flat_error)]
pub enum AudioNetError {
    Failed { message: String },
}

impl std::fmt::Display for AudioNetError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Failed { message } => f.write_str(message),
        }
    }
}

impl From<String> for AudioNetError {
    fn from(message: String) -> Self {
        Self::Failed { message }
    }
}

/// This device's membership in an account. `token` is a secret: keep it in
/// the system keychain.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct Account {
    pub server_url: String,
    pub node_id: String,
    pub token: String,
    pub device_name: String,
    pub username: String,
}

impl From<NodeConfig> for Account {
    fn from(c: NodeConfig) -> Self {
        Self {
            server_url: c.server_url,
            node_id: c.node_id,
            token: c.token,
            device_name: c.name,
            username: c.username,
        }
    }
}

impl From<Account> for NodeConfig {
    fn from(a: Account) -> Self {
        Self {
            server_url: a.server_url,
            node_id: a.node_id,
            token: a.token,
            name: a.device_name,
            username: a.username,
        }
    }
}

/// A sound a device can share.
#[derive(Clone, Debug, PartialEq, uniffi::Record)]
pub struct Source {
    pub id: String,
    pub name: String,
    /// A microphone or other input; otherwise what an output is playing.
    pub is_input: bool,
    pub is_default: bool,
    /// Its sound settings (microphones on devices from 1.4).
    pub control: Option<SoundControl>,
}

/// Somewhere a device can play sound.
#[derive(Clone, Debug, PartialEq, uniffi::Record)]
pub struct Output {
    pub id: String,
    pub name: String,
    pub is_default: bool,
    /// Its sound settings (devices from 1.4).
    pub control: Option<SoundControl>,
}

/// An audio device's sound settings, and which of them can be changed
/// from another device ([`Client::control`]).
#[derive(Clone, Debug, PartialEq, uniffi::Record)]
pub struct SoundControl {
    /// 0.0 to 1.0; `None` when the system doesn't say.
    pub volume: Option<f32>,
    pub muted: Option<bool>,
    pub enabled: bool,
    pub is_default_communications: bool,
    pub can_set_volume: bool,
    pub can_mute: bool,
    pub can_set_default: bool,
    pub can_set_default_communications: bool,
    pub can_enable: bool,
}

/// A disabled audio device, listed so it can be turned back on.
#[derive(Clone, Debug, PartialEq, uniffi::Record)]
pub struct DisabledDevice {
    pub id: String,
    pub name: String,
    pub is_input: bool,
    pub control: SoundControl,
}

/// One of a device's own volumes (Android's media, call, ring, alarm and
/// notification volumes).
#[derive(Clone, Debug, PartialEq, uniffi::Record)]
pub struct DeviceVolume {
    pub id: String,
    pub name: String,
    pub volume: f32,
    pub muted: Option<bool>,
    pub can_mute: bool,
}

/// A change to another device's sound settings.
#[derive(Clone, Debug, PartialEq, uniffi::Enum)]
pub enum SoundChange {
    /// `target`: a source, output, disabled device or device volume id.
    Volume {
        target: String,
        volume: f32,
    },
    Mute {
        target: String,
        muted: bool,
    },
    /// The default (`communications`: the default for communications).
    Default {
        target: String,
        communications: bool,
    },
    Enabled {
        target: String,
        enabled: bool,
    },
}

impl From<SoundChange> for ControlAction {
    fn from(c: SoundChange) -> Self {
        match c {
            SoundChange::Volume { target, volume } => ControlAction::SetVolume { target, volume },
            SoundChange::Mute { target, muted } => ControlAction::SetMuted { target, muted },
            SoundChange::Default {
                target,
                communications,
            } => ControlAction::SetDefault {
                target,
                communications,
            },
            SoundChange::Enabled { target, enabled } => {
                ControlAction::SetEnabled { target, enabled }
            }
        }
    }
}

/// One of the account's devices.
#[derive(Clone, Debug, PartialEq, uniffi::Record)]
pub struct Device {
    pub node_id: String,
    pub name: String,
    /// "windows", "macos", "ios", … or empty when unknown.
    pub platform: String,
    pub sources: Vec<Source>,
    pub outputs: Vec<Output>,
    /// Its disabled audio devices (1.4).
    pub disabled: Vec<DisabledDevice>,
    /// Its own volumes (1.4; Android's).
    pub volumes: Vec<DeviceVolume>,
    /// It lets the account change its sound settings (1.4).
    pub allows_control: bool,
}

/// This device's own sound sources and outputs.
#[derive(Clone, Debug, PartialEq, uniffi::Record)]
pub struct LocalAudio {
    pub sources: Vec<Source>,
    pub outputs: Vec<Output>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum StreamState {
    Starting,
    Active,
    Ended,
    Failed,
}

/// Everything the app hears from the engine.
#[derive(Clone, Debug, PartialEq, uniffi::Enum)]
pub enum Event {
    /// Signed in to the server (visible to the account's other devices, or
    /// not, as set with `set_visible`).
    Connected,
    /// Lost the server; the engine reconnects by itself.
    Disconnected {
        reason: String,
    },
    /// A status line for the log (plain language).
    Status {
        text: String,
    },
    /// The account's other visible devices (this device is left out). Only
    /// visible devices are ever listed.
    Devices {
        devices: Vec<Device>,
    },
    /// A visible device appeared, or changed (its name, sounds or outputs).
    DeviceChanged {
        device: Device,
    },
    /// A device is no longer visible (it turned visibility off, or
    /// disconnected): remove it.
    DeviceGone {
        node_id: String,
    },
    /// Progress of a stream this app started.
    Stream {
        session_id: String,
        state: StreamState,
        detail: String,
    },
    StreamEnded {
        session_id: String,
        reason: String,
    },
    /// Periodic measurements of a stream this device receives (for a
    /// diagnostics view; never to be announced).
    Diagnostics {
        session_id: String,
        text: String,
    },
    /// The answer to [`Client::control`]: done (`error` `None`), or why
    /// not, in words. The device's new state comes as `DeviceChanged`.
    ControlResult {
        request_id: String,
        node_id: String,
        error: Option<String>,
    },
    /// A problem the server reported, in words.
    ServerProblem {
        message: String,
    },
    /// The engine stopped (with the reason if it failed).
    Stopped {
        error: Option<String>,
    },
}

/// Implemented by the app to receive [`Event`]s. Called on an engine
/// thread: hand the event to the main thread before touching the UI.
#[uniffi::export(with_foreign)]
pub trait EventListener: Send + Sync {
    fn on_event(&self, event: Event);
}

/// Implemented by the iPhone app: told how many audio streams are open and
/// how many record a microphone, before a stream opens (counted already)
/// and after one closes. Called on an engine thread and waited for: set the
/// audio session (a category change must settle before the stream opens),
/// then return.
#[uniffi::export(with_foreign)]
pub trait AudioUseListener: Send + Sync {
    fn audio_in_use(&self, streams: u32, microphones: u32);
}

/// Sets (or removes, with `None`) the [`AudioUseListener`].
/// "Show measurements" (off by default): whether the agents also write
/// measurements (network details, what other devices were sent) to the
/// status log. Shared by every account.
static MEASUREMENTS: std::sync::LazyLock<Arc<AtomicBool>> =
    std::sync::LazyLock::new(|| Arc::new(AtomicBool::new(false)));

/// Turns "Show measurements" on or off for every account.
#[uniffi::export]
pub fn set_show_measurements(on: bool) {
    MEASUREMENTS.store(on, Relaxed);
}

/// Turns "Mute this Mac's sound while it is streamed" (macOS, off by
/// default) on or off: while this device streams what one of its outputs
/// plays, that output stays silent (AudioNet's own mute, not the system
/// volume or mute). Microphones are never affected.
#[uniffi::export]
pub fn set_mute_streamed_output(on: bool) {
    audionet_node::audio::set_mute_streamed_output(on);
}

/// What "Mute this Mac's sound while it is streamed" is doing now, in
/// words (for Settings): off, waiting for a stream, each output muted, or
/// why one could not be.
#[uniffi::export]
pub fn output_mute_status() -> String {
    audionet_node::audio::output_mute_status()
}

#[uniffi::export]
pub fn set_audio_use_listener(listener: Option<Arc<dyn AudioUseListener>>) {
    audionet_node::audio::set_audio_use_hook(listener.map(|l| {
        Box::new(move |u: audionet_node::audio::AudioInUse| {
            l.audio_in_use(u.streams, u.microphones)
        }) as audionet_node::audio::AudioUseHook
    }));
}

/// Adds this device to an account: signs in with the account name and
/// password and returns this device's credential. Blocking (network): call
/// it off the main thread.
#[uniffi::export]
pub fn sign_in(
    server_url: String,
    username: String,
    password: String,
    device_name: String,
) -> Result<Account, AudioNetError> {
    audionet_node::account::sign_in(
        &server_url,
        &username,
        &password,
        &device_name,
        this_platform(),
    )
    .map(Account::from)
    .map_err(AudioNetError::from)
}

/// Removes this device from its account on the server (signing out): its
/// record and credential there are deleted, so nothing is left behind.
/// Blocking (network): call it off the main thread.
#[uniffi::export]
pub fn remove_device(account: Account) -> Result<(), AudioNetError> {
    audionet_node::account::remove_device(&account.into()).map_err(AudioNetError::from)
}

/// A visitor's sign-in: the server, the account name as the server spells
/// it, and the session token. `token` is a secret: keep it in the system
/// keychain; it stands in for the password until it expires or
/// [`visitor_sign_out`] ends it.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct VisitorLogin {
    pub server_url: String,
    pub username: String,
    pub token: String,
}

/// Signs in to an account as a visitor: no device is added to it (see
/// [`Client::visitor`]). Blocking (network): call it off the main thread.
#[uniffi::export]
pub fn visitor_sign_in(
    server_url: String,
    username: String,
    password: String,
) -> Result<VisitorLogin, AudioNetError> {
    audionet_node::account::visitor_sign_in(&server_url, &username, &password)
        .map(|(username, token)| VisitorLogin {
            server_url,
            username,
            token,
        })
        .map_err(AudioNetError::from)
}

/// Ends a visitor's sign-in on the server. Blocking (network): call it off
/// the main thread.
#[uniffi::export]
pub fn visitor_sign_out(login: VisitorLogin) -> Result<(), AudioNetError> {
    audionet_node::account::visitor_sign_out(&login.server_url, &login.token)
        .map_err(AudioNetError::from)
}

/// One of this phone's microphones (Android), to choose which one its
/// "Microphone" source records from.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MicrophoneChoice {
    pub id: String,
    /// What it is: "Built-in microphone (bottom)", "Bluetooth headset
    /// microphone: AirPods Pro".
    pub name: String,
}

/// Android's microphones an app can record from. Empty elsewhere (the
/// iPhone app lists its microphones through iOS itself).
#[uniffi::export]
pub fn microphones() -> Vec<MicrophoneChoice> {
    #[cfg(not(windows))]
    {
        audionet_node::cpal_audio::microphones()
            .into_iter()
            .map(|m| MicrophoneChoice {
                id: m.id,
                name: m.name,
            })
            .collect()
    }
    #[cfg(windows)]
    {
        Vec::new()
    }
}

/// Chooses which microphone this phone's "Microphone" source records from
/// (an id from [`microphones`]), or Android's own choice with `None`. A
/// stream recording now switches to it at once. Android only.
#[uniffi::export]
pub fn choose_microphone(id: Option<String>) {
    #[cfg(not(windows))]
    audionet_node::cpal_audio::choose_microphone(id);
    #[cfg(windows)]
    let _ = id;
}

/// This device's sound sources and outputs.
#[uniffi::export]
pub fn local_audio() -> Result<LocalAudio, AudioNetError> {
    let (sources, outputs) = PlatformAudio.endpoints()?;
    Ok(LocalAudio {
        sources: sources.iter().map(source).collect(),
        outputs: outputs.iter().map(output).collect(),
    })
}

/// Starts feeding one of this Mac's microphones — `source_id`, an `input:` id
/// from [`local_audio`] — into the AudioNet virtual microphone, so a call or
/// recording app that picked "AudioNet" hears it alongside any stream playing
/// into it. Replaces any microphone already being fed. macOS only; the
/// virtual microphone must be installed.
// Exported on every platform so the generated UniFFI bindings match the
// library on each one; the virtual microphone itself exists only on macOS,
// where these do the work — elsewhere they are a no-op (or report that it is
// unavailable). Without this, bindings generated on macOS reference symbols
// that an iOS/Android build does not contain, and linking fails.
#[uniffi::export]
pub fn start_mic_to_virtmic(source_id: String) -> Result<(), AudioNetError> {
    #[cfg(target_os = "macos")]
    {
        audionet_node::mic_monitor::start(&source_id)?;
        Ok(())
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = source_id;
        Err("the AudioNet virtual microphone is available only on macOS"
            .to_owned()
            .into())
    }
}

/// Stops feeding a microphone into the virtual microphone. macOS only.
#[uniffi::export]
pub fn stop_mic_to_virtmic() {
    #[cfg(target_os = "macos")]
    audionet_node::mic_monitor::stop();
}

/// Sets the volume of the microphone being fed into the virtual microphone,
/// `0.0` (silent) to `1.0` (full). Takes effect at once; kept for the next
/// time a microphone is sent. macOS only.
#[uniffi::export]
pub fn set_mic_to_virtmic_volume(volume: f32) {
    #[cfg(target_os = "macos")]
    audionet_node::mic_monitor::set_volume(volume);
    #[cfg(not(target_os = "macos"))]
    {
        let _ = volume;
    }
}

/// Mutes or unmutes the microphone being fed into the virtual microphone,
/// without changing its volume. Takes effect at once. macOS only.
#[uniffi::export]
pub fn set_mic_to_virtmic_muted(muted: bool) {
    #[cfg(target_os = "macos")]
    audionet_node::mic_monitor::set_muted(muted);
    #[cfg(not(target_os = "macos"))]
    {
        let _ = muted;
    }
}

/// The engine's version, e.g. "0.4.0".
#[uniffi::export]
pub fn engine_version() -> String {
    env!("CARGO_PKG_VERSION").to_owned()
}

fn source(s: &SourceInfo) -> Source {
    Source {
        id: s.id.clone(),
        name: s.name.clone(),
        is_input: s.source_type == SourceType::Input,
        is_default: s.is_default,
        control: s.control.as_ref().map(sound_control),
    }
}

fn sound_control(c: &EndpointControl) -> SoundControl {
    SoundControl {
        volume: c.volume,
        muted: c.muted,
        enabled: c.enabled,
        is_default_communications: c.is_default_communications,
        can_set_volume: c.can_set_volume,
        can_mute: c.can_mute,
        can_set_default: c.can_set_default,
        can_set_default_communications: c.can_set_default_communications,
        can_enable: c.can_enable,
    }
}

fn output(d: &DestinationInfo) -> Output {
    Output {
        id: d.id.clone(),
        name: d.name.clone(),
        is_default: d.is_default,
        control: d.control.as_ref().map(sound_control),
    }
}

fn device(n: NodeSummary) -> Device {
    Device {
        node_id: n.node_id.as_str().to_owned(),
        name: n.name,
        platform: n.platform.map(platform_name).unwrap_or_default(),
        sources: n.sources.iter().map(source).collect(),
        outputs: n.destinations.iter().map(output).collect(),
        disabled: n
            .disabled
            .iter()
            .map(|d| DisabledDevice {
                id: d.id.clone(),
                name: d.name.clone(),
                is_input: d.kind == EndpointKind::Input,
                control: sound_control(&d.control),
            })
            .collect(),
        volumes: n
            .volumes
            .iter()
            .map(|v| DeviceVolume {
                id: v.id.clone(),
                name: v.name.clone(),
                volume: v.volume,
                muted: v.muted,
                can_mute: v.can_mute,
            })
            .collect(),
        allows_control: n.allows_control,
    }
}

fn platform_name(p: Platform) -> String {
    match p {
        Platform::Windows => "windows",
        Platform::MacOs => "macos",
        Platform::Linux => "linux",
        Platform::Ios => "ios",
        Platform::Android => "android",
        Platform::Browser => "browser",
    }
    .to_owned()
}

fn stream_state(s: SessionState) -> StreamState {
    match s {
        SessionState::Starting => StreamState::Starting,
        SessionState::Active => StreamState::Active,
        SessionState::Ended => StreamState::Ended,
        SessionState::Failed => StreamState::Failed,
    }
}

struct Running {
    stop: Option<oneshot::Sender<()>>,
    thread: Option<JoinHandle<()>>,
    commands: mpsc::UnboundedSender<Command>,
    active: Arc<AtomicUsize>,
}

impl Running {
    fn stop(&mut self) {
        if let Some(tx) = self.stop.take() {
            let _ = tx.send(());
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// The engine for one signed-in device.
#[derive(uniffi::Object)]
pub struct Client {
    account: Account,
    listener: Arc<dyn EventListener>,
    running: Mutex<Option<Running>>,
    /// This device's id, to leave it out of the device list.
    me: Arc<Mutex<Option<String>>>,
    /// Whether this device is visible in this account (see `set_visible`);
    /// read on every connection.
    visible: Arc<std::sync::atomic::AtomicBool>,
    /// Whether the account may change this device's sound settings (see
    /// `set_allow_control`); read on every connection.
    allow_control: Arc<std::sync::atomic::AtomicBool>,
    /// A visitor, not a device (see [`Client::visitor`]).
    visitor: bool,
}

impl std::fmt::Debug for Client {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Client")
            .field("device", &self.account.device_name)
            .finish_non_exhaustive()
    }
}

/// A session id unique to this run.
fn new_session_id() -> SessionId {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    SessionId::new(format!("app-{nanos:x}-{}", NEXT.fetch_add(1, Relaxed))).expect("valid id")
}

#[uniffi::export]
impl Client {
    #[uniffi::constructor]
    pub fn new(account: Account, listener: Arc<dyn EventListener>) -> Arc<Self> {
        Arc::new(Self {
            account,
            listener,
            running: Mutex::new(None),
            me: Arc::new(Mutex::new(None)),
            visible: Arc::new(std::sync::atomic::AtomicBool::new(true)),
            allow_control: Arc::new(std::sync::atomic::AtomicBool::new(true)),
            visitor: false,
        })
    }

    /// The engine for a visitor (from [`visitor_sign_in`]): it lists the
    /// account's devices, listens to them and sends to them, but is not
    /// one of them; nothing is shared and nothing is sent to it unasked.
    /// `app_name` names it in the server's logs ("TeamTalk NG").
    #[uniffi::constructor]
    pub fn visitor(
        login: VisitorLogin,
        app_name: String,
        listener: Arc<dyn EventListener>,
    ) -> Arc<Self> {
        Arc::new(Self {
            account: Account {
                server_url: login.server_url,
                node_id: String::new(),
                token: login.token,
                device_name: app_name,
                username: login.username,
            },
            listener,
            running: Mutex::new(None),
            me: Arc::new(Mutex::new(None)),
            visible: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            allow_control: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            visitor: true,
        })
    }

    /// Whether this device is visible to the account's other devices
    /// (on by default): listed to them, and they may listen to it and send
    /// to it. Not visible, it is a visitor: listed nowhere and reachable by
    /// no one, but it still sees the visible devices, listens to them and
    /// sends to them. Set it before `start` (the app keeps the choice);
    /// changing it while running tells the server at once, which ends the
    /// streams other devices have with this one.
    pub fn set_visible(&self, visible: bool) {
        self.visible.store(visible, Relaxed);
        if self.is_running() {
            let _ = self.command(Command::SetVisibility { visible });
        }
    }

    pub fn is_visible(&self) -> bool {
        self.visible.load(Relaxed)
    }

    /// Whether the account's other devices, visitors and browsers may
    /// change this device's sound settings (volumes, mute, defaults,
    /// devices on and off). On by default ("Let my other devices change my
    /// sound settings"); set before `start` (the app keeps the choice), and
    /// changing it while running tells the server at once.
    pub fn set_allow_control(&self, allowed: bool) {
        self.allow_control.store(allowed, Relaxed);
        if self.is_running() && !self.visitor {
            let _ = self.command(Command::SetAllowControl { allowed });
        }
    }

    pub fn allows_control(&self) -> bool {
        self.allow_control.load(Relaxed)
    }

    /// Asks another device of the account to change one of its sound
    /// settings. Returns the request's id; the answer comes as
    /// `Event::ControlResult`, and the device's new state as
    /// `Event::DeviceChanged`.
    pub fn control(&self, node_id: String, change: SoundChange) -> Result<String, AudioNetError> {
        let node_id = NodeId::new(node_id).map_err(|e| AudioNetError::from(e.to_string()))?;
        let request_id = new_session_id().as_str().replacen("app-", "ctl-", 1);
        self.command(Command::Control {
            request_id: request_id.clone(),
            node_id,
            action: change.into(),
        })?;
        Ok(request_id)
    }

    /// Connects this device to its account (visible or not, as set), with
    /// the remote. Does nothing if already running.
    pub fn start(&self) {
        let mut running = self.running.lock().unwrap_or_else(|e| e.into_inner());
        if running.is_some() {
            return;
        }
        let listener = Arc::clone(&self.listener);
        let me = Arc::clone(&self.me);
        let events: audionet_node::agent::AppEventFn = Arc::new(move |e| {
            let event = match e {
                AppEvent::Connected { node_id } => {
                    *me.lock().unwrap_or_else(|e| e.into_inner()) =
                        node_id.map(|n| n.as_str().to_owned());
                    Event::Connected
                }
                AppEvent::Disconnected { reason } => Event::Disconnected { reason },
                AppEvent::Devices(nodes) => {
                    let mine = me.lock().unwrap_or_else(|e| e.into_inner()).clone();
                    Event::Devices {
                        devices: nodes
                            .into_iter()
                            .filter(|n| Some(n.node_id.as_str()) != mine.as_deref())
                            .map(device)
                            .collect(),
                    }
                }
                AppEvent::DeviceUpdate(node) => {
                    let mine = me.lock().unwrap_or_else(|e| e.into_inner()).clone();
                    if Some(node.node_id.as_str()) == mine.as_deref() {
                        return;
                    }
                    Event::DeviceChanged {
                        device: device(node),
                    }
                }
                AppEvent::DeviceGone { node_id } => Event::DeviceGone {
                    node_id: node_id.as_str().to_owned(),
                },
                AppEvent::Session {
                    session_id,
                    state,
                    detail,
                } => Event::Stream {
                    session_id: session_id.as_str().to_owned(),
                    state: stream_state(state),
                    detail,
                },
                AppEvent::SessionEnded { session_id, reason } => Event::StreamEnded {
                    session_id: session_id.as_str().to_owned(),
                    reason,
                },
                AppEvent::Diagnostics { session_id, text } => Event::Diagnostics {
                    session_id: session_id.as_str().to_owned(),
                    text,
                },
                AppEvent::ServerError { message } => Event::ServerProblem { message },
                AppEvent::ControlResult {
                    request_id,
                    node_id,
                    error,
                } => Event::ControlResult {
                    request_id,
                    node_id: node_id.as_str().to_owned(),
                    error,
                },
            };
            listener.on_event(event);
        });
        let status_listener = Arc::clone(&self.listener);
        let status: audionet_node::agent::StatusFn = Arc::new(move |t: &str| {
            status_listener.on_event(Event::Status { text: t.to_owned() });
        });
        let (control, commands) = Control::new(events);
        let (stop_tx, stop_rx) = oneshot::channel::<()>();
        let active = Arc::new(AtomicUsize::new(0));
        let agent = Agent {
            config: self.account.clone().into(),
            audio: Arc::new(tap::AppAudio),
            platform: this_platform(),
            software: if self.visitor {
                format!(
                    "audionet-visitor ({}) {}",
                    self.account.device_name,
                    env!("CARGO_PKG_VERSION")
                )
            } else {
                format!("audionet-app {}", env!("CARGO_PKG_VERSION"))
            },
            status,
            thread_setup: None,
            active_sessions: Arc::clone(&active),
            control: Some(control),
            relay_only: false,
            visitor: self.visitor,
            allow_control: Arc::clone(&self.allow_control),
            measurements_in_status: Arc::clone(&MEASUREMENTS),
            visible: Arc::clone(&self.visible),
        };
        let ended = Arc::clone(&self.listener);
        let thread = std::thread::Builder::new()
            .name("audionet-engine".into())
            .spawn(move || {
                let error = match tokio::runtime::Builder::new_multi_thread()
                    .enable_all()
                    .build()
                {
                    Ok(rt) => rt
                        .block_on(agent.run(async {
                            let _ = stop_rx.await;
                        }))
                        .err(),
                    Err(e) => Some(format!("could not start: {e}")),
                };
                ended.on_event(Event::Stopped { error });
            })
            .expect("spawning the engine thread");
        *running = Some(Running {
            stop: Some(stop_tx),
            thread: Some(thread),
            commands,
            active,
        });
    }

    /// Disconnects (the app is leaving, or signing out): every stream stops
    /// and this device is offline in this account.
    pub fn stop(&self) {
        let taken = self
            .running
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(mut r) = taken {
            r.stop();
        }
    }

    pub fn is_running(&self) -> bool {
        self.running
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
    }

    /// Streams running on this device right now (in either direction).
    pub fn active_streams(&self) -> u32 {
        self.running
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map_or(0, |r| r.active.load(Relaxed) as u32)
    }

    /// Asks for the device list again (answered with `Event::Devices`).
    pub fn refresh_devices(&self) {
        let _ = self.command(Command::ListDevices);
    }

    /// Listens to another device's source on one of this device's
    /// outputs, or into an [`AudioTap`] (its `destination_id`). Returns
    /// the stream's id.
    pub fn listen(
        &self,
        node_id: String,
        source_id: String,
        output_id: String,
    ) -> Result<String, AudioNetError> {
        self.start_stream(
            node_id,
            SessionMedia::Listen { source_id },
            LocalMedia::Receive {
                destination_id: output_id,
            },
        )
    }

    /// Sends one of this device's sources to another device's output.
    /// Returns the stream's id.
    pub fn send(
        &self,
        node_id: String,
        source_id: String,
        output_id: String,
    ) -> Result<String, AudioNetError> {
        self.start_stream(
            node_id,
            SessionMedia::Speak {
                destination_id: output_id,
            },
            LocalMedia::Send { source_id },
        )
    }

    /// Stops a stream this app started.
    pub fn stop_stream(&self, session_id: String) {
        if let Ok(id) = SessionId::new(session_id) {
            let _ = self.command(Command::Stop { session_id: id });
        }
    }

    /// A stream's volume and mute on this device: for a stream this app
    /// listens to, what it plays here; for one it sends, what is sent.
    /// `volume` is the slider position, 0.0 to 1.0 (heard on a square
    /// curve). Changes ramp over 10 ms.
    pub fn set_stream_volume(&self, session_id: String, volume: f32, muted: bool) {
        if let Ok(id) = SessionId::new(session_id) {
            let _ = self.command(Command::SetVolume {
                session_id: id,
                volume,
                muted,
            });
        }
    }
}

impl Client {
    fn command(&self, c: Command) -> Result<(), AudioNetError> {
        let running = self.running.lock().unwrap_or_else(|e| e.into_inner());
        let r = running.as_ref().ok_or_else(|| {
            AudioNetError::from(
                "This account is not connected yet. Try again in a moment.".to_owned(),
            )
        })?;
        r.commands
            .send(c)
            .map_err(|_| AudioNetError::from("AudioNet stopped.".to_owned()))
    }

    fn start_stream(
        &self,
        node_id: String,
        remote: SessionMedia,
        local: LocalMedia,
    ) -> Result<String, AudioNetError> {
        let node_id = NodeId::new(node_id)
            .map_err(|e| AudioNetError::from(format!("unknown device: {e}")))?;
        let session_id = new_session_id();
        self.command(Command::Start {
            session_id: session_id.clone(),
            node_id,
            remote,
            local,
        })?;
        Ok(session_id.as_str().to_owned())
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn account_round_trips_through_the_node_config() {
        let a = Account {
            server_url: "https://audionet.example.com".into(),
            node_id: "node_x".into(),
            token: "ann_secret".into(),
            device_name: "Mac".into(),
            username: "alice".into(),
        };
        assert_eq!(Account::from(NodeConfig::from(a.clone())), a);
    }

    #[test]
    fn commands_need_a_running_engine() {
        struct Nothing;
        impl EventListener for Nothing {
            fn on_event(&self, _: Event) {}
        }
        let c = Client::new(
            Account {
                server_url: "https://audionet.example.com".into(),
                node_id: "node_x".into(),
                token: "ann_x".into(),
                device_name: "Mac".into(),
                username: "alice".into(),
            },
            Arc::new(Nothing),
        );
        let err = c
            .listen("node_y".into(), "s".into(), "o".into())
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "This account is not connected yet. Try again in a moment."
        );
        assert_eq!(c.active_streams(), 0);
        // Visibility is chosen before connecting (on until the app says).
        assert!(c.is_visible());
        c.set_visible(false);
        assert!(!c.is_visible());
    }
}
