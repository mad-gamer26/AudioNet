import Foundation

// The app side of the stream intents (Siri, Shortcuts, Control Center, Live
// Activity buttons). Runs on the main actor, acts on the live AppModel, and
// returns a short spoken line. A nil id means every running stream.
@MainActor
enum StreamActions {
    private static func targets(_ id: String?) -> [StreamRow] {
        guard let m = AppModel.shared else { return [] }
        if let id { return m.streams.filter { $0.id == id } }
        return m.streams
    }

    @discardableResult
    static func mute(_ id: String?, _ action: SwitchAction) -> String {
        guard let m = AppModel.shared else { return "Open AudioNet and try again." }
        let rows = targets(id)
        guard !rows.isEmpty else { return "No stream is running." }
        for r in rows {
            let want = action.resolve(r.muted)
            if r.muted != want { m.muted(r.id).wrappedValue = want }
        }
        if rows.count == 1 {
            let now = m.streams.first { $0.id == rows[0].id }?.muted ?? false
            return now ? "Muted \(rows[0].title)." : "Unmuted \(rows[0].title)."
        }
        return "Done."
    }

    @discardableResult
    static func stop(_ id: String?) -> String {
        guard let m = AppModel.shared else { return "Open AudioNet and try again." }
        let rows = targets(id)
        guard !rows.isEmpty else { return "No stream is running." }
        for r in rows { m.stopStream(r) }
        return rows.count == 1 ? "Stopped \(rows[0].title)." : "Stopped \(rows.count) streams."
    }

    @discardableResult
    static func stepVolume(_ id: String?, up: Bool) -> String {
        guard let m = AppModel.shared else { return "Open AudioNet and try again." }
        let rows = targets(id)
        guard !rows.isEmpty else { return "No stream is running." }
        for r in rows { m.stepVolume(r.id, up: up) }
        if rows.count == 1, let r = m.streams.first(where: { $0.id == rows[0].id }) {
            return "\(r.title): \(m.volumeText(r))."
        }
        return up ? "Louder." : "Quieter."
    }
}
