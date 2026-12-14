//! Adapts the macOS virtual-microphone writer (in `audionet-coreaudio`,
//! where the unsafe shared-memory code lives) to the node's audio traits.

#![cfg(target_os = "macos")]

use crate::audio::{StreamGuard, StreamUse};
use audionet_audio::render::RenderSource;
use audionet_coreaudio::virtmic;

/// Is the virtual-microphone driver installed? Offered as a destination
/// only then.
pub fn is_installed() -> bool {
    virtmic::is_installed()
}

/// Starts playing `source` into the virtual microphone. Returns the stream
/// guard and a description of the destination.
pub fn open(source: Box<dyn RenderSource>) -> Result<(Box<dyn StreamGuard>, String), String> {
    let handle = virtmic::open(source)?;
    Ok((
        Box::new(VirtMicGuard {
            _handle: handle,
            _use: StreamUse::begin(false),
        }),
        "AudioNet microphone".to_owned(),
    ))
}

/// Holds the writer handle (stops the stream when dropped) and counts as an
/// open stream for the audio-use hook.
struct VirtMicGuard {
    _handle: virtmic::VirtMicHandle,
    _use: StreamUse,
}

impl std::fmt::Debug for VirtMicGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VirtMicGuard").finish_non_exhaustive()
    }
}

impl StreamGuard for VirtMicGuard {
    fn failure(&mut self) -> Option<String> {
        None
    }
}
