import ActivityKit
import AppIntents
import SwiftUI
import WidgetKit

/// One Live Activity per stream: its title and state, and interactive buttons
/// for mute/unmute, quieter, louder and stop. On the Lock Screen and in the
/// Dynamic Island.
struct StreamActivityWidget: Widget {
    var body: some WidgetConfiguration {
        ActivityConfiguration(for: StreamActivityAttributes.self) { context in
            LockScreenView(streamId: context.attributes.streamId, state: context.state)
                .padding()
        } dynamicIsland: { context in
            DynamicIsland {
                DynamicIslandExpandedRegion(.leading) {
                    Image(systemName: context.state.muted ? "speaker.slash.fill" : "speaker.wave.2.fill")
                        .accessibilityLabel(context.state.muted ? "Muted" : "Playing")
                }
                DynamicIslandExpandedRegion(.trailing) {
                    Text("\(percent(context.state.volume))%")
                        .accessibilityLabel(context.state.volumeText)
                }
                DynamicIslandExpandedRegion(.center) {
                    Text(context.state.title).font(.headline).lineLimit(1)
                }
                DynamicIslandExpandedRegion(.bottom) {
                    ControlsRow(streamId: context.attributes.streamId, muted: context.state.muted)
                }
            } compactLeading: {
                Image(systemName: context.state.muted ? "speaker.slash.fill" : "speaker.wave.2.fill")
                    .accessibilityLabel(context.state.muted ? "Muted" : "Playing")
            } compactTrailing: {
                Text("\(percent(context.state.volume))%").font(.caption2)
                    .accessibilityLabel(context.state.volumeText)
            } minimal: {
                Image(systemName: context.state.muted ? "speaker.slash.fill" : "speaker.wave.2.fill")
                    .accessibilityLabel(context.state.title + ", " + context.state.volumeText)
            }
        }
    }

    private func percent(_ v: Double) -> Int { Int((v * 100).rounded()) }
}

private struct LockScreenView: View {
    let streamId: String
    let state: StreamActivityAttributes.ContentState
    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            Text(state.title).font(.headline).lineLimit(1)
            Text("\(state.state) \u{00B7} \(state.volumeText)")
                .font(.subheadline).foregroundStyle(.secondary)
            ControlsRow(streamId: streamId, muted: state.muted)
        }
    }
}

/// The four interactive buttons. Each runs a LiveActivityIntent, so it acts in
/// the app (woken in the background if need be). VoiceOver reads the labels.
private struct ControlsRow: View {
    let streamId: String
    let muted: Bool
    var body: some View {
        HStack(spacing: 10) {
            Button(intent: ToggleMuteIntent(streamId: streamId)) {
                Image(systemName: muted ? "speaker.slash.fill" : "speaker.fill")
            }
            .accessibilityLabel(muted ? "Unmute" : "Mute")
            Button(intent: AdjustVolumeIntent(streamId: streamId, up: false)) {
                Image(systemName: "speaker.wave.1.fill")
            }
            .accessibilityLabel("Decrease volume")
            Button(intent: AdjustVolumeIntent(streamId: streamId, up: true)) {
                Image(systemName: "speaker.wave.3.fill")
            }
            .accessibilityLabel("Increase volume")
            Button(intent: StopStreamIntent(streamId: streamId)) {
                Image(systemName: "stop.fill")
            }
            .accessibilityLabel("Stop")
        }
        .buttonStyle(.bordered)
    }
}
