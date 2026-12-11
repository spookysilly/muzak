//! The one audio output the Rust pipeline (Spotify) plays into. It always
//! follows the macOS system default output: through
//! `AVSampleBufferAudioRenderer` (spatial audio capable) for local devices on
//! macOS, and through Rune's CoreAudio output otherwise, e.g. when the system
//! default is an AirPlay speaker picked in Control Center.

use std::sync::Arc;

use rune::{AudioEvent, AudioOutput, AudioOutputState, AudioPushError, Waker};

#[cfg(target_os = "macos")]
use super::spatial_macos::{SpatialMacAudioOutput, SpatialMacState};

#[derive(Clone)]
pub(super) enum ActiveAudioOutput {
    Rune {
        output: AudioOutput,
        is_airplay_default: bool,
    },
    #[cfg(target_os = "macos")]
    SpatialMac(Arc<SpatialMacAudioOutput>),
}

impl ActiveAudioOutput {
    pub(super) fn from_rune(output: AudioOutput, is_airplay_default: bool, volume: f32) -> Self {
        output.set_volume(clamp_volume(volume));
        Self::Rune {
            output,
            is_airplay_default,
        }
    }

    #[cfg(target_os = "macos")]
    pub(super) fn from_spatial_mac(inner: SpatialMacAudioOutput, volume: f32) -> Self {
        inner.set_volume(clamp_volume(volume));
        Self::SpatialMac(Arc::new(inner))
    }

    /// The Rune output, if this can be kept warm for the next track.
    pub(super) fn into_reusable_rune(self) -> Option<(AudioOutput, bool)> {
        match self {
            Self::Rune {
                output,
                is_airplay_default,
            } => Some((output, is_airplay_default)),
            #[cfg(target_os = "macos")]
            Self::SpatialMac(_) => None,
        }
    }

    pub(super) fn play(&self) {
        match self {
            Self::Rune { output, .. } => output.play(),
            #[cfg(target_os = "macos")]
            Self::SpatialMac(inner) => inner.play(),
        }
    }

    pub(super) fn pause(&self) {
        match self {
            Self::Rune { output, .. } => output.pause(),
            #[cfg(target_os = "macos")]
            Self::SpatialMac(inner) => inner.pause(),
        }
    }

    pub(super) fn flush(&self) {
        match self {
            Self::Rune { output, .. } => output.flush(),
            #[cfg(target_os = "macos")]
            Self::SpatialMac(inner) => inner.flush(),
        }
    }

    pub(super) fn finish(&self) {
        match self {
            Self::Rune { output, .. } => output.finish(),
            #[cfg(target_os = "macos")]
            Self::SpatialMac(inner) => inner.finish(),
        }
    }

    pub(super) fn queued_frames(&self) -> u64 {
        match self {
            Self::Rune { output, .. } => output.position().queued_frames(),
            #[cfg(target_os = "macos")]
            Self::SpatialMac(inner) => inner.queued_frames(),
        }
    }

    pub(super) fn push_f32(&self, pcm: &[f32]) -> Result<usize, AudioPushError> {
        match self {
            Self::Rune { output, .. } => output.push_f32(pcm),
            #[cfg(target_os = "macos")]
            Self::SpatialMac(inner) => inner.push_f32(pcm),
        }
    }

    pub(super) fn set_volume(&self, volume: f32) {
        if !volume.is_finite() {
            return;
        }
        let clamped = clamp_volume(volume);
        match self {
            Self::Rune { output, .. } => output.set_volume(clamped),
            #[cfg(target_os = "macos")]
            Self::SpatialMac(inner) => inner.set_volume(clamped),
        }
    }

    pub(super) fn set_muted(&self, muted: bool) {
        match self {
            Self::Rune { output, .. } => output.set_muted(muted),
            #[cfg(target_os = "macos")]
            Self::SpatialMac(inner) => inner.set_muted(muted),
        }
    }

    pub(super) fn set_waker(&self, waker: Waker) {
        if let Self::Rune { output, .. } = self {
            output.set_waker(waker);
        }
    }

    pub(super) fn heard_frames(&self) -> u64 {
        match self {
            Self::Rune { output, .. } => output.heard_frames(),
            #[cfg(target_os = "macos")]
            Self::SpatialMac(inner) => inner.heard_frames(),
        }
    }

    pub(super) fn state(&self) -> AudioOutputState {
        match self {
            Self::Rune { output, .. } => output.state(),
            #[cfg(target_os = "macos")]
            Self::SpatialMac(inner) => match inner.state() {
                SpatialMacState::Playing => AudioOutputState::Playing,
                SpatialMacState::Paused => AudioOutputState::Paused,
                SpatialMacState::Draining => AudioOutputState::Draining,
                SpatialMacState::Ended => AudioOutputState::Ended,
                SpatialMacState::DeviceLost => AudioOutputState::DeviceLost(
                    "AVSampleBufferAudioRenderer output device lost".to_string(),
                ),
            },
        }
    }

    pub(super) fn take_events(&self) -> Vec<AudioEvent> {
        match self {
            Self::Rune { output, .. } => output.take_events(),
            #[cfg(target_os = "macos")]
            Self::SpatialMac(_) => Vec::new(),
        }
    }
}

fn clamp_volume(volume: f32) -> f32 {
    if volume.is_finite() {
        volume.clamp(0.0, 1.0)
    } else {
        1.0
    }
}
