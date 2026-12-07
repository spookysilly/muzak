#![cfg(target_os = "macos")]
#![allow(dead_code, unsafe_code)]

use std::ffi::{CString, c_char};
use std::ptr::NonNull;

use coreaudio::{
    AudioObject, DEVICE_IS_ALIVE, Device, MissingQualifier, SYSTEM_TRANSLATE_UID_TO_DEVICE, Scope,
    System,
};
use rune::AudioPushError;

const MAX_CHANNELS: u16 = 8;
const MAX_SAMPLE_RATE: u32 = 768_000;

#[repr(C)]
struct MuzakSpatialRenderer {
    _private: [u8; 0],
}

unsafe extern "C" {
    fn muzak_spatial_create(
        sample_rate: u32,
        channels: u16,
        device_uid_nullable: *const c_char,
        initial_volume: f32,
        initial_muted: bool,
    ) -> *mut MuzakSpatialRenderer;
    fn muzak_spatial_destroy(handle: *mut MuzakSpatialRenderer);
    fn muzak_spatial_play(handle: *mut MuzakSpatialRenderer);
    fn muzak_spatial_pause(handle: *mut MuzakSpatialRenderer);
    fn muzak_spatial_flush(handle: *mut MuzakSpatialRenderer);
    fn muzak_spatial_finish(handle: *mut MuzakSpatialRenderer);
    fn muzak_spatial_push_f32(
        handle: *mut MuzakSpatialRenderer,
        samples: *const f32,
        sample_count: usize,
        out_written_samples: *mut usize,
    ) -> i32;
    fn muzak_spatial_set_volume(handle: *mut MuzakSpatialRenderer, volume: f32);
    fn muzak_spatial_set_muted(handle: *mut MuzakSpatialRenderer, muted: bool);
    fn muzak_spatial_queued_frames(handle: *mut MuzakSpatialRenderer) -> u64;
    fn muzak_spatial_heard_frames(handle: *mut MuzakSpatialRenderer) -> u64;
    fn muzak_spatial_state(handle: *mut MuzakSpatialRenderer) -> i32;
    fn muzak_spatial_allowed_spatialization_formats(handle: *const MuzakSpatialRenderer) -> u64;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SpatialMacState {
    Playing,
    Paused,
    Draining,
    Ended,
    DeviceLost,
}

pub struct SpatialMacAudioOutput {
    raw: NonNull<MuzakSpatialRenderer>,
    channels: u16,
    target_device: Option<AudioObject<Device>>,
}

// The Objective-C engine serializes AVFoundation/CoreMedia mutations on a private serial
// dispatch queue and guards shared state with os_unfair_lock.
unsafe impl Send for SpatialMacAudioOutput {}
unsafe impl Sync for SpatialMacAudioOutput {}

impl Drop for SpatialMacAudioOutput {
    fn drop(&mut self) {
        unsafe {
            muzak_spatial_destroy(self.raw.as_ptr());
        }
    }
}

fn resolve_alive_output_device(uid: &str) -> Result<AudioObject<Device>, String> {
    let system = AudioObject::<System>::default();
    let translated_id = system
        .get_property(SYSTEM_TRANSLATE_UID_TO_DEVICE.with_qualifier(uid.to_string()))
        .map_err(|err| format!("Failed to resolve CoreAudio output device '{uid}': {err}"))?;
    if translated_id == 0 {
        return Err(format!("CoreAudio output device '{uid}' was not found"));
    }

    let device = AudioObject::<Device>::from(translated_id);
    let has_output_streams = device
        .streams_with_scope(Scope::Output)
        .is_ok_and(|streams| !streams.is_empty());
    if !has_output_streams {
        return Err(format!(
            "CoreAudio device '{uid}' has no output streams"
        ));
    }

    if !device.get_property(DEVICE_IS_ALIVE).unwrap_or(false) {
        return Err(format!("CoreAudio output device '{uid}' is not alive"));
    }

    Ok(device)
}

impl SpatialMacAudioOutput {
    pub fn open(
        sample_rate: u32,
        channels: u16,
        device_uid: Option<&str>,
        initial_volume: f32,
        initial_muted: bool,
    ) -> Result<Self, String> {
        if sample_rate == 0 || sample_rate > MAX_SAMPLE_RATE {
            return Err(format!(
                "Unsupported sample rate {sample_rate} (expected 1..={MAX_SAMPLE_RATE})"
            ));
        }
        if channels == 0 || channels > MAX_CHANNELS {
            return Err(format!(
                "Unsupported channel count {channels} (expected 1..={MAX_CHANNELS})"
            ));
        }

        let (uid_cstr, target_device) = match device_uid {
            Some(uid) => {
                if uid.trim().is_empty() {
                    return Err("CoreAudio output device UID cannot be empty".to_string());
                }
                let cstr = CString::new(uid).map_err(|_| {
                    "CoreAudio output device UID cannot contain interior NUL bytes".to_string()
                })?;
                let device = resolve_alive_output_device(uid)?;
                (Some(cstr), Some(device))
            }
            None => (None, None),
        };

        let uid_ptr = uid_cstr
            .as_ref()
            .map_or(std::ptr::null(), |cstr| cstr.as_ptr());

        let ptr = unsafe {
            muzak_spatial_create(
                sample_rate,
                channels,
                uid_ptr,
                initial_volume,
                initial_muted,
            )
        };
        let raw = NonNull::new(ptr).ok_or_else(|| {
            "Failed to initialize macOS AVSampleBufferAudioRenderer output".to_string()
        })?;

        Ok(Self {
            raw,
            channels,
            target_device,
        })
    }

    fn is_target_device_alive(&self) -> bool {
        match self.target_device {
            Some(device) => device.get_property(DEVICE_IS_ALIVE).unwrap_or(false),
            None => true,
        }
    }

    pub fn play(&self) {
        unsafe {
            muzak_spatial_play(self.raw.as_ptr());
        }
    }

    pub fn pause(&self) {
        unsafe {
            muzak_spatial_pause(self.raw.as_ptr());
        }
    }

    pub fn flush(&self) {
        unsafe {
            muzak_spatial_flush(self.raw.as_ptr());
        }
    }

    pub fn finish(&self) {
        unsafe {
            muzak_spatial_finish(self.raw.as_ptr());
        }
    }

    /// Pushes interleaved f32 PCM samples. Returns `Ok(written_frames)` (FRAMES, not samples!).
    pub fn push_f32(&self, pcm: &[f32]) -> Result<usize, AudioPushError> {
        if pcm.is_empty() {
            return Ok(0);
        }
        let ch = usize::from(self.channels);
        if !pcm.len().is_multiple_of(ch) {
            return Err(AudioPushError::Unaligned);
        }
        if !self.is_target_device_alive() {
            return Err(AudioPushError::DeviceLost);
        }

        let mut written_samples: usize = 0;
        let status = unsafe {
            muzak_spatial_push_f32(
                self.raw.as_ptr(),
                pcm.as_ptr(),
                pcm.len(),
                &mut written_samples,
            )
        };

        match status {
            0 => Ok(written_samples / ch),
            1 => Err(AudioPushError::Full),
            2 => Err(AudioPushError::Draining),
            3 => Err(AudioPushError::DeviceLost),
            _ => Err(AudioPushError::Unaligned),
        }
    }

    pub fn set_volume(&self, volume: f32) {
        unsafe {
            muzak_spatial_set_volume(self.raw.as_ptr(), volume);
        }
    }

    pub fn set_muted(&self, muted: bool) {
        unsafe {
            muzak_spatial_set_muted(self.raw.as_ptr(), muted);
        }
    }

    pub fn queued_frames(&self) -> u64 {
        unsafe { muzak_spatial_queued_frames(self.raw.as_ptr()) }
    }

    pub fn heard_frames(&self) -> u64 {
        unsafe { muzak_spatial_heard_frames(self.raw.as_ptr()) }
    }

    pub fn state(&self) -> SpatialMacState {
        if !self.is_target_device_alive() {
            return SpatialMacState::DeviceLost;
        }
        match unsafe { muzak_spatial_state(self.raw.as_ptr()) } {
            0 => SpatialMacState::Playing,
            1 => SpatialMacState::Paused,
            2 => SpatialMacState::Draining,
            3 => SpatialMacState::Ended,
            _ => SpatialMacState::DeviceLost,
        }
    }

    pub fn allowed_spatialization_formats(&self) -> u64 {
        unsafe { muzak_spatial_allowed_spatialization_formats(self.raw.as_ptr()) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;
    use std::time::{Duration, Instant};

    const SAMPLE_RATE: u32 = 48_000;
    const CHANNELS: u16 = 2;

    #[test]
    fn spatial_macos_default_device_lifecycle() {
        let output = SpatialMacAudioOutput::open(SAMPLE_RATE, CHANNELS, None, 1.0, false)
            .expect("should open default macOS spatial audio output");

        // AVAudioSpatializationFormatMonoStereoAndMultichannel == 0x7 on macOS 12+.
        assert_eq!(output.allowed_spatialization_formats(), 0x7);
        assert_eq!(output.state(), SpatialMacState::Paused);

        // Push 0.5s (24,000 stereo frames = 48,000 f32 samples) of silence.
        let half_sec_frames = 24_000usize;
        let silence = vec![0.0f32; half_sec_frames * usize::from(CHANNELS)];
        let written_frames = output
            .push_f32(&silence)
            .expect("pushing aligned silence should succeed");
        assert_eq!(written_frames, half_sec_frames);
        assert!(
            output.queued_frames() > 0,
            "queued_frames should be > 0 after push"
        );

        // Start playback and wait for hardware wake-up until heard_frames advances.
        output.play();
        let play_deadline = Instant::now() + Duration::from_millis(1_500);
        let mut heard_1 = output.heard_frames();
        while heard_1 == 0 && Instant::now() < play_deadline {
            thread::sleep(Duration::from_millis(20));
            heard_1 = output.heard_frames();
        }
        assert!(
            heard_1 > 0,
            "heard_frames should advance after play()"
        );

        // Push another small chunk so playback keeps advancing cleanly.
        let _ = output.push_f32(&vec![0.0f32; 4_800 * usize::from(CHANNELS)]);
        thread::sleep(Duration::from_millis(60));
        let heard_2 = output.heard_frames();
        assert!(
            heard_2 >= heard_1,
            "heard_frames must be monotonic: {heard_2} < {heard_1}"
        );

        // Pause and verify state and that heard_frames stops advancing.
        output.pause();
        assert_eq!(output.state(), SpatialMacState::Paused);
        let heard_at_pause = output.heard_frames();
        thread::sleep(Duration::from_millis(80));
        let heard_after_pause_sleep = output.heard_frames();
        assert_eq!(output.state(), SpatialMacState::Paused);
        assert_eq!(
            heard_after_pause_sleep, heard_at_pause,
            "heard_frames should stop advancing while paused"
        );

        // Flush and verify counters reset to zero.
        output.flush();
        assert_eq!(output.queued_frames(), 0);
        assert_eq!(output.heard_frames(), 0);

        // Volume and mute controls including non-finite volume guard.
        output.set_volume(0.5);
        output.set_volume(f32::NAN);
        output.set_volume(f32::INFINITY);
        output.set_muted(true);
        output.set_muted(false);

        // Push short silent stereo buffer (80ms = 3,840 frames), play + finish, verify drain -> ended.
        let short_frames = 3_840usize;
        let short_buf = vec![0.0f32; short_frames * usize::from(CHANNELS)];
        let written_short = output
            .push_f32(&short_buf)
            .expect("pushing short buffer after flush should succeed");
        assert_eq!(written_short, short_frames);

        output.play();
        output.finish();

        // Pushing after finish() must return Draining.
        assert_eq!(
            output.push_f32(&[0.0f32, 0.0f32]),
            Err(AudioPushError::Draining)
        );

        let initial_finish_state = output.state();
        assert!(
            matches!(
                initial_finish_state,
                SpatialMacState::Draining | SpatialMacState::Ended
            ),
            "expected Draining or Ended after play() + finish(), got {initial_finish_state:?}"
        );

        let deadline = Instant::now() + Duration::from_millis(1_500);
        let mut final_state = output.state();
        while final_state != SpatialMacState::Ended && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
            final_state = output.state();
        }
        assert_eq!(
            final_state,
            SpatialMacState::Ended,
            "renderer should transition to Ended within 1.5s"
        );
    }

    #[test]
    fn spatial_macos_invalid_inputs_and_device_uid() {
        assert!(SpatialMacAudioOutput::open(0, 2, None, 1.0, false).is_err());
        assert!(SpatialMacAudioOutput::open(MAX_SAMPLE_RATE + 1, 2, None, 1.0, false).is_err());
        assert!(SpatialMacAudioOutput::open(u32::MAX, 2, None, 1.0, false).is_err());
        assert!(SpatialMacAudioOutput::open(SAMPLE_RATE, 0, None, 1.0, false).is_err());
        assert!(SpatialMacAudioOutput::open(SAMPLE_RATE, 9, None, 1.0, false).is_err());
        assert!(SpatialMacAudioOutput::open(SAMPLE_RATE, 2, Some(""), 1.0, false).is_err());
        assert!(SpatialMacAudioOutput::open(SAMPLE_RATE, 2, Some("   "), 1.0, false).is_err());
        assert!(
            SpatialMacAudioOutput::open(SAMPLE_RATE, 2, Some("bad\0uid"), 1.0, false).is_err()
        );
        assert!(
            SpatialMacAudioOutput::open(
                SAMPLE_RATE,
                2,
                Some("com.muzak.nonexistent.device.uid.12345"),
                1.0,
                false
            )
            .is_err()
        );

        let output = SpatialMacAudioOutput::open(SAMPLE_RATE, CHANNELS, None, 0.5, false)
            .expect("should open default output");
        assert_eq!(output.push_f32(&[]), Ok(0));
        assert_eq!(
            output.push_f32(&[0.0f32, 0.0f32, 0.0f32]),
            Err(AudioPushError::Unaligned)
        );
    }

    #[test]
    fn spatial_macos_rapid_create_play_drop() {
        let silence = vec![0.0f32; 2_048 * usize::from(CHANNELS)];
        for _ in 0..5 {
            let output = SpatialMacAudioOutput::open(SAMPLE_RATE, CHANNELS, None, 0.8, false)
                .expect("should open default output in rapid drop loop");
            let written = output.push_f32(&silence).expect("push should succeed");
            assert_eq!(written, 2_048);
            output.play();
            thread::sleep(Duration::from_millis(15));
            drop(output);
        }
    }
}
