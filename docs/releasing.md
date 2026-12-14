# Releasing the Windows, Mac and Android apps (and automatic updates)

The Windows desktop app can update itself. It does so only when the build
was given an update source and a public key; plain source builds never
update themselves.

## How updates work

1. The app checks the update manifest 30 seconds after it starts and then
   every 6 hours (hourly after a failure), or when you press **Check for
   updates now** in Settings. **Keep AudioNet up to date automatically**
   (also in Settings) turns the automatic checks off.
2. The manifest (`latest.json`) names the version, the package file, its
   SHA-256 and its size. It must carry a valid Ed25519 signature
   (`latest.json.sig`) from the release key; the public key is built into
   the app. Anything unsigned, altered, older than the running copy, not
   for `audionet-windows-x64`, or not over HTTPS is ignored.
3. The package is downloaded to the temporary folder, checked against the
   signed size and SHA-256, unpacked into a staging folder next to the
   program (plain file names only), and the downloaded zip is deleted.
4. When no one is listening or talking through the computer, each program
   file is renamed aside and the new one moved into place. The new copy is
   started with the window as it was (each account's visibility is saved); if it does not report
   within 20 seconds that it runs, every file is put back and the old copy
   keeps running. The new copy deletes the renamed old files and says
   "AudioNet was updated from version X to Y" (a Windows notification when
   it is in the system tray).
5. If an installed release still reports an older version (a mislabeled
   build), it is not offered again, so a bad release cannot loop.

The update source and key are build-time settings (`AUDIONET_UPDATE_URL`,
`AUDIONET_UPDATE_PUBLIC_KEY`); nothing in the code names a server.

## The release key

The signing key is an Ed25519 key kept outside the repository, by default
at `%USERPROFILE%\.audionet-release\update-signing-key.pem`. Its public
half is committed as `deploy/official/update-public-key.txt` (public keys
are not secret).

* **Back it up** somewhere safe and offline. If it is lost, installed
  copies cannot be updated past it: people would have to download a build
  with a new key once, by hand. (This happened at 1.3.0: the key used up
  to 1.2.5 was lost, so 1.3.0 is signed with a new one, and copies of
  1.2.5 and earlier must be updated to 1.3.0 by hand, once.)
* **Never commit it**, and never copy it to the web server. A compromised
  web server then cannot push anything the app will run.

Create a key (once):

```sh
python scripts/release_sign.py keygen %USERPROFILE%\.audionet-release\update-signing-key.pem deploy/official/update-public-key.txt
```

## Publishing a release (official instance)

1. Raise `version` in the workspace `Cargo.toml` (updates only go to a
   strictly higher version).
2. Build, package and sign:

   ```sh
   powershell -ExecutionPolicy Bypass -File scripts/package-windows.ps1 ^
     -DefaultServer https://audionet.mad-gamer.com ^
     -UpdateUrl https://github.com/mad-gamer26/AudioNet/releases/latest/download/latest.json
   ```

   The script refuses to build if the signing key does not match the
   committed public key. It writes the zip, its `.sha256`, `latest.json`
   and `latest.json.sig` to `dist/`.
3. Publish a GitHub release (tag `v<version>`, marked latest) with the
   Windows and Mac zips, their `.sha256` files, and the signed manifests
   `latest.json`, `latest.json.sig`, `latest-macos.json` and
   `latest-macos.json.sig`, and the install steps in its notes.

   That is also the update source: the apps are built to check
   `.../releases/latest/download/latest.json` (the Mac app
   `latest-macos.json` beside it). GitHub redirects those addresses to the
   latest release's files, so the manifest and its package are always
   the same release's; the app checks the manifest's signature with the
   release key, then the package's size and SHA-256. The web client
   links to the latest release for downloads. Nothing about releases is
   on the AudioNet server.

## Linux

`scripts/package-linux.sh` builds `dist/audionet-linux-x64-<version>.tar.gz`
(build it on an old system, such as an Ubuntu 22.04 container, for glibc
2.34). Sign its manifest on the machine with the release key, for the
installer (`deploy/official/install.sh`, which checks it):

```sh
python scripts/release_sign.py manifest KEY dist/audionet-linux-x64-<version>.tar.gz <version> dist ^
  --product audionet-linux-x64 --name latest-linux.json
```

and attach the tarball, its `.sha256`, `latest-linux.json` and its `.sig`
to the release. Without `latest-linux.json` the Linux installer refuses.

## Self-hosters and forks

To ship your own updating builds, create your own key, commit or keep
your public key, and pass `-UpdateUrl` pointing at your server with
`-PublicKeyFile` and `-SigningKey` for your key pair. Your builds then
accept only your releases.

## The Mac app

The Mac app uses the same key and the same checks. It reads
`latest-macos.json` (product `audionet-macos-universal`) next to the
configured `latest.json`. After downloading, it also requires the
unpacked app to have AudioNet's bundle identifier, the signed version and
a valid code signature. It installs when no stream is running: a helper
swaps the app bundles after AudioNet quits and starts the new copy. If that copy does not report within 20 seconds,
the old one is put back and the version is not offered again. The app
must be somewhere it may replace itself, such as Applications, after
being moved there by the person who uses it.

1. Build on a Mac (Apple silicon and Intel in one app):

   ```sh
   apps/macos/package.sh --default-server https://audionet.mad-gamer.com \
     --update-url https://github.com/mad-gamer26/AudioNet/releases/latest/download/latest.json \
     --public-key-file deploy/official/update-public-key.txt
   ```

   With `DEVELOPER_ID` and `TEAM_ID` set it signs with that Developer ID
   certificate. With `NOTARY_PROFILE` also set, it notarizes and staples
   the app. Without them the app is ad-hoc signed. People then confirm it
   once in System Settings (Privacy and Security, Open Anyway), and macOS
   asks for permissions again after each update, because every ad-hoc
   build looks like a new app to it.
   **Signing.** package.sh signs with the Developer ID Application
   certificate in the Mac user's login keychain when there is one (else
   ad-hoc). Signing needs that user's session, which SSH sessions do not
   have, so over SSH run it through `apps/macos/in-session.sh`: a one-off
   launchd job in the logged-in user's session, with no window and no
   password (the user must be logged in):

   ```sh
   apps/macos/in-session.sh sh apps/macos/package.sh --default-server … --update-url … --public-key-file …
   ```

   **Notarization** uses an App Store Connect API key (no keychain):
   `~/.audionet-notary` on the Mac, readable only by its user, sets
   `NOTARY_KEY` (path to the `.p8` file), `NOTARY_KEY_ID` and
   `NOTARY_ISSUER`. The app is then notarized and the ticket stapled.

   A Developer ID signed app accepts updates only from the same Apple
   team, in addition to the release key's signature, and macOS remembers
   its permissions (microphone, system audio) across updates.

   The Mac app keeps its sign-in in a file only its user can read
   (`~/Library/Application Support/AudioNet/account.json`, mode 0600), not
   in the keychain: macOS sees every ad-hoc build as a different app and
   would ask for the login password after each update. Versions up to
   0.5.1 used the keychain; the first newer version moves the sign-in into
   the file, which may make macOS ask one last time.

   The app carries the virtual-microphone driver (`apps/macos-driver`,
   built and signed by `build-core.sh`) in its Resources; Settings installs
   it into `/Library/Audio/Plug-Ins/HAL`. For a release the driver must be
   Developer ID signed (so other Macs load it), which `build-core.sh` does
   when the login keychain is unlocked and a Developer ID identity is
   present — unlock the keychain before packaging, or the driver is only
   ad-hoc signed and loads only on this Mac.
2. Copy `dist/AudioNet-macOS-<version>.zip` and its `.sha256` to the
   machine with the release key and sign the manifest there:

   ```sh
   python scripts/release_sign.py manifest KEY dist/AudioNet-macOS-<version>.zip <version> dist ^
     --product audionet-macos-universal --name latest-macos.json
   ```

3. Attach the zip, its `.sha256`, `latest-macos.json` and its `.sig` to
   the same GitHub release as the Windows app.

## The Android app

The Android app does not update itself: people download each new APK
(Android asks before installing it over the old one). Its version is the
workspace's (versionName 1.3.0). Its versionCode is major × 1000000 +
minor × 10000 + patch × 100 + build, where build (`audionetBuild` in
`apps/android/gradle.properties`) counts app-only rebuilds of one version
and goes back to 0 with each new version: 1.3.0 build 1 is 1030001, 1.3.1
is 1030100. (Up to the first 1.3.0 APK the code was major × 10000 + minor
× 100 + patch, 10300, below every code since.) So every release, and every
rebuild, installs as an update. An app-only rebuild replaces the APK and
its `.sha256` on the version's GitHub release.

An update installs only if it is signed with the same key as the copy on
the phone. Releases are built on the Mac; the release keystore is
`~/.audionet-release/android-release.jks` there, named with its passwords
in `android-signing.properties` beside it (`storeFile`, `storePassword`,
`keyAlias`, `keyPassword`; the folder and files readable only by that
user); neither is ever committed. Keep a backup: without that key no
later APK installs over an existing one, and people would have to
uninstall first (losing their sign-in). Without the properties file,
release builds come out unsigned. (The keystore used up to 1.2.5 was
lost: 1.3.0 has a new one, so a phone with 1.2.5 must uninstall it before
installing 1.3.0.)

1. On the Mac, build the engine for phones and the emulator, then the APK:

   ```sh
   apps/android/build-core.sh
   cd apps/android
   ./gradlew assembleRelease -PaudionetDefaultServer=https://audionet.mad-gamer.com
   ```

   (`JAVA_HOME` a JDK 17 or later, `ANDROID_HOME` the SDK.) It is
   `app/build/outputs/apk/release/app-release.apk`, for arm64 phones and
   the x86_64 emulator, with 16 KB-aligned libraries.
2. Attach it to the same GitHub release as
   `audionet-android-<version>.apk`, with its `.sha256`.

## The iPhone app

The iPhone app is distributed through TestFlight. Its version stays 1.0
(the App Store version being prepared); each upload raises
`CURRENT_PROJECT_VERSION` in `apps/ios/project.yml` (the engine inside
reports the workspace version). On the Mac, with the maintainer signed in
to Xcode (Settings, Accounts), which signs for distribution through
Apple's cloud signing:

```sh
apps/ios/build-core.sh && (cd apps/ios && xcodegen generate)
xcodebuild archive -project apps/ios/AudioNet.xcodeproj -scheme AudioNet \
  -destination generic/platform=iOS -archivePath /tmp/audionet-ios.xcarchive \
  DEVELOPMENT_TEAM=5NJK4F832Z CODE_SIGN_STYLE=Automatic \
  AUDIONET_DEFAULT_SERVER=https://audionet.mad-gamer.com -allowProvisioningUpdates
apps/macos/in-session.sh xcodebuild -exportArchive -archivePath /tmp/audionet-ios.xcarchive \
  -exportOptionsPlist EXPORT_OPTIONS -exportPath /tmp/audionet-ios-export -allowProvisioningUpdates
```

`EXPORT_OPTIONS` is a property list with `method` `app-store-connect`,
`destination` `upload`, `teamID` and `signingStyle` `automatic`. Run the
export through `in-session.sh` (over SSH Xcode's account is not
available). The App Store Connect API keys on the Mac (for notarization)
may not use cloud signing, so the export uses Xcode's account, not
`-authenticationKey…`. The build then appears in App Store Connect,
TestFlight, after Apple's processing. For the public TestFlight link,
add the build to the external group and submit it for beta review (App
Store Connect, or its API with a key whose role allows it: the Mac's
`~/.audionet/appstore` key does; the notarization key does not).

## Testing

`scripts/test/update_e2e.py` builds a test copy with a throwaway key and a
local update source, installs it in a temporary folder, and checks a real
update end to end, a repeated check (no loop), a tampered manifest
(rejected) and an update that cannot start (rolled back).

`scripts/test/mac_update_e2e.py` does the same for the Mac app, on the Mac,
with a throwaway key and a local update server: a tampered manifest is
ignored; 1.0.0 updates to 1.0.1, restarts and reports; a 1.0.2 that
never starts is rolled back and not offered again.
