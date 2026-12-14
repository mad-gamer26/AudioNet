import AppIntents
import Foundation

// Siri, the Shortcuts app, Control Center and the Live Activity buttons:
// mute/unmute, stop, and volume up/down for a stream. Built into both the app
// and the controls extension; as Live Activity intents they always run in the
// app (started in the background if need be), where the engine is. A stream
// left out (nil) means every running stream.

let audionetAppGroup = "group.com.matthewdovi.AudioNet"

struct AudioShortcutProblem: Error, CustomLocalizedStringResourceConvertible {
    let text: String
    init(_ text: String) { self.text = text }
    var localizedStringResource: LocalizedStringResource { "\(text)" }
}

enum SwitchAction: String, AppEnum {
    case on, off, toggle
    static let typeDisplayRepresentation: TypeDisplayRepresentation = "On or off"
    static let caseDisplayRepresentations: [SwitchAction: DisplayRepresentation] = [
        .on: "On", .off: "Off", .toggle: "Switch",
    ]
    func resolve(_ now: Bool) -> Bool {
        switch self {
        case .on: true
        case .off: false
        case .toggle: !now
        }
    }
}

enum VolumeDirection: String, AppEnum {
    case up, down
    static let typeDisplayRepresentation: TypeDisplayRepresentation = "Louder or quieter"
    static let caseDisplayRepresentations: [VolumeDirection: DisplayRepresentation] = [
        .up: "Louder", .down: "Quieter",
    ]
}

/// A running stream, for the Shortcuts app and the configurable controls. The
/// app publishes the list to the App Group; the extension reads it there.
struct StreamEntity: AppEntity, Identifiable {
    let id: String
    var title: String

    static let typeDisplayRepresentation: TypeDisplayRepresentation = "Stream"
    var displayRepresentation: DisplayRepresentation { DisplayRepresentation(title: "\(title)") }
    static let defaultQuery = StreamEntityQuery()

    struct Pair: Codable { let id: String; let title: String }

    /// The streams the app last published to the App Group.
    static func published() -> [StreamEntity] {
        guard let d = UserDefaults(suiteName: audionetAppGroup),
              let data = d.data(forKey: "streams"),
              let rows = try? JSONDecoder().decode([Pair].self, from: data) else { return [] }
        return rows.map { StreamEntity(id: $0.id, title: $0.title) }
    }
}

struct StreamEntityQuery: EntityQuery {
    func entities(for identifiers: [String]) async throws -> [StreamEntity] {
        StreamEntity.published().filter { identifiers.contains($0.id) }
    }
    func suggestedEntities() async throws -> [StreamEntity] { StreamEntity.published() }
}

struct ToggleMuteIntent: LiveActivityIntent {
    static let title: LocalizedStringResource = "Mute or Unmute a Stream"
    static let description = IntentDescription("Mutes or unmutes a stream on this device. Leave the stream out for every running stream.")
    @Parameter(title: "Mute", default: .toggle) var action: SwitchAction
    @Parameter(title: "Stream") var stream: StreamEntity?
    static var parameterSummary: some ParameterSummary { Summary("Mute \(\.$action) \(\.$stream)") }

    init() {}
    init(streamId: String?, action: SwitchAction = .toggle) {
        self.action = action
        stream = streamId.map { StreamEntity(id: $0, title: "") }
    }

    @MainActor
    func perform() async throws -> some IntentResult & ProvidesDialog {
        #if AUDIONET_APP
        let said = StreamActions.mute(stream?.id, action)
        #else
        let said = "Open AudioNet and try again."
        #endif
        return .result(dialog: "\(said)")
    }
}

struct StopStreamIntent: LiveActivityIntent {
    static let title: LocalizedStringResource = "Stop a Stream"
    static let description = IntentDescription("Stops a stream on this device. Leave the stream out for every running stream.")
    @Parameter(title: "Stream") var stream: StreamEntity?
    static var parameterSummary: some ParameterSummary { Summary("Stop \(\.$stream)") }

    init() {}
    init(streamId: String?) { stream = streamId.map { StreamEntity(id: $0, title: "") } }

    @MainActor
    func perform() async throws -> some IntentResult & ProvidesDialog {
        #if AUDIONET_APP
        let said = StreamActions.stop(stream?.id)
        #else
        let said = "Open AudioNet and try again."
        #endif
        return .result(dialog: "\(said)")
    }
}

struct AdjustVolumeIntent: LiveActivityIntent {
    static let title: LocalizedStringResource = "Change a Stream's Volume"
    static let description = IntentDescription("Louder or quieter by 5 percent on this device. Leave the stream out for every running stream.")
    @Parameter(title: "Direction", default: .up) var direction: VolumeDirection
    @Parameter(title: "Stream") var stream: StreamEntity?
    static var parameterSummary: some ParameterSummary { Summary("Make \(\.$stream) \(\.$direction)") }

    init() {}
    init(streamId: String?, up: Bool) {
        direction = up ? .up : .down
        stream = streamId.map { StreamEntity(id: $0, title: "") }
    }

    @MainActor
    func perform() async throws -> some IntentResult & ProvidesDialog {
        let up = direction == .up
        #if AUDIONET_APP
        let said = StreamActions.stepVolume(stream?.id, up: up)
        #else
        let said = "Open AudioNet and try again."
        #endif
        return .result(dialog: "\(said)")
    }
}

/// Control Center's mute switch for a stream (or every stream when none is set).
struct MuteValueIntent: SetValueIntent, LiveActivityIntent {
    static let title: LocalizedStringResource = "Mute Stream"
    @Parameter(title: "Muted") var value: Bool
    @Parameter(title: "Stream") var stream: StreamEntity?

    init() {}
    init(streamId: String?) { stream = streamId.map { StreamEntity(id: $0, title: "") } }

    @MainActor
    func perform() async throws -> some IntentResult {
        #if AUDIONET_APP
        _ = StreamActions.mute(stream?.id, value ? .on : .off)
        #endif
        return .result()
    }
}

struct AudioNetShortcuts: AppShortcutsProvider {
    static var appShortcuts: [AppShortcut] {
        AppShortcut(intent: ToggleMuteIntent(),
                    phrases: ["Mute in \(.applicationName)", "Unmute in \(.applicationName)"],
                    shortTitle: "Mute or Unmute", systemImageName: "speaker.slash")
        AppShortcut(intent: StopStreamIntent(),
                    phrases: ["Stop a stream in \(.applicationName)"],
                    shortTitle: "Stop Stream", systemImageName: "stop.circle")
        AppShortcut(intent: AdjustVolumeIntent(),
                    phrases: ["Change volume in \(.applicationName)"],
                    shortTitle: "Change Volume", systemImageName: "speaker.wave.2")
    }
}
