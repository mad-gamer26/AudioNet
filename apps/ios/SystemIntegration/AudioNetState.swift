import Foundation

/// The small bits of stream state the app shares with the controls extension
/// through the App Group: the running streams (for the configurable controls'
/// pickers and the Shortcuts app) and their mute state (for the Control
/// Center switches). The app writes it; the extension reads it.
enum AudioNetState {
    private static var store: UserDefaults? { UserDefaults(suiteName: audionetAppGroup) }

    static func publish(_ streams: [(id: String, title: String, muted: Bool)]) {
        let pairs = streams.map { StreamEntity.Pair(id: $0.id, title: $0.title) }
        store?.set(try? JSONEncoder().encode(pairs), forKey: "streams")
        let muted = Dictionary(streams.map { ($0.id, $0.muted) }, uniquingKeysWith: { a, _ in a })
        store?.set(try? JSONEncoder().encode(muted), forKey: "muted")
        store?.set(!streams.isEmpty && streams.allSatisfy { $0.muted }, forKey: "allMuted")
    }

    static var allMuted: Bool { store?.bool(forKey: "allMuted") ?? false }

    static func muted(_ id: String) -> Bool {
        guard let data = store?.data(forKey: "muted"),
              let map = try? JSONDecoder().decode([String: Bool].self, from: data) else { return false }
        return map[id] ?? false
    }
}
