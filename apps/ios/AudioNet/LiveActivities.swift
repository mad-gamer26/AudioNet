import ActivityKit
import Foundation
import WidgetKit

/// The Live Activities: one for each running stream (Lock Screen and Dynamic
/// Island), started when the stream starts, updated as its volume/mute/state
/// change, ended when it stops. Also keeps the App Group (for Control Center's
/// controls and the Shortcuts app) up to date. Mirrors TeamTalk NG's
/// one-activity-per-connection.
///
/// `Activity` is not Sendable, so every call that touches one runs in a
/// detached (nonisolated) task; the main actor only ever hands it a Sendable
/// snapshot of what each stream should show.
@MainActor
final class LiveActivities {
    static let shared = LiveActivities()

    private let defaults = UserDefaults.standard

    /// One stream's desired Live Activity, computed on the main actor.
    private struct Plan: Sendable {
        let id: String
        let account: String
        let state: StreamActivityAttributes.ContentState
    }

    /// Whether to show Live Activities at all (Settings → AudioNet can also
    /// turn them off system-wide).
    var enabled: Bool {
        didSet { defaults.set(enabled, forKey: "live.enabled"); if !enabled { endAll() } else { apply(latest) } }
    }

    private init() {
        enabled = defaults.object(forKey: "live.enabled") as? Bool ?? true
    }

    var allowedBySystem: Bool { ActivityAuthorizationInfo().areActivitiesEnabled }

    /// At launch, end any activities left from a previous run (the app was
    /// closed or crashed while streaming), since those streams are gone.
    func endLeftovers() {
        Task.detached {
            for a in Activity<StreamActivityAttributes>.activities {
                await a.end(nil, dismissalPolicy: .immediate)
            }
        }
    }

    // MARK: Updates

    private var latest: [StreamRow] = []
    private var throttled = false

    /// Called whenever the streams — or their volume, mute or state — change.
    func sync(_ streams: [StreamRow]) {
        latest = streams
        AudioNetState.publish(streams.map { ($0.id, $0.title, $0.muted) })
        reloadControls()
        guard !throttled else { return }
        throttled = true
        Task { @MainActor in
            try? await Task.sleep(for: .milliseconds(300))
            throttled = false
            apply(latest)
        }
    }

    private func state(_ r: StreamRow) -> StreamActivityAttributes.ContentState {
        .init(title: r.title, state: r.state.capitalized, volume: r.volume, muted: r.muted,
              volumeText: volumeText(r))
    }

    private func volumeText(_ r: StreamRow) -> String {
        let percent = Int((r.volume * 100).rounded())
        return r.muted ? "\(percent) percent, muted" : "\(percent) percent"
    }

    private func apply(_ streams: [StreamRow]) {
        guard enabled, allowedBySystem else { endAll(); return }
        let plans = streams.map { Plan(id: $0.id, account: $0.account, state: state($0)) }
        Task.detached {
            let ids = Set(plans.map { $0.id })
            for a in Activity<StreamActivityAttributes>.activities where !ids.contains(a.attributes.streamId) {
                await a.end(nil, dismissalPolicy: .immediate)
            }
            for p in plans {
                let content = ActivityContent(state: p.state, staleDate: nil)
                if let a = Activity<StreamActivityAttributes>.activities.first(where: { $0.attributes.streamId == p.id }) {
                    if a.content.state != content.state { await a.update(content) }
                } else {
                    _ = try? Activity.request(
                        attributes: StreamActivityAttributes(streamId: p.id, account: p.account),
                        content: content, pushType: nil)
                }
            }
        }
    }

    private func endAll() {
        Task.detached {
            for a in Activity<StreamActivityAttributes>.activities {
                await a.end(nil, dismissalPolicy: .immediate)
            }
        }
    }

    private func reloadControls() {
        if #available(iOS 18.0, *) { ControlCenter.shared.reloadAllControls() }
    }
}
