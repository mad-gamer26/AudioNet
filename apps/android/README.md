# AudioNet for Android

A native Android app: Kotlin and Jetpack Compose on the same Rust engine as
the Windows, Mac and iPhone apps (through UniFFI's Kotlin bindings), with
Android's own audio (AAudio, through cpal). No web view.

What it does today, like the iPhone app:

* Sign in with an account name and password (used once; the phone keeps a
  revocable device token, encrypted with a key in the Android Keystore).
  Several accounts at once; sign out removes the phone from the account.
* Connected to every account while it runs; "Visible to My Other Devices"
  per account (Accounts tab): visible, the account's other devices see the
  phone and can listen to it and send to it; hidden, it is a visitor that
  still listens and sends. Every account starts visible.
* A bottom navigation bar: Devices, Streams (with a count), Accounts,
  Settings.
* The account's visible devices, each a row that expands ("Studio PC,
  Windows, collapsed"): choose a sound and Listen, choose an output and
  Send My Microphone.
* Microphone: "Phone default" (Android's choice, a headset's microphone
  while one is connected) or one of the phone's microphones by name
  ("Built-in microphone (bottom)", "Bluetooth headset microphone:
  AirPods Pro"), like the iPhone app's. It applies to everything the
  phone sends, and a stream recording now switches to it at once. Other
  devices see one "Microphone" and one output, "Speaker, headphones or
  Bluetooth", which Android routes.
* Streams started here: state in words, Mute, Volume, Stop; measurements
  when "Show Measurements" is on (Settings).
* Accounts: each with its visibility switch and Sign Out; below them Add
  Account and Open Web Client (to rename or remove devices, among other
  things).
* Settings: Show Measurements, the status log (Copy), versions.
* Stays connected with the screen off: a foreground service with the
  notification Android requires, saying the state in words ("Connected to
  alice on audionet.example.com, visible, 1 stream."). While a stream runs
  it keeps the CPU awake and Wi-Fi in low-latency mode.

Android 8.0 (API 26) and later; built for Android 17 (API 37). Phones
(arm64-v8a) and the x86_64 emulator; 16 KB memory pages. Its version is
the workspace's, like every AudioNet part; releases are signed APKs on
GitHub (see [releasing](../../docs/releasing.md#the-android-app)).

## Building (macOS, Linux or Windows)

Needs Rust with `aarch64-linux-android` and `x86_64-linux-android`,
`cargo-ndk`, the Android SDK with an NDK (r28 or later) and platform 37,
and JDK 17 or later. Releases are built on a Mac.

```
apps/android/build-core.sh                  # engine + Kotlin bindings (macOS, Linux)
cd apps/android
./gradlew assembleDebug                     # or installDebug
```

On Windows: `powershell -ExecutionPolicy Bypass -File apps\android\build-core.ps1`,
then `gradlew assembleDebug`. `build-core.sh --emulator-only` (or
`build-core.ps1 -EmulatorOnly`) builds only the x86_64 engine (faster).
`local.properties` names the SDK (`sdk.dir=C:/Users/.../Android/Sdk`, with
forward slashes). Official builds may pre-fill the sign-in server with
`-PaudionetDefaultServer=https://...`; nothing depends on a particular
server.

## Accessibility

Built for TalkBack: a standard navigation bar ("Devices, tab, 1 of 4,
selected"), headings for each section, every switch a single
control with its label, sound and output choices as radio buttons in a
group, device rows as buttons that say whether they are expanded, buttons
named for what they act on ("Listen to Studio PC", "Stop Listening to
..."), the volume slider's value in words ("80 percent, muted"), and the
latest message in a live region at the top that TalkBack speaks. The
notification says the state in words.

## Tested (emulator, Android 17, x86_64)

`python scripts/test/android_e2e.py` (throwaway server and account on this
computer; the command-line agent as a device):

* Sign in, permission prompts, the device list, expanding a device,
  choosing a sound, Listen, Stop, the notification text, sign out.
* A stream from the computer's device, three runs: connected for the whole
  30 seconds, about 100 packets a second, no loss, nothing late or
  concealed, the playout buffer near its 60 ms target with no underruns,
  the clock difference locked (+20 to +96 ppm), directly on the local
  network. Then Stop, and Sign Out (the phone removed from the account,
  back to the sign-in screen).
* The app keeps its sign-in across a restart.

The signed release build (1.2.4) passes the same test.

Tested by the maintainer (2026-10-14): everything works as expected.

Not yet: a real phone, sending the microphone (the emulator's microphone
may be the computer's), speaking with TalkBack, push notifications (they
would need Firebase), and the iPhone app's Live Activity, widget and Siri
equivalents.

Device glitches (AAudio underruns, counted under "Device glitches" in the
measurements) varied on the emulator: 221 in 40 seconds in one session, none
in three later runs, while AudioNet's own playout never ran dry in any. A
real phone will show the real count before any buffer is changed.
