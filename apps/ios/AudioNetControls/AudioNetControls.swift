import AppIntents
import SwiftUI
import WidgetKit

/// The extension: the per-stream Live Activity (iOS 17) and Control Center's
/// controls (iOS 18). These act on every running stream; each runs a
/// LiveActivityIntent in the app, so the mute button flips each stream's real
/// state there. The Action Button can be set to any of them.
///
/// Per-stream *configurable* controls (pick one stream when you add the
/// control) also exist in the code but need an App Group capability on the
/// App ID; they're left out of this bundle until that's enabled.
@main
struct AudioNetControls: WidgetBundle {
    var body: some Widget {
        StreamActivityWidget()
        if #available(iOSApplicationExtension 18.0, *) {
            MuteAllControl()
            StopAllControl()
            VolumeUpAllControl()
            VolumeDownAllControl()
        }
    }
}

@available(iOSApplicationExtension 18.0, *)
struct MuteAllControl: ControlWidget {
    var body: some ControlWidgetConfiguration {
        StaticControlConfiguration(kind: "AudioNet.mute-all") {
            ControlWidgetButton(action: ToggleMuteIntent(streamId: nil)) {
                Label("Mute or Unmute Streams", systemImage: "speaker.slash.fill")
            }
        }
        .displayName("Mute or Unmute All Streams")
        .description("Flips mute for every running stream on this iPhone.")
    }
}

@available(iOSApplicationExtension 18.0, *)
struct StopAllControl: ControlWidget {
    var body: some ControlWidgetConfiguration {
        StaticControlConfiguration(kind: "AudioNet.stop-all") {
            ControlWidgetButton(action: StopStreamIntent(streamId: nil)) {
                Label("Stop All Streams", systemImage: "stop.fill")
            }
        }
        .displayName("Stop All Streams")
        .description("Stops every running stream on this iPhone.")
    }
}

@available(iOSApplicationExtension 18.0, *)
struct VolumeUpAllControl: ControlWidget {
    var body: some ControlWidgetConfiguration {
        StaticControlConfiguration(kind: "AudioNet.volume-up-all") {
            ControlWidgetButton(action: AdjustVolumeIntent(streamId: nil, up: true)) {
                Label("Louder (All Streams)", systemImage: "speaker.wave.3.fill")
            }
        }
        .displayName("Louder — All Streams")
        .description("Raises the volume of every running stream.")
    }
}

@available(iOSApplicationExtension 18.0, *)
struct VolumeDownAllControl: ControlWidget {
    var body: some ControlWidgetConfiguration {
        StaticControlConfiguration(kind: "AudioNet.volume-down-all") {
            ControlWidgetButton(action: AdjustVolumeIntent(streamId: nil, up: false)) {
                Label("Quieter (All Streams)", systemImage: "speaker.wave.1.fill")
            }
        }
        .displayName("Quieter — All Streams")
        .description("Lowers the volume of every running stream.")
    }
}
