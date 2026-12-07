#![allow(dead_code)]

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
#[cfg(target_os = "macos")]
use std::sync::atomic::{AtomicBool, AtomicU64};
#[cfg(target_os = "macos")]
use std::sync::{Mutex, PoisonError};

#[cfg(target_os = "macos")]
use coreaudio::{
    AudioBuffer, AudioObject, DEVICE_IS_ALIVE, DEVICE_NOMINAL_SAMPLE_RATE,
    DEVICE_OUTPUT_STREAM_CONFIGURATION, DEVICE_OUTPUT_VOLUME_SCALAR, DEVICE_UID, Device,
    DeviceAggregateDevice, ErrorKind, IOProc, MissingElement, MissingQualifier,
    SYSTEM_TRANSLATE_UID_TO_DEVICE, Scope, System,
};

use crate::models::{DEFAULT_AIRPLAY_SYNC_DELAY_MS, clamp_sync_offset_ms};

const MAX_SYNC_DELAY_MS: u32 = 4000;
const DEFAULT_OUTPUT_SAMPLE_RATE: f64 = 48_000.0;

#[cfg(target_os = "macos")]
const MIN_RING_CAPACITY_FRAMES: usize = 4096;

#[cfg(target_os = "macos")]
const AGGREGATE_DEVICE_NAME: &str = "Muzak Multi-Output";

#[cfg(target_os = "macos")]
const MAX_IO_BUFFERS: usize = 64;

#[cfg(target_os = "macos")]
fn lock_unpoison<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[inline]
fn sanitize_volume(volume: f32) -> f32 {
    if volume.is_finite() {
        volume.clamp(0.0, 1.0)
    } else {
        0.0
    }
}

#[inline]
fn sanitize_gain(gain: f32) -> f32 {
    if gain.is_finite() {
        gain.clamp(0.0, 2.0)
    } else {
        0.0
    }
}

#[inline]
fn sanitize_sample(sample: f32) -> f32 {
    if sample.is_finite() {
        sample.clamp(-1.0, 1.0)
    } else {
        0.0
    }
}

fn frames_for_delay_ms(sample_rate: u32, delay_ms: u32) -> usize {
    if sample_rate == 0 || delay_ms == 0 {
        return 0;
    }
    ((u64::from(sample_rate) * u64::from(delay_ms)) / 1000) as usize
}

/// Computes the calibrated local playback delay in milliseconds when AirPlay/HomePod
/// outputs are active alongside local CoreAudio outputs.
pub fn compute_local_sync_delay_ms(has_airplay_active: bool, sync_offset_ms: i32) -> u32 {
    if !has_airplay_active {
        return 0;
    }
    (DEFAULT_AIRPLAY_SYNC_DELAY_MS as i32 + clamp_sync_offset_ms(sync_offset_ms))
        .clamp(0, MAX_SYNC_DELAY_MS as i32) as u32
}

/// Ring-buffered PCM delay line used to keep local outputs phase-aligned with
/// AirPlay/HomePod playback latency.
#[derive(Clone, Debug)]
pub struct SyncDelayBuffer {
    sample_rate: u32,
    channels: u16,
    delay_ms: u32,
    target_delay_frames: usize,
    queue: VecDeque<f32>,
}

impl SyncDelayBuffer {
    pub fn new(sample_rate: u32, channels: u16, delay_ms: u32) -> Self {
        let channels = channels.max(1);
        let clamped_ms = delay_ms.min(MAX_SYNC_DELAY_MS);
        let target_delay_frames = frames_for_delay_ms(sample_rate, clamped_ms);
        let initial_cap = target_delay_frames.saturating_mul(usize::from(channels));
        Self {
            sample_rate,
            channels,
            delay_ms: clamped_ms,
            target_delay_frames,
            queue: VecDeque::with_capacity(initial_cap),
        }
    }

    pub fn delay_ms(&self) -> u32 {
        self.delay_ms
    }

    pub fn set_delay_ms(&mut self, delay_ms: u32) {
        let clamped_ms = delay_ms.min(MAX_SYNC_DELAY_MS);
        self.delay_ms = clamped_ms;
        self.target_delay_frames = frames_for_delay_ms(self.sample_rate, clamped_ms);

        let ch = usize::from(self.channels);
        let target_samples = self.target_delay_frames.saturating_mul(ch);
        if target_samples == 0 {
            self.queue.clear();
            return;
        }

        if self.queue.len() > target_samples {
            let excess = self.queue.len() - target_samples;
            self.queue.drain(..excess);
        } else if self.queue.capacity() < target_samples {
            self.queue
                .reserve(target_samples.saturating_sub(self.queue.len()));
        }
    }

    pub fn clear(&mut self) {
        self.queue.clear();
    }

    pub fn buffered_frames(&self) -> usize {
        self.queue.len() / usize::from(self.channels)
    }

    pub fn target_delay_frames(&self) -> usize {
        self.target_delay_frames
    }

    pub fn push_and_pop(&mut self, input: &[f32], out: &mut Vec<f32>) {
        out.clear();
        if input.is_empty() {
            return;
        }

        if self.target_delay_frames == 0 {
            out.extend_from_slice(input);
            return;
        }

        let ch = usize::from(self.channels);
        let input_frames = input.len() / ch;
        if input_frames == 0 {
            return;
        }

        let valid_samples = input_frames * ch;
        let current_frames = self.buffered_frames();
        if current_frames > self.target_delay_frames {
            let excess = (current_frames - self.target_delay_frames) * ch;
            self.queue.drain(..excess);
        }

        let current_frames = self.buffered_frames();
        let deficit_frames = self.target_delay_frames.saturating_sub(current_frames);
        let silence_frames = input_frames.min(deficit_frames);
        let pop_frames = input_frames - silence_frames;

        self.queue.extend(&input[..valid_samples]);

        out.reserve(valid_samples);
        if silence_frames > 0 {
            out.resize(silence_frames * ch, 0.0);
        }
        if pop_frames > 0 {
            out.extend(self.queue.drain(..pop_frames * ch));
        }
    }
}

/// Pre-allocated stereo frame ring buffer with zero allocations after construction.
#[derive(Clone, Debug)]
pub struct StereoFifo {
    buf: Vec<[f32; 2]>,
    read_idx: usize,
    write_idx: usize,
    len: usize,
}

impl StereoFifo {
    pub fn with_capacity_frames(capacity_frames: usize) -> Self {
        let cap = capacity_frames.max(1);
        Self {
            buf: vec![[0.0, 0.0]; cap],
            read_idx: 0,
            write_idx: 0,
            len: 0,
        }
    }

    pub fn capacity_frames(&self) -> usize {
        self.buf.len()
    }

    pub fn len_frames(&self) -> usize {
        self.len
    }

    pub fn available_frames(&self) -> usize {
        self.buf.len() - self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn clear(&mut self) {
        self.read_idx = 0;
        self.write_idx = 0;
        self.len = 0;
    }

    pub fn push_frame(&mut self, frame: [f32; 2]) -> bool {
        if self.len >= self.buf.len() {
            return false;
        }
        self.buf[self.write_idx] = frame;
        self.write_idx += 1;
        if self.write_idx == self.buf.len() {
            self.write_idx = 0;
        }
        self.len += 1;
        true
    }

    pub fn push_interleaved(&mut self, pcm: &[f32], input_channels: u16) -> usize {
        let ch = usize::from(input_channels);
        if ch == 0 || pcm.len() < ch {
            return 0;
        }
        let max_frames = (pcm.len() / ch).min(self.available_frames());
        for frame_idx in 0..max_frames {
            let base = frame_idx * ch;
            let frame = if ch == 1 {
                let s = pcm[base];
                [s, s]
            } else {
                [pcm[base], pcm[base + 1]]
            };
            self.push_frame(frame);
        }
        max_frames
    }

    pub fn pop_frame(&mut self) -> Option<[f32; 2]> {
        if self.len == 0 {
            return None;
        }
        let frame = self.buf[self.read_idx];
        self.read_idx += 1;
        if self.read_idx == self.buf.len() {
            self.read_idx = 0;
        }
        self.len -= 1;
        Some(frame)
    }
}

/// Zero-allocation linear stereo resampler with an exact 1:1 passthrough fast path.
#[derive(Clone, Debug)]
pub struct LinearResampler {
    input_rate: f64,
    output_rate: f64,
    step: f64,
    frac: f64,
    curr: Option<[f32; 2]>,
    next: Option<[f32; 2]>,
}

impl LinearResampler {
    pub fn new(input_rate: f64, output_rate: f64) -> Self {
        let in_rate = if input_rate.is_finite() && input_rate > 0.0 {
            input_rate
        } else {
            DEFAULT_OUTPUT_SAMPLE_RATE
        };
        let out_rate = if output_rate.is_finite() && output_rate > 0.0 {
            output_rate
        } else {
            DEFAULT_OUTPUT_SAMPLE_RATE
        };
        Self {
            input_rate: in_rate,
            output_rate: out_rate,
            step: in_rate / out_rate,
            frac: 0.0,
            curr: None,
            next: None,
        }
    }

    pub fn reset(&mut self) {
        self.frac = 0.0;
        self.curr = None;
        self.next = None;
    }

    pub fn input_rate(&self) -> f64 {
        self.input_rate
    }

    pub fn output_rate(&self) -> f64 {
        self.output_rate
    }

    #[inline]
    pub fn is_passthrough(&self) -> bool {
        (self.input_rate - self.output_rate).abs() < 1e-6
    }

    #[inline]
    fn next_frame(&mut self, ring: &mut StereoFifo, consumed_input_frames: &mut u64) -> Option<[f32; 2]> {
        if self.is_passthrough() {
            let frame = ring.pop_frame()?;
            *consumed_input_frames += 1;
            return Some(frame);
        }

        if self.curr.is_none() {
            let frame = ring.pop_frame()?;
            *consumed_input_frames += 1;
            self.curr = Some(frame);
        }

        while self.frac >= 1.0 {
            if let Some(next_frame) = self.next.take() {
                self.curr = Some(next_frame);
                self.frac -= 1.0;
            } else {
                let frame = ring.pop_frame()?;
                *consumed_input_frames += 1;
                self.curr = Some(frame);
                self.frac -= 1.0;
            }
        }

        if self.next.is_none() {
            if let Some(frame) = ring.pop_frame() {
                *consumed_input_frames += 1;
                self.next = Some(frame);
            } else if self.frac == 0.0 {
                let c = self.curr?;
                self.frac += self.step;
                return Some(c);
            } else {
                return None;
            }
        }

        let c = self.curr?;
        let n = self.next?;
        let t = self.frac as f32;
        let out = [c[0] + (n[0] - c[0]) * t, c[1] + (n[1] - c[1]) * t];
        self.frac += self.step;
        Some(out)
    }
}

/// Channel range and atomic software gain for a single output sub-device.
#[derive(Clone, Debug)]
pub struct SubDeviceGain {
    pub device_uid: String,
    pub start_channel: usize,
    pub channel_count: usize,
    pub gain_bits: Arc<AtomicU32>,
}

/// Mutable view into a single CoreAudio output buffer (interleaved or planar).
pub struct RenderBufferRef<'a> {
    pub data: &'a mut [f32],
    pub channels: usize,
    pub frame_count: usize,
}

#[inline]
fn sample_for_global_channel(
    global_ch: usize,
    total_channels: usize,
    l: f32,
    r: f32,
    master_gain: f32,
    device_maps: &[SubDeviceGain],
) -> f32 {
    if master_gain == 0.0 {
        return 0.0;
    }

    if device_maps.is_empty() {
        let raw = if total_channels == 1 {
            0.5 * (l + r)
        } else {
            match global_ch {
                0 => l,
                1 => r,
                _ => 0.0,
            }
        };
        return sanitize_sample(raw * master_gain);
    }

    for dev in device_maps {
        if dev.channel_count == 0 {
            continue;
        }
        let end = dev.start_channel.saturating_add(dev.channel_count);
        if global_ch >= dev.start_channel && global_ch < end {
            let dev_gain = sanitize_gain(f32::from_bits(dev.gain_bits.load(Ordering::Relaxed)));
            let total_gain = master_gain * dev_gain;
            if total_gain == 0.0 {
                return 0.0;
            }
            let rel_ch = global_ch - dev.start_channel;
            let raw = if dev.channel_count == 1 {
                0.5 * (l + r)
            } else {
                match rel_ch {
                    0 => l,
                    1 => r,
                    _ => 0.0,
                }
            };
            return sanitize_sample(raw * total_gain);
        }
    }

    0.0
}

/// Renders resampled stereo frames from `ring` into interleaved or non-interleaved
/// CoreAudio output buffers with per-sub-device gain fan-out.
///
/// Performs zero heap allocations and returns the number of input frames consumed.
pub fn render_into_buffers(
    ring: &mut StereoFifo,
    resampler: &mut LinearResampler,
    master_gain: f32,
    device_maps: &[SubDeviceGain],
    buffers: &mut [RenderBufferRef<'_>],
) -> u64 {
    if buffers.is_empty() {
        return 0;
    }

    let max_frames = buffers.iter().map(|b| b.frame_count).max().unwrap_or(0);
    if max_frames == 0 {
        return 0;
    }

    let total_channels: usize = buffers.iter().map(|b| b.channels).sum();
    if total_channels == 0 {
        return 0;
    }

    let safe_master_gain = sanitize_gain(master_gain);
    let mut consumed_input_frames = 0u64;

    for frame_idx in 0..max_frames {
        let stereo = resampler.next_frame(ring, &mut consumed_input_frames);
        let (l, r, has_audio) = match stereo {
            Some([left, right]) => (sanitize_sample(left), sanitize_sample(right), true),
            None => (0.0, 0.0, false),
        };

        let mut buf_start_ch = 0usize;
        for buf in buffers.iter_mut() {
            let ch_count = buf.channels;
            if ch_count == 0 {
                continue;
            }
            if frame_idx < buf.frame_count {
                let frame_offset = frame_idx.saturating_mul(ch_count);
                for local_ch in 0..ch_count {
                    let idx = frame_offset + local_ch;
                    if idx >= buf.data.len() {
                        break;
                    }
                    buf.data[idx] = if has_audio {
                        sample_for_global_channel(
                            buf_start_ch + local_ch,
                            total_channels,
                            l,
                            r,
                            safe_master_gain,
                            device_maps,
                        )
                    } else {
                        0.0
                    };
                }
            }
            buf_start_ch += ch_count;
        }
    }

    consumed_input_frames
}

#[derive(Clone, Debug, PartialEq)]
pub struct LocalOutputTarget {
    pub device_uid: String,
    pub volume: f32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MultiPushError {
    Full,
    DeviceLost,
    InvalidInput,
}

#[cfg(target_os = "macos")]
struct RenderEngine {
    ring: StereoFifo,
    resampler: LinearResampler,
}

#[cfg(target_os = "macos")]
struct RenderShared {
    engine: Mutex<RenderEngine>,
    master_volume_bits: AtomicU32,
    is_muted: AtomicBool,
    is_playing: AtomicBool,
    heard_frames: AtomicU64,
    callback_count: AtomicU64,
    device_maps: Vec<SubDeviceGain>,
}

#[cfg(target_os = "macos")]
fn zero_audio_buffers(audio_buffers: &mut [AudioBuffer<'_>]) {
    for buf in audio_buffers.iter_mut() {
        buf.data.fill(0.0);
    }
}

#[cfg(target_os = "macos")]
fn render_into_audio_buffers(
    ring: &mut StereoFifo,
    resampler: &mut LinearResampler,
    master_gain: f32,
    device_maps: &[SubDeviceGain],
    audio_buffers: &mut [AudioBuffer<'_>],
) -> u64 {
    let mut refs: [RenderBufferRef<'_>; MAX_IO_BUFFERS] = std::array::from_fn(|_| RenderBufferRef {
        data: &mut [],
        channels: 0,
        frame_count: 0,
    });

    let count = audio_buffers.len().min(MAX_IO_BUFFERS);
    let (head, tail) = audio_buffers.split_at_mut(count);
    for extra in tail.iter_mut() {
        extra.data.fill(0.0);
    }
    for (slot, buf) in refs.iter_mut().zip(head.iter_mut()) {
        slot.channels = buf.get_channels() as usize;
        slot.frame_count = buf.get_frame_count() as usize;
        slot.data = buf.data;
    }

    render_into_buffers(ring, resampler, master_gain, device_maps, &mut refs[..count])
}

#[cfg(target_os = "macos")]
fn find_output_device_by_uid(
    system: &AudioObject<System>,
    output_devices: &[AudioObject<Device>],
    uid: &str,
) -> Option<AudioObject<Device>> {
    for &device in output_devices {
        if device.get_property(DEVICE_UID).ok().as_deref() == Some(uid) {
            return Some(device);
        }
    }

    let translated_id = system
        .get_property(SYSTEM_TRANSLATE_UID_TO_DEVICE.with_qualifier(uid.to_string()))
        .ok()?;
    if translated_id == 0 {
        return None;
    }
    let device = AudioObject::<Device>::from(translated_id);
    if device
        .streams_with_scope(Scope::Output)
        .is_ok_and(|streams| !streams.is_empty())
    {
        Some(device)
    } else {
        None
    }
}

#[cfg(target_os = "macos")]
fn query_output_channel_count(device: &AudioObject<Device>) -> usize {
    let total: usize = device
        .get_property(DEVICE_OUTPUT_STREAM_CONFIGURATION)
        .ok()
        .map(|buf_channels| buf_channels.into_iter().map(|c| c as usize).sum())
        .unwrap_or(0);
    if total == 0 { 2 } else { total }
}

/// Best-effort hardware scalar volume update on a CoreAudio output device.
/// Returns `true` if the device accepted the property write on element 0 or channels 1/2.
#[allow(dead_code)]
#[cfg(target_os = "macos")]
pub fn try_set_hardware_volume(device_uid: &str, volume: f32) -> bool {
    if device_uid.trim().is_empty() {
        return false;
    }
    let clamped = sanitize_volume(volume);
    let system = AudioObject::<System>::default();
    let output_devices = system.devices_with_scope(Scope::Output).unwrap_or_default();
    let Some(device) = find_output_device_by_uid(&system, &output_devices, device_uid) else {
        return false;
    };

    if device
        .set_property(DEVICE_OUTPUT_VOLUME_SCALAR.for_element(0), clamped)
        .is_ok()
    {
        return true;
    }

    let ch1 = device
        .set_property(DEVICE_OUTPUT_VOLUME_SCALAR.for_element(1), clamped)
        .is_ok();
    let ch2 = device
        .set_property(DEVICE_OUTPUT_VOLUME_SCALAR.for_element(2), clamped)
        .is_ok();
    ch1 || ch2
}

#[allow(dead_code)]
#[cfg(not(target_os = "macos"))]
pub fn try_set_hardware_volume(_device_uid: &str, _volume: f32) -> bool {
    false
}

/// Direct single-device or private-aggregate multi-device CoreAudio output.
#[cfg(target_os = "macos")]
pub struct MultiCoreAudioOutput {
    // Declared before `_aggregate` so the IOProc is always stopped and unregistered
    // before CoreAudio destroys the private aggregate device.
    io_proc: Mutex<Option<IOProc>>,
    _aggregate: Option<DeviceAggregateDevice>,
    target_device: AudioObject<Device>,
    sub_devices: Vec<AudioObject<Device>>,
    target_uids: Vec<String>,
    is_aggregate: bool,
    input_channels: u16,
    is_failed: AtomicBool,
    shared: Arc<RenderShared>,
}

#[cfg(target_os = "macos")]
impl MultiCoreAudioOutput {
    pub fn open(
        targets: &[LocalOutputTarget],
        input_sample_rate: u32,
        input_channels: u16,
        master_volume: f32,
        is_muted: bool,
    ) -> Result<Self, String> {
        if targets.is_empty() {
            return Err("At least one CoreAudio output target is required".to_string());
        }
        if input_sample_rate == 0 {
            return Err("Input sample rate must be greater than zero".to_string());
        }
        if input_channels == 0 {
            return Err("Input channel count must be greater than zero".to_string());
        }

        // Deduplicate targets by device_uid while preserving order.
        let mut unique_targets: Vec<LocalOutputTarget> = Vec::with_capacity(targets.len());
        for target in targets {
            let uid = target.device_uid.trim();
            if uid.is_empty() {
                return Err("CoreAudio output target device_uid cannot be empty".to_string());
            }
            if let Some(existing) = unique_targets.iter_mut().find(|t| t.device_uid == uid) {
                existing.volume = target.volume;
            } else {
                unique_targets.push(LocalOutputTarget {
                    device_uid: uid.to_string(),
                    volume: target.volume,
                });
            }
        }

        let system = AudioObject::<System>::default();
        let output_devices = system
            .devices_with_scope(Scope::Output)
            .map_err(|e| format!("Failed to enumerate CoreAudio output devices: {e}"))?;

        let mut resolved: Vec<(LocalOutputTarget, AudioObject<Device>)> =
            Vec::with_capacity(unique_targets.len());
        for target in unique_targets {
            let device = find_output_device_by_uid(&system, &output_devices, &target.device_uid)
                .ok_or_else(|| {
                    format!(
                        "CoreAudio output device not found for UID '{}'",
                        target.device_uid
                    )
                })?;
            resolved.push((target, device));
        }

        let mut next_channel = 0usize;
        let mut device_maps = Vec::with_capacity(resolved.len());
        let mut target_uids = Vec::with_capacity(resolved.len());
        let mut sub_devices = Vec::with_capacity(resolved.len());
        for (target, device) in &resolved {
            let ch_count = query_output_channel_count(device);
            device_maps.push(SubDeviceGain {
                device_uid: target.device_uid.clone(),
                start_channel: next_channel,
                channel_count: ch_count,
                gain_bits: Arc::new(AtomicU32::new(sanitize_volume(target.volume).to_bits())),
            });
            target_uids.push(target.device_uid.clone());
            sub_devices.push(*device);
            next_channel += ch_count;
        }

        let (target_device, aggregate, is_aggregate) = if sub_devices.len() == 1 {
            (sub_devices[0], None, false)
        } else {
            let agg =
                DeviceAggregateDevice::new(AGGREGATE_DEVICE_NAME, sub_devices.clone(), true)
                    .map_err(|e| format!("Failed to create CoreAudio aggregate device: {e}"))?;
            let dev = agg.device();
            (dev, Some(agg), true)
        };

        let output_sample_rate = target_device
            .get_property(DEVICE_NOMINAL_SAMPLE_RATE)
            .ok()
            .filter(|sr| sr.is_finite() && *sr > 0.0)
            .or_else(|| {
                sub_devices
                    .first()
                    .and_then(|d| d.get_property(DEVICE_NOMINAL_SAMPLE_RATE).ok())
                    .filter(|sr| sr.is_finite() && *sr > 0.0)
            })
            .unwrap_or(DEFAULT_OUTPUT_SAMPLE_RATE);

        let ring_capacity_frames =
            ((input_sample_rate as usize) / 4).max(MIN_RING_CAPACITY_FRAMES);
        let shared = Arc::new(RenderShared {
            engine: Mutex::new(RenderEngine {
                ring: StereoFifo::with_capacity_frames(ring_capacity_frames),
                resampler: LinearResampler::new(f64::from(input_sample_rate), output_sample_rate),
            }),
            master_volume_bits: AtomicU32::new(sanitize_volume(master_volume).to_bits()),
            is_muted: AtomicBool::new(is_muted),
            is_playing: AtomicBool::new(false),
            heard_frames: AtomicU64::new(0),
            callback_count: AtomicU64::new(0),
            device_maps,
        });

        let cb_shared = Arc::clone(&shared);
        let io_proc = target_device
            .add_io_proc(Scope::Output, move |audio_buffers| {
                cb_shared.callback_count.fetch_add(1, Ordering::Relaxed);
                if !cb_shared.is_playing.load(Ordering::Acquire) {
                    zero_audio_buffers(audio_buffers);
                    return;
                }

                let Ok(mut guard) = cb_shared.engine.try_lock() else {
                    zero_audio_buffers(audio_buffers);
                    return;
                };

                let master_gain = if cb_shared.is_muted.load(Ordering::Relaxed) {
                    0.0
                } else {
                    f32::from_bits(cb_shared.master_volume_bits.load(Ordering::Relaxed))
                };

                let engine = &mut *guard;
                let consumed = render_into_audio_buffers(
                    &mut engine.ring,
                    &mut engine.resampler,
                    master_gain,
                    &cb_shared.device_maps,
                    audio_buffers,
                );
                if consumed > 0 {
                    cb_shared
                        .heard_frames
                        .fetch_add(consumed, Ordering::Relaxed);
                }
            })
            .map_err(|e| format!("Failed to register CoreAudio IOProc: {e}"))?;

        Ok(Self {
            io_proc: Mutex::new(Some(io_proc)),
            _aggregate: aggregate,
            target_device,
            sub_devices,
            target_uids,
            is_aggregate,
            input_channels,
            is_failed: AtomicBool::new(false),
            shared,
        })
    }

    pub fn play(&self) -> Result<(), String> {
        self.shared.is_playing.store(true, Ordering::Release);
        let mut guard = lock_unpoison(&self.io_proc);
        let Some(proc) = guard.as_mut() else {
            self.shared.is_playing.store(false, Ordering::Release);
            self.is_failed.store(true, Ordering::Release);
            return Err("CoreAudio IOProc is closed".to_string());
        };
        match proc.play() {
            Ok(()) => {
                self.is_failed.store(false, Ordering::Release);
                Ok(())
            }
            Err(err) if matches!(err.kind(), ErrorKind::AlreadyRunning) => Ok(()),
            Err(err) => {
                self.shared.is_playing.store(false, Ordering::Release);
                self.is_failed.store(true, Ordering::Release);
                Err(format!("Failed to start CoreAudio IOProc: {err}"))
            }
        }
    }

    pub fn pause(&self) {
        self.shared.is_playing.store(false, Ordering::Release);
        let mut guard = lock_unpoison(&self.io_proc);
        if let Some(proc) = guard.as_mut() {
            let _ = proc.pause();
        }
    }

    pub fn flush(&self) {
        let mut guard = lock_unpoison(&self.shared.engine);
        guard.ring.clear();
        guard.resampler.reset();
    }

    pub fn push_f32(&self, pcm: &[f32]) -> Result<usize, MultiPushError> {
        if pcm.is_empty() {
            return Ok(0);
        }
        let ch = usize::from(self.input_channels);
        if ch == 0 || !pcm.len().is_multiple_of(ch) {
            return Err(MultiPushError::InvalidInput);
        }
        if !self.is_alive() {
            return Err(MultiPushError::DeviceLost);
        }

        let mut guard = lock_unpoison(&self.shared.engine);
        if guard.ring.available_frames() == 0 {
            return Err(MultiPushError::Full);
        }
        let pushed = guard.ring.push_interleaved(pcm, self.input_channels);
        Ok(pushed)
    }

    pub fn set_master_volume(&self, volume: f32) {
        self.shared
            .master_volume_bits
            .store(sanitize_volume(volume).to_bits(), Ordering::Relaxed);
    }

    pub fn set_muted(&self, muted: bool) {
        self.shared.is_muted.store(muted, Ordering::Relaxed);
    }

    pub fn set_device_volume(&self, device_uid: &str, volume: f32) {
        let clamped = sanitize_volume(volume);
        for map in &self.shared.device_maps {
            if map.device_uid == device_uid {
                map.gain_bits.store(clamped.to_bits(), Ordering::Relaxed);
            }
        }
    }

    pub fn heard_frames(&self) -> u64 {
        self.shared.heard_frames.load(Ordering::Relaxed)
    }

    pub fn buffered_frames(&self) -> usize {
        lock_unpoison(&self.shared.engine).ring.len_frames()
    }

    pub fn is_alive(&self) -> bool {
        if self.is_failed.load(Ordering::Acquire) {
            return false;
        }
        if !self
            .target_device
            .get_property(DEVICE_IS_ALIVE)
            .unwrap_or(false)
        {
            return false;
        }
        self.sub_devices
            .iter()
            .all(|dev| dev.get_property(DEVICE_IS_ALIVE).unwrap_or(false))
    }

    pub fn target_uids(&self) -> &[String] {
        &self.target_uids
    }

    pub fn is_aggregate(&self) -> bool {
        self.is_aggregate
    }
}

#[cfg(target_os = "macos")]
impl Drop for MultiCoreAudioOutput {
    fn drop(&mut self) {
        self.shared.is_playing.store(false, Ordering::Release);
        // Stop and unregister the IOProc explicitly before destroying any private aggregate.
        let io_proc = lock_unpoison(&self.io_proc).take();
        drop(io_proc);
        drop(self._aggregate.take());
    }
}

#[cfg(not(target_os = "macos"))]
pub struct MultiCoreAudioOutput {
    target_uids: Vec<String>,
}

#[cfg(not(target_os = "macos"))]
impl MultiCoreAudioOutput {
    pub fn open(
        _targets: &[LocalOutputTarget],
        _input_sample_rate: u32,
        _input_channels: u16,
        _master_volume: f32,
        _is_muted: bool,
    ) -> Result<Self, String> {
        Err("Multi-output CoreAudio is only supported on macOS".to_string())
    }

    pub fn play(&self) -> Result<(), String> {
        Err("Multi-output CoreAudio is only supported on macOS".to_string())
    }

    pub fn pause(&self) {}

    pub fn flush(&self) {}

    pub fn push_f32(&self, _pcm: &[f32]) -> Result<usize, MultiPushError> {
        Err(MultiPushError::DeviceLost)
    }

    pub fn set_master_volume(&self, _volume: f32) {}

    pub fn set_muted(&self, _muted: bool) {}

    pub fn set_device_volume(&self, _device_uid: &str, _volume: f32) {}

    pub fn heard_frames(&self) -> u64 {
        0
    }

    pub fn buffered_frames(&self) -> usize {
        0
    }

    pub fn is_alive(&self) -> bool {
        false
    }

    pub fn target_uids(&self) -> &[String] {
        &self.target_uids
    }

    pub fn is_aggregate(&self) -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sub_device(uid: &str, start_channel: usize, channel_count: usize, gain: f32) -> SubDeviceGain {
        SubDeviceGain {
            device_uid: uid.to_string(),
            start_channel,
            channel_count,
            gain_bits: Arc::new(AtomicU32::new(gain.to_bits())),
        }
    }

    #[test]
    fn compute_local_sync_delay_ms_respects_airplay_state_and_clamping() {
        assert_eq!(compute_local_sync_delay_ms(false, 0), 0);
        assert_eq!(compute_local_sync_delay_ms(false, 500), 0);
        assert_eq!(compute_local_sync_delay_ms(false, -500), 0);

        assert_eq!(compute_local_sync_delay_ms(true, 0), 1900);
        assert_eq!(compute_local_sync_delay_ms(true, -500), 1400);
        assert_eq!(compute_local_sync_delay_ms(true, 500), 2400);

        // Offsets outside [-500, 500] clamp to the allowed range.
        assert_eq!(compute_local_sync_delay_ms(true, -5000), 1400);
        assert_eq!(compute_local_sync_delay_ms(true, 5000), 2400);
    }

    #[test]
    fn sync_delay_buffer_zero_ms_passthrough_preserves_exact_samples() {
        let mut delay = SyncDelayBuffer::new(48_000, 2, 0);
        assert_eq!(delay.delay_ms(), 0);
        assert_eq!(delay.buffered_frames(), 0);

        let input = vec![0.1, -0.2, 0.3, -0.4, 0.5, -0.6];
        let mut out = vec![99.0, 99.0];
        delay.push_and_pop(&input, &mut out);

        assert_eq!(out, input);
        assert_eq!(delay.buffered_frames(), 0);
    }

    #[test]
    fn sync_delay_buffer_emits_exact_silence_then_delayed_samples_across_chunks() {
        // 1000 Hz, stereo, 10 ms => exactly 10 frames (20 samples) delay.
        let mut delay = SyncDelayBuffer::new(1000, 2, 10);
        assert_eq!(delay.delay_ms(), 10);

        let mut all_in = Vec::new();
        for f in 1..=25 {
            all_in.push(f as f32);
            all_in.push(-(f as f32));
        }

        let mut all_out = Vec::new();
        let mut chunk_out = Vec::new();
        // Push in uneven chunks: 4 frames, 4 frames, 5 frames, 12 frames.
        for frames_slice in [&all_in[0..8], &all_in[8..16], &all_in[16..26], &all_in[26..50]] {
            delay.push_and_pop(frames_slice, &mut chunk_out);
            assert_eq!(chunk_out.len(), frames_slice.len());
            all_out.extend_from_slice(&chunk_out);
        }

        assert_eq!(delay.buffered_frames(), 10);
        assert_eq!(all_out.len(), all_in.len());

        // First 10 frames (20 samples) must be exact silence.
        assert!(all_out[..20].iter().all(|&s| s == 0.0));
        // Remaining 15 frames (30 samples) must match the first 15 input frames identically.
        assert_eq!(&all_out[20..50], &all_in[0..30]);
    }

    #[test]
    fn sync_delay_buffer_shrink_grow_and_clear_mid_stream() {
        // 1000 Hz, mono, 8 ms => 8 frames.
        let mut delay = SyncDelayBuffer::new(1000, 1, 8);
        let mut out = Vec::new();

        // Fill with frames 1..=10.
        let initial: Vec<f32> = (1..=10).map(|v| v as f32).collect();
        delay.push_and_pop(&initial, &mut out);
        assert_eq!(out, vec![0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 1.0, 2.0]);
        // Queue holds [3, 4, 5, 6, 7, 8, 9, 10].
        assert_eq!(delay.buffered_frames(), 8);

        // Shrink to 4 ms (4 frames): drops oldest 4 frames [3, 4, 5, 6], keeping [7, 8, 9, 10].
        delay.set_delay_ms(4);
        assert_eq!(delay.delay_ms(), 4);
        assert_eq!(delay.buffered_frames(), 4);

        delay.push_and_pop(&[11.0, 12.0], &mut out);
        assert_eq!(out, vec![7.0, 8.0]);
        // Queue now holds [9, 10, 11, 12].
        assert_eq!(delay.buffered_frames(), 4);

        // Grow to 7 ms (7 frames): needs 3 silence frames before popping [9].
        delay.set_delay_ms(7);
        assert_eq!(delay.delay_ms(), 7);
        delay.push_and_pop(&[13.0, 14.0, 15.0, 16.0], &mut out);
        assert_eq!(out, vec![0.0, 0.0, 0.0, 9.0]);
        assert_eq!(delay.buffered_frames(), 7);

        // Clear flushes all buffered frames and re-primes silence on next push.
        delay.clear();
        assert_eq!(delay.buffered_frames(), 0);
        delay.push_and_pop(&[100.0, 101.0], &mut out);
        assert_eq!(out, vec![0.0, 0.0]);
        assert_eq!(delay.buffered_frames(), 2);
    }

    #[test]
    fn linear_resampler_44100_to_48000_and_48000_to_44100_continuity() {
        // 44.1 kHz -> 48 kHz: linear ramp stays monotonic and continuous across multiple callbacks.
        let mut ring = StereoFifo::with_capacity_frames(8192);
        let in_frames = 4420usize;
        for i in 0..in_frames {
            let v = (i as f32) / (in_frames as f32);
            assert!(ring.push_frame([v, -v]));
        }

        let mut resampler = LinearResampler::new(44_100.0, 48_000.0);
        let maps = [sub_device("dev-a", 0, 2, 1.0)];
        let mut rendered_l = Vec::with_capacity(4800);
        let mut total_consumed = 0u64;

        // Render 4800 output frames across ten 480-frame callbacks.
        for _ in 0..10 {
            let mut data = vec![0.0f32; 480 * 2];
            let mut bufs = [RenderBufferRef {
                data: &mut data,
                channels: 2,
                frame_count: 480,
            }];
            total_consumed += render_into_buffers(&mut ring, &mut resampler, 1.0, &maps, &mut bufs);
            for frame in data.as_chunks::<2>().0 {
                assert!((frame[0] + frame[1]).abs() < 1e-5);
                rendered_l.push(frame[0]);
            }
        }

        // 4800 frames at 48kHz consumes ~4410 input frames (+1 lookahead frame).
        assert!((4409..=4412).contains(&total_consumed), "consumed={total_consumed}");
        for pair in rendered_l.windows(2) {
            assert!(
                pair[1] >= pair[0] - 1e-6,
                "discontinuity detected: {} -> {}",
                pair[0],
                pair[1]
            );
        }
        let expected_end = (4799.0 * (44_100.0 / 48_000.0)) / (in_frames as f64);
        assert!((*rendered_l.last().unwrap() as f64 - expected_end).abs() < 1e-3);

        // 48 kHz -> 44.1 kHz downsampling:
        let mut down_ring = StereoFifo::with_capacity_frames(8192);
        let down_in_frames = 4810usize;
        for i in 0..down_in_frames {
            let v = (i as f32) / (down_in_frames as f32);
            assert!(down_ring.push_frame([v, v * 0.5]));
        }
        let mut down_resampler = LinearResampler::new(48_000.0, 44_100.0);
        let mut down_l = Vec::with_capacity(4410);
        let mut down_consumed = 0u64;
        for _ in 0..10 {
            let mut data = vec![0.0f32; 441 * 2];
            let mut bufs = [RenderBufferRef {
                data: &mut data,
                channels: 2,
                frame_count: 441,
            }];
            down_consumed +=
                render_into_buffers(&mut down_ring, &mut down_resampler, 1.0, &maps, &mut bufs);
            for frame in data.as_chunks::<2>().0 {
                down_l.push(frame[0]);
            }
        }

        assert!((4798..=4802).contains(&down_consumed), "down_consumed={down_consumed}");
        for pair in down_l.windows(2) {
            assert!(pair[1] >= pair[0] - 1e-6);
        }
        let expected_down_end = (4409.0 * (48_000.0 / 44_100.0)) / (down_in_frames as f64);
        assert!((*down_l.last().unwrap() as f64 - expected_down_end).abs() < 1e-3);
    }

    #[test]
    fn render_two_device_interleaved_4ch_fanout_with_independent_volumes() {
        let mut ring = StereoFifo::with_capacity_frames(64);
        ring.push_frame([0.5, -0.25]);
        ring.push_frame([1.0, 0.5]);

        let mut resampler = LinearResampler::new(48_000.0, 48_000.0);
        let maps = [
            sub_device("dev-a", 0, 2, 0.5),
            sub_device("dev-b", 2, 2, 1.0),
        ];

        let mut data = vec![-9.0f32; 2 * 4];
        let mut bufs = [RenderBufferRef {
            data: &mut data,
            channels: 4,
            frame_count: 2,
        }];

        let consumed = render_into_buffers(&mut ring, &mut resampler, 0.8, &maps, &mut bufs);
        assert_eq!(consumed, 2);

        // Dev A gain = 0.8 * 0.5 = 0.4; Dev B gain = 0.8 * 1.0 = 0.8.
        let expected = [
            0.5 * 0.4,
            -0.25 * 0.4,
            0.5 * 0.8,
            -0.25 * 0.8,
            1.0 * 0.4,
            0.5 * 0.4,
            1.0 * 0.8,
            0.5 * 0.8,
        ];
        for (actual, exp) in data.iter().zip(expected.iter()) {
            assert!((actual - exp).abs() < 1e-6, "actual={actual}, exp={exp}");
        }
    }

    #[test]
    fn render_two_device_separate_stereo_buffers_fanout() {
        let mut ring = StereoFifo::with_capacity_frames(64);
        ring.push_frame([0.5, -0.5]);
        ring.push_frame([-0.25, 0.75]);

        let mut resampler = LinearResampler::new(48_000.0, 48_000.0);
        let maps = [
            sub_device("dev-a", 0, 2, 0.25),
            sub_device("dev-b", 2, 2, 0.75),
        ];

        let mut buf_a = vec![0.0f32; 4];
        let mut buf_b = vec![0.0f32; 4];
        let mut bufs = [
            RenderBufferRef {
                data: &mut buf_a,
                channels: 2,
                frame_count: 2,
            },
            RenderBufferRef {
                data: &mut buf_b,
                channels: 2,
                frame_count: 2,
            },
        ];

        let consumed = render_into_buffers(&mut ring, &mut resampler, 1.0, &maps, &mut bufs);
        assert_eq!(consumed, 2);

        let exp_a = [0.125, -0.125, -0.0625, 0.1875];
        let exp_b = [0.375, -0.375, -0.1875, 0.5625];
        for (a, e) in buf_a.iter().zip(exp_a.iter()) {
            assert!((a - e).abs() < 1e-6);
        }
        for (b, e) in buf_b.iter().zip(exp_b.iter()) {
            assert!((b - e).abs() < 1e-6);
        }
    }

    #[test]
    fn render_non_interleaved_planar_four_buffer_fanout() {
        let mut ring = StereoFifo::with_capacity_frames(64);
        ring.push_frame([0.4, -0.8]);
        ring.push_frame([0.2, 0.6]);

        let mut resampler = LinearResampler::new(48_000.0, 48_000.0);
        let maps = [
            sub_device("dev-a", 0, 2, 0.5),
            sub_device("dev-b", 2, 2, 1.0),
        ];

        let mut ch0 = vec![0.0f32; 2];
        let mut ch1 = vec![0.0f32; 2];
        let mut ch2 = vec![0.0f32; 2];
        let mut ch3 = vec![0.0f32; 2];
        let mut bufs = [
            RenderBufferRef { data: &mut ch0, channels: 1, frame_count: 2 },
            RenderBufferRef { data: &mut ch1, channels: 1, frame_count: 2 },
            RenderBufferRef { data: &mut ch2, channels: 1, frame_count: 2 },
            RenderBufferRef { data: &mut ch3, channels: 1, frame_count: 2 },
        ];

        let consumed = render_into_buffers(&mut ring, &mut resampler, 1.0, &maps, &mut bufs);
        assert_eq!(consumed, 2);

        assert!((ch0[0] - 0.2).abs() < 1e-6);
        assert!((ch0[1] - 0.1).abs() < 1e-6);
        assert!((ch1[0] - (-0.4)).abs() < 1e-6);
        assert!((ch1[1] - 0.3).abs() < 1e-6);
        assert!((ch2[0] - 0.4).abs() < 1e-6);
        assert!((ch2[1] - 0.2).abs() < 1e-6);
        assert!((ch3[0] - (-0.8)).abs() < 1e-6);
        assert!((ch3[1] - 0.6).abs() < 1e-6);
    }

    #[test]
    fn render_mute_produces_exact_zeros_and_advances_frames() {
        let mut ring = StereoFifo::with_capacity_frames(64);
        ring.push_frame([0.8, -0.8]);
        ring.push_frame([-0.5, 0.5]);

        let mut resampler = LinearResampler::new(48_000.0, 48_000.0);
        let maps = [sub_device("dev-a", 0, 2, 1.0)];
        let mut data = vec![1.0f32; 4];
        let mut bufs = [RenderBufferRef {
            data: &mut data,
            channels: 2,
            frame_count: 2,
        }];

        let consumed = render_into_buffers(&mut ring, &mut resampler, 0.0, &maps, &mut bufs);
        assert_eq!(consumed, 2);
        assert_eq!(data, vec![0.0, 0.0, 0.0, 0.0]);
        assert!(data.iter().all(|s| s.to_bits() == 0.0f32.to_bits()));
    }

    #[test]
    fn render_underrun_fills_tail_with_silence_and_sanitizes_non_finite() {
        let mut ring = StereoFifo::with_capacity_frames(64);
        ring.push_frame([0.6, -0.4]);
        ring.push_frame([f32::NAN, f32::INFINITY]);

        let mut resampler = LinearResampler::new(48_000.0, 48_000.0);
        // Mono device (ch 0) + 4-ch device (ch 1..5).
        let maps = [
            sub_device("mono-dev", 0, 1, 1.0),
            sub_device("quad-dev", 1, 4, 1.0),
        ];

        // Request 4 frames when only 2 frames exist in the ring; pre-fill garbage.
        let mut data = vec![0.99f32; 4 * 5];
        let mut bufs = [RenderBufferRef {
            data: &mut data,
            channels: 5,
            frame_count: 4,
        }];

        let consumed = render_into_buffers(&mut ring, &mut resampler, 1.0, &maps, &mut bufs);
        assert_eq!(consumed, 2);

        // Frame 0: mono = 0.5 * (0.6 - 0.4) = 0.1; quad = [0.6, -0.4, 0.0, 0.0].
        assert!((data[0] - 0.1).abs() < 1e-6);
        assert!((data[1] - 0.6).abs() < 1e-6);
        assert!((data[2] - (-0.4)).abs() < 1e-6);
        assert_eq!(data[3], 0.0);
        assert_eq!(data[4], 0.0);

        // Frame 1: NaN / Inf sanitized to 0.0.
        assert_eq!(&data[5..10], &[0.0, 0.0, 0.0, 0.0, 0.0]);

        // Frames 2..4: underrun tail filled with exact 0.0 silence (no garbage left).
        assert_eq!(&data[10..20], &[0.0; 10]);
    }
}
