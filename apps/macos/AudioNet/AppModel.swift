import AppKit
import AVFoundation
import CoreAudio
import Foundation
import ServiceManagement
import SwiftUI

/// Hands engine events (which arrive on an engine thread) to the main actor.
final class EngineEvents: EventListener, @unchecked Sendable {
    private let handler: @Sendable (Event) -> Void
    init(_ handler: @escaping @Sendable (Event) -> Void) { self.handler = handler }
    func onEvent(event: Event) { handler(event) }
}

/// A stream this Mac started.
struct StreamRow: Identifiable, Equatable {
    let id: String
    /// The account (this Mac's device id in it) the stream runs in.
    let account: String
    let title: String
    var state: String
    /// Volume slider position (0 to 1) and mute, on this device: what the
    /// stream plays here, or what it sends from here.
    var volume = 1.0
    var muted = false
}

/// The main window's tabs (in order; Command-1 to Command-3 choose them).
enum MainTab: String, CaseIterable, Hashable {
    case devices, streams, accounts

    var title: String {
        switch self {
        case .devices: return "Devices"
        case .streams: return "Streams"
        case .accounts: return "Accounts"
        }
    }
}

/// Everything the windows show, and every action they take.
///
/// The Mac can be signed in to several AudioNet accounts; it is a separate
/// device in each, with its own connection (engine client). While AudioNet
/// runs it is connected to all of them, visible in each or not as chosen
/// there.
@MainActor
final class AppModel: ObservableObject {
    /// The accounts this Mac is signed in to (each with this Mac's device id
    /// in it as `nodeId`).
    @Published private(set) var accounts: [Account] = []
    /// Connected to its accounts: while AudioNet runs and is signed in,
    /// this Mac is connected to every account (visible there or not).
    @Published private(set) var online = false
    /// Accounts in which this Mac is visible (by its device id there): the
    /// account's other devices see it, and can listen to it and send to it.
    /// Not visible, it is a visitor there: hidden from them and out of
    /// their reach, but it still sees them, listens to them and sends to
    /// them. Each account's choice is saved; new accounts start visible.
    @Published private(set) var visibleAccounts: Set<String> = []
    /// Accounts being signed out of (their device is being removed).
    @Published private(set) var signingOut: Set<String> = []
    /// Accounts whose connection is up (by this Mac's device id there).
    @Published private(set) var connectedAccounts: Set<String> = []
    @Published private(set) var signingIn = false
    /// Each account's devices (by this Mac's device id there).
    @Published private(set) var devicesByAccount: [String: [Device]] = [:]
    /// Accounts whose device list the server has sent since going online.
    @Published private(set) var devicesLoaded: Set<String> = []
    @Published private(set) var local = LocalAudio(sources: [], outputs: [])
    @Published private(set) var streams: [StreamRow] = []
    @Published private(set) var log: [String] = []
    /// Each stream's measurements (a line of its own: the updates every two
    /// seconds redraw only that line). The list changes only as streams
    /// start and end.
    @Published private(set) var diagnostics: [String: LiveText] = [:]

    /// What to listen to and send, per device (node id).
    struct DeviceChoices {
        var listenSource: String?
        var listenOutput: String?
        var sendSource: String?
        var sendOutput: String?
    }
    @Published var choices: [String: DeviceChoices] = [:]
    /// Devices whose disclosure is open (node ids).
    @Published var expanded: Set<String> = []
    /// The main window's selected tab.
    @Published var tab = MainTab.devices

    /// "Show Measurements" (Settings, off by default): numbers about streams
    /// and the network, under each stream and in the status log, for
    /// troubleshooting. Off, AudioNet says what happens in words only.
    @AppStorage("showMeasurements", store: AccountStore.settings) var showMeasurements = false {
        didSet { setShowMeasurements(on: showMeasurements) }
    }
    /// "Mute this Mac's sound while it is streamed" (Settings, off by
    /// default): while this Mac sends what one of its outputs plays, that
    /// output (the speakers, say) stays silent until the stream stops. The
    /// engine does it with its own muting tap; the system volume and mute
    /// are never changed. Microphones are not affected.
    /// Whether the account's other devices may change this Mac's sound
    /// settings (volumes, mute, defaults). On unless turned off; applies to
    /// every account at once.
    @AppStorage("allowControl", store: AccountStore.settings) var allowControl = true {
        didSet {
            for c in clients.values { c.setAllowControl(allowed: allowControl) }
            announce(allowControl
                     ? "Your other devices can now change this Mac's sound settings."
                     : "Your other devices can no longer change this Mac's sound settings.")
        }
    }

    /// The device whose sound settings are open (account and device id).
    @Published var soundSettingsOf: SoundSettingsTarget?

    @AppStorage("muteStreamedOutput", store: AccountStore.settings) var muteStreamedOutput = false {
        didSet { setMuteStreamedOutput(on: muteStreamedOutput) }
    }
    @AppStorage("keepInMenuBar", store: AccountStore.settings) var keepInMenuBar = true
    /// Start with no window and no Dock icon, in the menu bar only.
    @AppStorage("startInMenuBar", store: AccountStore.settings) var startInMenuBar = false

    /// Each account's connection (by this Mac's device id there).
    private var clients: [String: Client] = [:]
    /// Counts engine starts per account: events from an engine that was
    /// stopped (they can still be on their way) are ignored.
    private var generations: [String: Int] = [:]
    let updater = Updater()

    /// True while the sign-ins are being read at launch.
    @Published private(set) var readingAccount = false

    /// Signed in to at least one account.
    var signedIn: Bool { !accounts.isEmpty }

    /// Every account connected.
    var connected: Bool { online && !accounts.isEmpty && accounts.allSatisfy { connectedAccounts.contains($0.nodeId) } }

    /// The devices of every account, in account order.
    var devices: [Device] { accounts.flatMap { devicesByAccount[$0.nodeId] ?? [] } }

    init() {
        Updater.reportStarted()
        watchAudioDevices()
        AccountStore.prepareTestProfile()
        setShowMeasurements(on: showMeasurements)
        setMuteStreamedOutput(on: muteStreamedOutput)
        updater.model = self
        updater.afterLaunch()
        updater.start()
        guard AccountStore.hasStoredAccount else {
            note("To add this Mac, sign in with your AudioNet account name and password.")
            return
        }
        // Off the main thread: moving an older version's sign-in out of the
        // keychain (once) can wait for a macOS prompt, and the app must stay
        // usable meanwhile.
        readingAccount = true
        note("Reading this Mac's AudioNet sign-ins.")
        Task.detached {
            let (accounts, problem) = AccountStore.loadAll()
            await MainActor.run { self.accountsRead(accounts, problem) }
        }
    }

    private func accountsRead(_ read: [Account], _ problem: String?) {
        readingAccount = false
        accounts = read
        // For diagnostics (and the update test).
        AccountStore.settings.set(!read.isEmpty ? "signed in" : (problem ?? "signed out"), forKey: "accountStatus")
        if let problem { announce(problem) }
        if read.isEmpty {
            if problem == nil { note("To add this Mac, sign in with your AudioNet account name and password.") }
            return
        }
        note("Welcome back. This Mac is signed in to \(accountList).")
        connectAll()
    }

    /// The accounts in words: "mad-gamer26 on audionet.example.com and ...".
    var accountList: String {
        ListFormatter.localizedString(byJoining: accounts.map(\.accountName))
    }

    /// Whether any stream (started here or by another device) is running.
    var busyStreaming: Bool {
        !streams.isEmpty || clients.values.contains { $0.activeStreams() > 0 }
    }

    var defaultServer: String {
        accounts.first?.serverUrl
            ?? (Bundle.main.object(forInfoDictionaryKey: "AudioNetDefaultServer") as? String) ?? ""
    }

    func choice(_ nodeId: String, _ key: WritableKeyPath<DeviceChoices, String?>) -> Binding<String?> {
        Binding(get: { self.choices[nodeId]?[keyPath: key] },
                set: { self.choices[nodeId, default: DeviceChoices()][keyPath: key] = $0 })
    }

    func expansion(_ nodeId: String) -> Binding<Bool> {
        Binding(get: { self.expanded.contains(nodeId) },
                set: { open in
                    if open { self.expanded.insert(nodeId) } else { self.expanded.remove(nodeId) }
                })
    }

    // MARK: Log and announcements

    func note(_ text: String) {
        log.append(text)
        if log.count > 500 { log.removeFirst(log.count - 500) }
    }

    /// Writes to the log and has VoiceOver say it once.
    func announce(_ text: String) {
        note(text)
        AccessibilityNotification.Announcement(text).post()
    }

    // MARK: Accounts

    /// Adds this Mac to an account (the first, or another one). `done` is
    /// called with true once it is signed in.
    func signIn(server: String, username: String, password: String, deviceName: String,
                done: @escaping @MainActor (Bool) -> Void = { _ in }) {
        guard !signingIn else { return }
        let wanted = Account(serverUrl: server, nodeId: "", token: "", deviceName: deviceName, username: username)
        if let same = accounts.first(where: { $0.sameAccount(as: wanted) }) {
            announce("This Mac is already signed in to \(same.accountName).")
            return
        }
        signingIn = true
        announce("Signing in.")
        Task {
            // Blocking network call: off the main thread.
            let result = await Task.detached {
                Result { try AudioNet.signIn(serverUrl: server, username: username,
                                             password: password, deviceName: deviceName) }
            }.value
            self.signingIn = false
            switch result {
            case .success(let account):
                self.accounts.append(account)
                if let problem = AccountStore.saveAll(self.accounts) { self.announce(problem) }
                AccountStore.settings.set("signed in", forKey: "accountStatus")
                self.announce("Signed in as \"\(account.deviceName)\" to \(account.accountName). This Mac is visible there: your other devices see it, and can listen to it and send to it.")
                self.connectAll()
                self.connect(account)
                done(true)
            case .failure(let error):
                self.announce("Signing in failed: \(describe(error))\(forgotHint(error))")
                done(false)
            }
        }
    }

    /// Signs this Mac out of one account, visible or not: its connection
    /// stops, then the server removes this Mac's device from the account
    /// (nothing is left behind). If the server cannot be reached, it says
    /// so and stays signed in there.
    func signOut(_ account: Account) {
        let id = account.nodeId
        guard !signingOut.contains(id) else { return }
        signingOut.insert(id)
        disconnect(id)
        announce("Signing out of \(account.accountName).")
        Task {
            let result = await Task.detached { Result { try removeDevice(account: account) } }.value
            self.signingOut.remove(id)
            switch result {
            case .success:
                self.accounts.removeAll { $0.nodeId == id }
                self.visibleAccounts.remove(id)
                AccountStore.settings.removeObject(forKey: "visible-\(id)")
                AccountStore.settings.removeObject(forKey: "sharing-\(id)")
                if let problem = AccountStore.saveAll(self.accounts) { self.announce(problem) }
                if self.accounts.isEmpty {
                    self.disconnectAll()
                    AccountStore.clear()
                    AccountStore.settings.set("signed out", forKey: "accountStatus")
                }
                self.announce("Signed out of \(account.accountName): this Mac was removed from that account.")
            case .failure(let error):
                self.connect(account)
                self.announce("Could not sign out of \(account.accountName): \(describe(error)) This Mac is still signed in there.")
            }
        }
    }

    // MARK: Connections

    /// Connects every account: while AudioNet runs, this Mac is connected
    /// to all of them.
    func connectAll() {
        guard !accounts.isEmpty, !online else { return }
        online = true
        accounts.forEach(connect)
        refreshLocalAudio()
        // Asked alongside, never waited for: connecting must not hang on
        // a permission dialog. Until it is allowed the microphone records
        // silence, which the engine reports in words.
        Task { await requestMicrophoneIfNeeded() }
    }

    /// Starts one account's connection.
    private func connect(_ account: Account) {
        let id = account.nodeId
        guard clients[id] == nil else { return }
        let generation = (generations[id] ?? 0) + 1
        generations[id] = generation
        // The main queue keeps the engine's order; separate Tasks would not
        // (a stream's "connected" could be overtaken by an earlier detail).
        let events = EngineEvents { event in
            DispatchQueue.main.async {
                MainActor.assumeIsolated {
                    guard self.generations[id] == generation else { return }
                    self.handle(event, account: id)
                }
            }
        }
        let c = Client(account: account, listener: events)
        let visible = savedVisibility(id)
        c.setVisible(visible: visible)
        c.setAllowControl(allowed: allowControl)
        if visible { visibleAccounts.insert(id) } else { visibleAccounts.remove(id) }
        clients[id] = c
        c.start()
    }

    /// Stops one account's connection and forgets what it showed.
    private func disconnect(_ id: String) {
        generations[id, default: 0] += 1
        connectedAccounts.remove(id)
        devicesByAccount[id] = nil
        devicesLoaded.remove(id)
        let ended = streams.filter { $0.account == id }
        streams.removeAll { $0.account == id }
        for row in ended { diagnostics[row.id] = nil }
        if let c = clients.removeValue(forKey: id) {
            Task.detached { c.stop() }
        }
    }

    /// Disconnected: nothing the servers told us is shown any more (devices,
    /// their open disclosures, streams and measurements).
    private func clearOnlineState() {
        online = false
        visibleAccounts = []
        connectedAccounts = []
        streams = []
        devicesByAccount = [:]
        devicesLoaded = []
        expanded = []
        diagnostics = [:]
    }

    /// Disconnects every account (after signing out of the last one, or
    /// when AudioNet quits).
    func disconnectAll() {
        guard online else { return }
        for id in Array(clients.keys) { disconnect(id) }
        clearOnlineState()
    }

    private func requestMicrophoneIfNeeded() async {
        // Tests never record the microphone, and a test copy asking would
        // put a macOS prompt on the Mac's screen (it blocks the copy's audio
        // until answered).
        if AccountStore.isTestProfile { return }
        switch AVCaptureDevice.authorizationStatus(for: .audio) {
        case .notDetermined:
            let granted = await AVCaptureDevice.requestAccess(for: .audio)
            if !granted { microphoneBlocked() }
        case .denied, .restricted:
            microphoneBlocked()
        default:
            break
        }
    }

    private func microphoneBlocked() {
        note("Microphone access is off, so this Mac's microphone cannot be sent. To allow it: System Settings, Privacy and Security, Microphone, AudioNet.")
    }

    /// Keeps this Mac's own sounds and outputs current ("Play it on", "Send
    /// from this Mac", and what other devices are offered): Core Audio says
    /// when a device is added or removed (headphones, an interface, AirPlay)
    /// or the default output or input changes, and the lists are read again
    /// (once, half a second after a burst of changes). No restart needed.
    private func watchAudioDevices() {
        let selectors = [kAudioHardwarePropertyDevices,
                         kAudioHardwarePropertyDefaultOutputDevice,
                         kAudioHardwarePropertyDefaultInputDevice]
        for selector in selectors {
            var address = AudioObjectPropertyAddress(mSelector: selector,
                                                     mScope: kAudioObjectPropertyScopeGlobal,
                                                     mElement: kAudioObjectPropertyElementMain)
            AudioObjectAddPropertyListenerBlock(AudioObjectID(kAudioObjectSystemObject), &address, .main) { [weak self] _, _ in
                MainActor.assumeIsolated { self?.audioDevicesChanged() }
            }
        }
    }

    private var pendingAudioRefresh: DispatchWorkItem?

    private func audioDevicesChanged() {
        pendingAudioRefresh?.cancel()
        let work = DispatchWorkItem { [weak self] in
            MainActor.assumeIsolated { self?.refreshLocalAudio() }
        }
        pendingAudioRefresh = work
        DispatchQueue.main.asyncAfter(deadline: .now() + 0.5, execute: work)
    }

    func refreshLocalAudio() {
        Task.detached {
            let audio = (try? AudioNet.localAudio()) ?? LocalAudio(sources: [], outputs: [])
            await MainActor.run {
                self.local = audio
                self.devices.forEach(self.fillChoices)
            }
        }
    }

    // MARK: Remote

    /// The connection to a device's account, or nil (and says why).
    private func client(for d: Device) -> (account: String, client: Client)? {
        guard let account = account(of: d) else {
            announce("\(d.name) is no longer visible.")
            return nil
        }
        guard let c = clients[account] else {
            announce("Not connected to \(name(account)) yet. Try again in a moment.")
            return nil
        }
        return (account, c)
    }

    /// The account (this Mac's device id there) a device belongs to.
    func account(of d: Device) -> String? {
        devicesByAccount.first { $0.value.contains { $0.nodeId == d.nodeId } }?.key
    }

    /// Keeps a device's choices valid: its default sound and output, and
    /// this Mac's default output and input, where nothing is chosen yet.
    func fillChoices(_ d: Device) {
        var c = choices[d.nodeId] ?? DeviceChoices()
        if !d.sources.contains(where: { $0.id == c.listenSource }) {
            c.listenSource = (d.sources.first { $0.isDefault } ?? d.sources.first)?.id
        }
        if !d.outputs.contains(where: { $0.id == c.sendOutput }) {
            c.sendOutput = (d.outputs.first { $0.isDefault } ?? d.outputs.first)?.id
        }
        if !local.outputs.contains(where: { $0.id == c.listenOutput }) {
            c.listenOutput = (local.outputs.first { $0.isDefault } ?? local.outputs.first)?.id
        }
        if !local.sources.contains(where: { $0.id == c.sendSource }) {
            c.sendSource = (local.sources.first { $0.isDefault && $0.isInput } ?? local.sources.first)?.id
        }
        choices[d.nodeId] = c
    }

    /// Opens a device's sound settings.
    func openSoundSettings(_ d: Device) {
        guard let (account, _) = client(for: d) else { return }
        soundSettingsOf = SoundSettingsTarget(account: account, nodeId: d.nodeId)
    }

    /// The device as listed now (`nil` once it is gone).
    func device(_ t: SoundSettingsTarget) -> Device? {
        devicesByAccount[t.account]?.first { $0.nodeId == t.nodeId }
    }

    /// Asks a device to change one of its sound settings.
    func changeSound(_ t: SoundSettingsTarget, _ change: SoundChange) {
        guard let c = clients[t.account] else { return }
        do {
            _ = try c.control(nodeId: t.nodeId, change: change)
        } catch {
            announce("The change couldn't be sent: \(error.localizedDescription)")
        }
    }

    func listen(_ d: Device) {
        guard let (account, c) = client(for: d) else { return }
        let ch = choices[d.nodeId] ?? DeviceChoices()
        guard let s = d.sources.first(where: { $0.id == ch.listenSource }),
              let o = local.outputs.first(where: { $0.id == ch.listenOutput }) else {
            announce("Choose the sound to listen to and where to play it.")
            return
        }
        start(account: account, title: "Listening to \(s.name) on \(d.name), playing on \(o.name)") {
            try c.listen(nodeId: d.nodeId, sourceId: s.id, outputId: o.id)
        }
    }

    func send(_ d: Device) {
        guard let (account, c) = client(for: d) else { return }
        let ch = choices[d.nodeId] ?? DeviceChoices()
        guard let s = local.sources.first(where: { $0.id == ch.sendSource }),
              let o = d.outputs.first(where: { $0.id == ch.sendOutput }) else {
            announce("Choose what to send and where it should play.")
            return
        }
        start(account: account, title: "Sending \(s.name) to \(o.name) on \(d.name)") {
            try c.send(nodeId: d.nodeId, sourceId: s.id, outputId: o.id)
        }
    }

    // MARK: Visibility

    /// The saved choice for an account: visible unless it was turned off.
    /// (The sharing choice of versions before 1.3 is not carried over:
    /// every account starts visible.)
    private func savedVisibility(_ id: String) -> Bool {
        AccountStore.settings.object(forKey: "visible-\(id)") as? Bool ?? true
    }

    /// Whether this Mac is visible in that account.
    func isVisible(_ id: String) -> Bool { visibleAccounts.contains(id) }

    /// A switch for one account's visibility.
    func visibility(_ id: String) -> Binding<Bool> {
        Binding(get: { self.visibleAccounts.contains(id) },
                set: { self.setVisible(id, $0) })
    }

    /// Makes this Mac visible in one account or hides it, and saves the
    /// choice. Hiding ends the streams other devices have with it; the ones
    /// it started go on.
    func setVisible(_ id: String, _ on: Bool) {
        guard accounts.contains(where: { $0.nodeId == id }) else { return }
        AccountStore.settings.set(on, forKey: "visible-\(id)")
        if on { visibleAccounts.insert(id) } else { visibleAccounts.remove(id) }
        clients[id]?.setVisible(visible: on)
        announce(on
            ? "This Mac is visible in \(name(id)): your other devices there see it, and can listen to it and send to it."
            : "This Mac is no longer visible in \(name(id)): your other devices there cannot see it or reach it. It can still listen to them and send to them.")
    }

    /// Visible everywhere, or hidden everywhere (the menu bar's choice).
    func toggleVisibleEverywhere() {
        let on = visibleAccounts.isEmpty
        for a in accounts { setVisible(a.nodeId, on) }
    }

    func stopStream(_ row: StreamRow) {
        clients[row.account]?.stopStream(sessionId: row.id)
    }

    /// A stream's volume slider (0 to 1), applied at once.
    func volume(_ id: String) -> Binding<Double> {
        Binding(get: { self.streams.first { $0.id == id }?.volume ?? 1 },
                set: { v in self.updateVolume(id) { $0.volume = v } })
    }

    /// The volume one 5-percent step up or down (VoiceOver's Increase and
    /// Decrease Volume), on the 5-percent grid; nil at the end of the range.
    func volumeStep(_ id: String, up: Bool) -> Int? {
        guard let row = streams.first(where: { $0.id == id }) else { return nil }
        let now = Int((row.volume * 100).rounded())
        let next = up ? (now / 5 + 1) * 5 : ((now + 4) / 5 - 1) * 5
        guard (0...100).contains(next), next != now else { return nil }
        return next
    }

    /// Steps a stream's volume by 5 percent and says the new volume
    /// ("Volume 95%"), without adding it to the log.
    func stepVolume(_ id: String, up: Bool) {
        guard let next = volumeStep(id, up: up) else { return }
        updateVolume(id) { $0.volume = Double(next) / 100 }
        AccessibilityNotification.Announcement("Volume \(next)%").post()
    }

    /// Mutes or unmutes a stream and says which (not logged).
    func toggleMute(_ id: String) {
        guard streams.contains(where: { $0.id == id }) else { return }
        updateVolume(id) { $0.muted.toggle() }
        let muted = streams.first { $0.id == id }?.muted ?? false
        AccessibilityNotification.Announcement(muted ? "Muted" : "Unmuted").post()
    }

    /// A stream's volume in words: "80 percent", "80 percent, muted".
    func volumeText(_ row: StreamRow) -> String {
        let percent = Int((row.volume * 100).rounded())
        return row.muted ? "\(percent) percent, muted" : "\(percent) percent"
    }

    /// A stream's mute switch, applied at once.
    func muted(_ id: String) -> Binding<Bool> {
        Binding(get: { self.streams.first { $0.id == id }?.muted ?? false },
                set: { m in self.updateVolume(id) { $0.muted = m } })
    }

    private func updateVolume(_ id: String, _ change: (inout StreamRow) -> Void) {
        guard let i = streams.firstIndex(where: { $0.id == id }) else { return }
        change(&streams[i])
        clients[streams[i].account]?.setStreamVolume(sessionId: id, volume: Float(streams[i].volume),
                                                     muted: streams[i].muted)
    }

    private func start(account: String, title: String, _ begin: () throws -> String) {
        do {
            let id = try begin()
            streams.append(StreamRow(id: id, account: account, title: title, state: "starting"))
            announce("Starting: \(title).")
        } catch {
            announce("Could not start: \(describe(error))")
        }
    }

    // MARK: Engine events

    /// The account's name for messages ("mad-gamer26 on audionet.example.com").
    private func name(_ account: String) -> String {
        accounts.first { $0.nodeId == account }?.accountName ?? "an account"
    }

    func handle(_ event: Event, account: String) {
        switch event {
        case .connected:
            connectedAccounts.insert(account)
            let how = isVisible(account) ? "visible to your other devices" : "not visible to your other devices"
            // Logged, not announced: connections come in bursts (at launch,
            // and when a server restarts), and a burst of announcements can
            // make VoiceOver stop speaking.
            note(accounts.count > 1
                ? "Connected to \(name(account)), \(how)."
                : "Connected, \(how).")
            refreshLocalAudio()
        case .disconnected(let reason):
            connectedAccounts.remove(account)
            note("Disconnected from \(name(account)): \(reason). Reconnecting.")
        case .status(let text):
            note(text)
        case .devices(let list):
            devicesByAccount[account] = list.sortedByName()
            devicesLoaded.insert(account)
            list.forEach(fillChoices)
            expanded.formIntersection(devices.map(\.nodeId))
        case .deviceChanged(let device):
            var list = devicesByAccount[account] ?? []
            if let i = list.firstIndex(where: { $0.nodeId == device.nodeId }) {
                list[i] = device
            } else {
                list.append(device)
                note("\(device.name) is now visible.")  // logged: these come in bursts too
            }
            devicesByAccount[account] = list.sortedByName()
            fillChoices(device)
        case .deviceGone(let nodeId):
            var list = devicesByAccount[account] ?? []
            if let i = list.firstIndex(where: { $0.nodeId == nodeId }) {
                let gone = list.remove(at: i)
                devicesByAccount[account] = list
                expanded.remove(nodeId)
                note("\(gone.name) is no longer visible.")
            }
        case .stream(let id, let state, let detail):
            guard let i = streams.firstIndex(where: { $0.id == id }) else { return }
            let text = state == .active ? "connected" : detail.trimmingCharacters(in: CharacterSet(charactersIn: ".")).lowercased()
            let first = state == .active && streams[i].state != "connected"
            streams[i].state = text
            if first { announce("\(streams[i].title): connected.") }
            if detail.hasPrefix("Warning:") { announce("\(streams[i].title): \(detail)") }
        case .streamEnded(let id, let reason):
            if let i = streams.firstIndex(where: { $0.id == id }) {
                let row = streams.remove(at: i)
                diagnostics[id] = nil
                announce("Stopped: \(row.title). \(reason)")
            }
        case .diagnostics(let id, let text):
            guard streams.contains(where: { $0.id == id }) else { return }
            if let live = diagnostics[id] {
                if live.text != text { live.text = text }
            } else {
                diagnostics[id] = LiveText(text)
            }
        case .serverProblem(let message):
            announce(message)
        case .controlResult(_, _, let error):
            // Done: the device's new state comes as a device update.
            if let error { announce(error); note(error) }
        case .stopped(let error):
            clients[account] = nil
            disconnect(account)
            if let error { announce("AudioNet stopped in \(name(account)): \(error)") }
            if clients.isEmpty && online { clearOnlineState() }
        }
    }

    // MARK: Start at login

    var launchAtLogin: Bool {
        get { SMAppService.mainApp.status == .enabled }
        set {
            do {
                if newValue { try SMAppService.mainApp.register() } else { try SMAppService.mainApp.unregister() }
            } catch {
                announce("Could not change Start at login: \(error.localizedDescription)")
            }
            objectWillChange.send()
        }
    }

    // MARK: Virtual microphone (macOS driver)

    /// Whether the AudioNet virtual-microphone driver is installed. When it
    /// is, "AudioNet" appears as a place to play a stream, and other apps can
    /// pick "AudioNet" as a microphone.
    @Published var micDriverInstalled = AppModel.isMicDriverInstalled()
    /// An install or uninstall is running (waiting on the admin prompt).
    @Published var micDriverBusy = false
    /// The result of the last install or uninstall, for the status line.
    @Published var micDriverStatus = ""
    /// Whether the one-time offer to install the microphone has been shown.
    @AppStorage("micDriverReminderShown", store: AccountStore.settings)
    var micDriverReminderShown = false

    /// Feeding one of this Mac's microphones into the virtual mic (so you can
    /// talk on a call that uses AudioNet while also streaming into it). Not
    /// remembered between launches — pick a microphone each time — and it
    /// stops when turned off or when AudioNet quits.
    @Published var micMonitorRunning = false
    @Published var micMonitorSource = ""
    @Published var micMonitorStatus = ""
    /// The volume the sent microphone plays into AudioNet at, 0…1 in 5 % steps.
    @Published var micMonitorVolume: Double = 1
    /// Whether the sent microphone is muted (silence, route still open).
    @Published var micMonitorMuted = false

    /// The slider binding for the sent microphone's volume: applied live.
    func micVolume() -> Binding<Double> {
        Binding(get: { self.micMonitorVolume },
                set: { v in
                    self.micMonitorVolume = v
                    setMicToVirtmicVolume(volume: Float(v))
                })
    }

    /// The mute binding for the sent microphone: applied live, independent of
    /// the volume so unmuting restores the chosen level.
    func micMuted() -> Binding<Bool> {
        Binding(get: { self.micMonitorMuted },
                set: { m in
                    self.micMonitorMuted = m
                    setMicToVirtmicMuted(muted: m)
                })
    }

    /// The sent microphone's volume in words, for VoiceOver: "80 percent",
    /// "80 percent, muted".
    var micVolumeText: String {
        let percent = Int((micMonitorVolume * 100).rounded())
        return micMonitorMuted ? "\(percent) percent, muted" : "\(percent) percent"
    }

    /// This Mac's microphones (its input sources), for the picker. The
    /// virtual mic itself is never among them (the engine omits it).
    var inputMics: [Source] { local.sources.filter(\.isInput) }

    static let micDriverPath = "/Library/Audio/Plug-Ins/HAL/AudioNet.driver"

    static func isMicDriverInstalled() -> Bool {
        FileManager.default.fileExists(atPath: micDriverPath)
    }

    /// Re-reads whether the driver is installed (Settings calls this when it
    /// opens, so a change made elsewhere shows).
    func refreshMicDriver() {
        micDriverInstalled = AppModel.isMicDriverInstalled()
    }

    /// The driver that ships inside this copy of AudioNet.
    static var bundledMicDriverPath: String? {
        Bundle.main.resourceURL?.appendingPathComponent("AudioNet.driver").path
    }

    /// The version string in a `.driver` bundle's Info.plist, or nil.
    private static func driverVersion(at path: String) -> String? {
        NSDictionary(contentsOfFile: path + "/Contents/Info.plist")?["CFBundleShortVersionString"] as? String
    }

    /// True when a driver is installed but older than the one bundled with
    /// this app — so the app offers to update it (e.g. after an app update
    /// that carries a driver fix).
    var micDriverNeedsUpdate: Bool {
        guard micDriverInstalled,
              let bundled = AppModel.bundledMicDriverPath,
              let installedVersion = AppModel.driverVersion(at: AppModel.micDriverPath),
              let bundledVersion = AppModel.driverVersion(at: bundled) else { return false }
        return AppModel.versionLess(installedVersion, than: bundledVersion)
    }

    /// Compares dotted numeric versions: "1.5.0" < "1.5.2".
    static func versionLess(_ a: String, than b: String) -> Bool {
        let pa = a.split(separator: ".").map { Int($0) ?? 0 }
        let pb = b.split(separator: ".").map { Int($0) ?? 0 }
        for i in 0 ..< max(pa.count, pb.count) {
            let x = i < pa.count ? pa[i] : 0
            let y = i < pb.count ? pb[i] : 0
            if x != y { return x < y }
        }
        return false
    }

    /// Installs the bundled driver into the system (one administrator
    /// password prompt) and restarts Core Audio. Audio briefly stops while
    /// Core Audio restarts.
    func installMicDriver() {
        guard let src = Bundle.main.resourceURL?
            .appendingPathComponent("AudioNet.driver").path,
            FileManager.default.fileExists(atPath: src) else {
            micDriverStatus = "The microphone driver is missing from this copy of AudioNet."
            announce(micDriverStatus)
            return
        }
        runMicDriver(
            "mkdir -p /Library/Audio/Plug-Ins/HAL"
                + " && rm -rf /Library/Audio/Plug-Ins/HAL/AudioNet.driver"
                + " && cp -R '\(src)' /Library/Audio/Plug-Ins/HAL/"
                + " && chown -R root:wheel /Library/Audio/Plug-Ins/HAL/AudioNet.driver"
                + " && (killall coreaudiod || true)",
            success: "The AudioNet microphone is installed. Other apps can now choose "
                + "\"AudioNet\" as a microphone.",
            failure: "Could not install the AudioNet microphone")
    }

    /// Picks a default microphone for the picker when none is chosen yet or
    /// the chosen one is gone (Settings calls this when it opens).
    func refreshMicMonitor() {
        let mics = inputMics
        if !mics.contains(where: { $0.id == micMonitorSource }) {
            micMonitorSource = (mics.first { $0.isDefault } ?? mics.first)?.id ?? ""
        }
    }

    /// Starts feeding the chosen microphone into the virtual mic, defaulting
    /// to the system default input if none is chosen. Asks for microphone
    /// access first: without it the capture is silent, so AudioNet would
    /// carry nothing.
    func startMicMonitor() {
        Task { @MainActor in
            await requestMicrophoneIfNeeded()
            guard AccountStore.isTestProfile
                || AVCaptureDevice.authorizationStatus(for: .audio) == .authorized else {
                micMonitorStatus = "Microphone access is off, so there is nothing to send. "
                    + "Allow it in System Settings, Privacy and Security, Microphone, AudioNet, "
                    + "then try again."
                announce(micMonitorStatus)
                return
            }
            let mics = inputMics
            let id = mics.contains { $0.id == micMonitorSource }
                ? micMonitorSource
                : (mics.first { $0.isDefault } ?? mics.first)?.id ?? ""
            guard !id.isEmpty else {
                micMonitorStatus = "This Mac has no microphone to send."
                announce(micMonitorStatus)
                return
            }
            do {
                try startMicToVirtmic(sourceId: id)
                setMicToVirtmicVolume(volume: Float(micMonitorVolume))
                setMicToVirtmicMuted(muted: micMonitorMuted)
                micMonitorSource = id
                micMonitorRunning = true
                let name = mics.first { $0.id == id }?.name ?? "the microphone"
                micMonitorStatus = "Sending \(name) to AudioNet."
                announce(micMonitorStatus)
            } catch {
                micMonitorRunning = false
                micMonitorStatus = "Could not send the microphone to AudioNet: \(describe(error))"
                announce(micMonitorStatus)
            }
        }
    }

    /// Stops feeding a microphone into the virtual mic.
    func stopMicMonitor() {
        stopMicToVirtmic()
        micMonitorRunning = false
        micMonitorStatus = "No longer sending a microphone to AudioNet."
        announce(micMonitorStatus)
    }

    /// Removes the driver and restarts Core Audio.
    func uninstallMicDriver() {
        if micMonitorRunning { stopMicMonitor() }
        runMicDriver(
            "rm -rf /Library/Audio/Plug-Ins/HAL/AudioNet.driver && (killall coreaudiod || true)",
            success: "The AudioNet microphone is removed.",
            failure: "Could not remove the AudioNet microphone")
    }

    private func runMicDriver(_ shell: String, success: String, failure: String) {
        micDriverBusy = true
        micDriverStatus = ""
        Task.detached {
            let error = AppModel.runAdmin(shell)
            await MainActor.run {
                self.micDriverBusy = false
                self.refreshMicDriver()
                if let error {
                    self.micDriverStatus = error == "Cancelled."
                        ? "\(failure): cancelled." : "\(failure): \(error)"
                } else {
                    self.micDriverStatus = success
                }
                self.announce(self.micDriverStatus)
            }
        }
    }

    /// Runs a shell command as administrator, with one native password
    /// prompt. Returns an error in words, or nil on success.
    nonisolated static func runAdmin(_ shell: String) -> String? {
        let source = "do shell script \"\(shell)\" with administrator privileges"
        let task = Process()
        task.executableURL = URL(fileURLWithPath: "/usr/bin/osascript")
        task.arguments = ["-e", source]
        let errPipe = Pipe()
        task.standardError = errPipe
        do {
            try task.run()
        } catch {
            return error.localizedDescription
        }
        task.waitUntilExit()
        if task.terminationStatus != 0 {
            let data = errPipe.fileHandleForReading.readDataToEndOfFile()
            let msg = (String(data: data, encoding: .utf8) ?? "")
                .trimmingCharacters(in: .whitespacesAndNewlines)
            if msg.contains("-128") || msg.lowercased().contains("cancel") {
                return "Cancelled."
            }
            return msg.isEmpty ? "Authorization failed." : msg
        }
        return nil
    }
}

/// An error in words.
/// After a wrong password, points to "Forgot Password?".
func forgotHint(_ error: Error) -> String {
    describe(error).contains("password is incorrect")
        ? " If you forgot the password, choose Forgot Password?." : ""
}

func describe(_ error: Error) -> String {
    if case let AudioNetError.Failed(message) = error { return message }
    return error.localizedDescription
}
