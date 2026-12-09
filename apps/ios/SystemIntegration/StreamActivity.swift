import ActivityKit
import Foundation

// A Live Activity for each running stream (Lock Screen and Dynamic Island),
// shared by the app (which starts, updates and ends it) and the controls
// extension (which draws it). Mirrors TeamTalk NG: one activity per stream.

struct StreamActivityAttributes: ActivityAttributes {
    /// The stream's session id (its buttons act on it).
    let streamId: String
    /// The account the stream runs in.
    let account: String

    struct ContentState: Codable, Hashable, Sendable {
        var title: String
        /// The engine's state text ("Starting", "Playing"...).
        var state: String
        /// 0 to 1.
        var volume: Double
        var muted: Bool
        /// "80 percent" / "80 percent, muted", for VoiceOver and the UI.
        var volumeText: String
    }
}
