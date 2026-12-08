#![allow(dead_code)]

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use rune::{AudioEvent, AudioOutput, AudioOutputState, AudioPushError, Waker};

use crate::models::{
    AudioOutputDevice, AudioOutputsSnapshot, clamp_sync_offset_ms,
};

use super::airplay_worker::{AirPlaySpeakerStatus, AirPlayTarget};
use super::multi_coreaudio::{
    LocalOutputTarget, MultiCoreAudioOutput, MultiPushError, SyncDelayBuffer,
    compute_local_sync_delay_ms,
};
use super::outputs::sort_outputs;
#[cfg(target_os = "macos")]
use super::spatial_macos::{SpatialMacAudioOutput, SpatialMacState};

#[derive(Clone)]
pub(super) struct MultiLocalHandle {
    inner: Arc<MultiCoreAudioOutput>,
    is_ending: Arc<AtomicBool>,
    is_paused: Arc<AtomicBool>,
}

impl MultiLocalHandle {
    pub(super) fn new(inner: MultiCoreAudioOutput) -> Self {
        Self {
            inner: Arc::new(inner),
            is_ending: Arc::new(AtomicBool::new(false)),
            is_paused: Arc::new(AtomicBool::new(true)),
        }
    }

    pub(super) fn set_device_volume(&self, device_uid: &str, volume: f32) {
        self.inner.set_device_volume(device_uid, volume);
    }
}

#[cfg(target_os = "macos")]
#[derive(Clone)]
pub(super) struct SpatialMacHandle {
    inner: Arc<SpatialMacAudioOutput>,
    local_volume_scale: Arc<Mutex<f32>>,
    master_volume: Arc<Mutex<f32>>,
    active_device_uid: Option<String>,
}

#[derive(Clone)]
pub(super) enum ActiveAudioOutput {
    Rune {
        output: AudioOutput,
        is_silent_pacer: bool,
        is_airplay_default: bool,
        local_volume_scale: Arc<Mutex<f32>>,
        master_volume: Arc<Mutex<f32>>,
        active_device_uid: Option<String>,
    },
    MultiLocal(MultiLocalHandle),
    #[cfg(target_os = "macos")]
    SpatialMac(SpatialMacHandle),
}

impl ActiveAudioOutput {
    pub(super) fn from_rune(
        output: AudioOutput,
        is_silent_pacer: bool,
        is_airplay_default: bool,
        master_volume: f32,
        local_scale: f32,
        active_device_uid: Option<String>,
    ) -> Self {
        let clamped_master = if master_volume.is_finite() {
            master_volume.clamp(0.0, 1.0)
        } else {
            1.0
        };
        let clamped_scale = if local_scale.is_finite() {
            local_scale.clamp(0.0, 1.0)
        } else {
            1.0
        };
        output.set_volume(if is_silent_pacer {
            0.0
        } else {
            (clamped_master * clamped_scale).clamp(0.0, 1.0)
        });
        Self::Rune {
            output,
            is_silent_pacer,
            is_airplay_default,
            local_volume_scale: Arc::new(Mutex::new(clamped_scale)),
            master_volume: Arc::new(Mutex::new(clamped_master)),
            active_device_uid,
        }
    }

    pub(super) fn from_multi_local(inner: MultiCoreAudioOutput) -> Self {
        Self::MultiLocal(MultiLocalHandle::new(inner))
    }

    #[cfg(target_os = "macos")]
    pub(super) fn from_spatial_mac(
        inner: SpatialMacAudioOutput,
        master_volume: f32,
        local_scale: f32,
        active_device_uid: Option<String>,
    ) -> Self {
        let clamped_master = if master_volume.is_finite() {
            master_volume.clamp(0.0, 1.0)
        } else {
            1.0
        };
        let clamped_scale = if local_scale.is_finite() {
            local_scale.clamp(0.0, 1.0)
        } else {
            1.0
        };
        inner.set_volume((clamped_master * clamped_scale).clamp(0.0, 1.0));
        Self::SpatialMac(SpatialMacHandle {
            inner: Arc::new(inner),
            local_volume_scale: Arc::new(Mutex::new(clamped_scale)),
            master_volume: Arc::new(Mutex::new(clamped_master)),
            active_device_uid,
        })
    }

    pub(super) fn into_reusable_rune(self) -> Option<(AudioOutput, bool)> {
        match self {
            Self::Rune {
                output,
                is_silent_pacer: false,
                is_airplay_default,
                ..
            } => Some((output, is_airplay_default)),
            _ => None,
        }
    }

    pub(super) fn is_silent_pacer(&self) -> bool {
        matches!(self, Self::Rune { is_silent_pacer: true, .. })
    }

    pub(super) fn play(&self) {
        match self {
            Self::Rune { output, .. } => output.play(),
            Self::MultiLocal(handle) => {
                handle.is_ending.store(false, Ordering::Release);
                handle.is_paused.store(false, Ordering::Release);
                let _ = handle.inner.play();
            }
            #[cfg(target_os = "macos")]
            Self::SpatialMac(handle) => handle.inner.play(),
        }
    }

    pub(super) fn pause(&self) {
        match self {
            Self::Rune { output, .. } => output.pause(),
            Self::MultiLocal(handle) => {
                handle.is_paused.store(true, Ordering::Release);
                handle.inner.pause();
            }
            #[cfg(target_os = "macos")]
            Self::SpatialMac(handle) => handle.inner.pause(),
        }
    }

    pub(super) fn flush(&self) {
        match self {
            Self::Rune { output, .. } => output.flush(),
            Self::MultiLocal(handle) => {
                handle.is_ending.store(false, Ordering::Release);
                handle.inner.flush();
            }
            #[cfg(target_os = "macos")]
            Self::SpatialMac(handle) => handle.inner.flush(),
        }
    }

    pub(super) fn finish(&self) {
        match self {
            Self::Rune { output, .. } => output.finish(),
            Self::MultiLocal(handle) => {
                handle.is_ending.store(true, Ordering::Release);
            }
            #[cfg(target_os = "macos")]
            Self::SpatialMac(handle) => handle.inner.finish(),
        }
    }

    pub(super) fn queued_frames(&self) -> u64 {
        match self {
            Self::Rune { output, .. } => output.position().queued_frames(),
            Self::MultiLocal(handle) => handle.inner.buffered_frames() as u64,
            #[cfg(target_os = "macos")]
            Self::SpatialMac(handle) => handle.inner.queued_frames(),
        }
    }

    pub(super) fn push_f32(&self, pcm: &[f32]) -> Result<usize, AudioPushError> {
        match self {
            Self::Rune { output, .. } => output.push_f32(pcm),
            Self::MultiLocal(handle) => {
                if handle.is_ending.load(Ordering::Acquire) {
                    return Err(AudioPushError::Draining);
                }
                handle.inner.push_f32(pcm).map_err(|err| match err {
                    MultiPushError::Full => AudioPushError::Full,
                    MultiPushError::DeviceLost => AudioPushError::DeviceLost,
                    MultiPushError::InvalidInput => AudioPushError::Unaligned,
                })
            }
            #[cfg(target_os = "macos")]
            Self::SpatialMac(handle) => handle.inner.push_f32(pcm),
        }
    }

    pub(super) fn set_volume(&self, volume: f32) {
        let clamped = if volume.is_finite() {
            volume.clamp(0.0, 1.0)
        } else {
            return;
        };
        match self {
            Self::Rune {
                output,
                is_silent_pacer,
                local_volume_scale,
                master_volume,
                ..
            } => {
                *lock_unpoison(master_volume) = clamped;
                if !*is_silent_pacer {
                    let scale = *lock_unpoison(local_volume_scale);
                    output.set_volume((clamped * scale).clamp(0.0, 1.0));
                }
            }
            Self::MultiLocal(handle) => handle.inner.set_master_volume(clamped),
            #[cfg(target_os = "macos")]
            Self::SpatialMac(handle) => {
                *lock_unpoison(&handle.master_volume) = clamped;
                let scale = *lock_unpoison(&handle.local_volume_scale);
                handle.inner.set_volume((clamped * scale).clamp(0.0, 1.0));
            }
        }
    }

    pub(super) fn set_local_device_volume(&self, device_uid: &str, volume: f32) {
        let clamped = if volume.is_finite() {
            volume.clamp(0.0, 1.0)
        } else {
            return;
        };
        match self {
            Self::Rune {
                output,
                is_silent_pacer,
                local_volume_scale,
                master_volume,
                active_device_uid,
                ..
            } => {
                if active_device_uid.as_deref() != Some(device_uid) {
                    return;
                }
                *lock_unpoison(local_volume_scale) = clamped;
                if !*is_silent_pacer {
                    let master = *lock_unpoison(master_volume);
                    output.set_volume((master * clamped).clamp(0.0, 1.0));
                }
            }
            Self::MultiLocal(handle) => handle.set_device_volume(device_uid, clamped),
            #[cfg(target_os = "macos")]
            Self::SpatialMac(handle) => {
                if handle.active_device_uid.as_deref() != Some(device_uid) {
                    return;
                }
                *lock_unpoison(&handle.local_volume_scale) = clamped;
                let master = *lock_unpoison(&handle.master_volume);
                handle.inner.set_volume((master * clamped).clamp(0.0, 1.0));
            }
        }
    }

    pub(super) fn update_follow_default_device(
        &mut self,
        default_uid: &Option<String>,
        default_volume: f32,
    ) {
        let changed = match self {
            Self::Rune {
                active_device_uid, ..
            } => {
                if active_device_uid != default_uid {
                    *active_device_uid = default_uid.clone();
                    true
                } else {
                    false
                }
            }
            #[cfg(target_os = "macos")]
            Self::SpatialMac(handle) => {
                if &handle.active_device_uid != default_uid {
                    handle.active_device_uid = default_uid.clone();
                    true
                } else {
                    false
                }
            }
            Self::MultiLocal(_) => false,
        };
        if changed {
            if let Some(uid) = default_uid.as_deref() {
                self.set_local_device_volume(uid, default_volume);
            } else if default_volume.is_finite() {
                let clamped = default_volume.clamp(0.0, 1.0);
                match self {
                    Self::Rune {
                        output,
                        is_silent_pacer,
                        local_volume_scale,
                        master_volume,
                        ..
                    } => {
                        *lock_unpoison(local_volume_scale) = clamped;
                        if !*is_silent_pacer {
                            let master = *lock_unpoison(master_volume);
                            output.set_volume((master * clamped).clamp(0.0, 1.0));
                        }
                    }
                    #[cfg(target_os = "macos")]
                    Self::SpatialMac(handle) => {
                        *lock_unpoison(&handle.local_volume_scale) = clamped;
                        let master = *lock_unpoison(&handle.master_volume);
                        handle.inner.set_volume((master * clamped).clamp(0.0, 1.0));
                    }
                    Self::MultiLocal(_) => {}
                }
            }
        }
    }

    #[cfg(test)]
    pub(super) fn local_volume_scale(&self) -> Option<f32> {
        match self {
            Self::Rune {
                local_volume_scale, ..
            } => Some(*lock_unpoison(local_volume_scale)),
            Self::MultiLocal(_) => None,
            #[cfg(target_os = "macos")]
            Self::SpatialMac(handle) => Some(*lock_unpoison(&handle.local_volume_scale)),
        }
    }

    pub(super) fn set_muted(&self, muted: bool) {
        match self {
            Self::Rune {
                output,
                is_silent_pacer,
                ..
            } => {
                if !*is_silent_pacer {
                    output.set_muted(muted);
                }
            }
            Self::MultiLocal(handle) => handle.inner.set_muted(muted),
            #[cfg(target_os = "macos")]
            Self::SpatialMac(handle) => handle.inner.set_muted(muted),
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
            Self::MultiLocal(handle) => handle.inner.heard_frames(),
            #[cfg(target_os = "macos")]
            Self::SpatialMac(handle) => handle.inner.heard_frames(),
        }
    }

    pub(super) fn state(&self) -> AudioOutputState {
        match self {
            Self::Rune { output, .. } => output.state(),
            Self::MultiLocal(handle) => {
                if !handle.inner.is_alive() {
                    return AudioOutputState::DeviceLost(
                        "CoreAudio output device disconnected".to_string(),
                    );
                }
                if handle.is_paused.load(Ordering::Acquire) {
                    return AudioOutputState::Paused;
                }
                if handle.is_ending.load(Ordering::Acquire) {
                    if handle.inner.buffered_frames() == 0 {
                        AudioOutputState::Ended
                    } else {
                        AudioOutputState::Draining
                    }
                } else {
                    AudioOutputState::Playing
                }
            }
            #[cfg(target_os = "macos")]
            Self::SpatialMac(handle) => match handle.inner.state() {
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
            Self::MultiLocal(_) => Vec::new(),
            #[cfg(target_os = "macos")]
            Self::SpatialMac(_) => Vec::new(),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(super) enum LocalOutputMode {
    FollowSystemDefault {
        default_volume: f32,
        default_uid: Option<String>,
    },
    SpecificOrAggregate(Vec<LocalOutputTarget>),
    SilentAirPlayOnly,
}

impl LocalOutputMode {
    pub(super) fn same_routing_shape(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::FollowSystemDefault { .. }, Self::FollowSystemDefault { .. }) => true,
            (Self::SilentAirPlayOnly, Self::SilentAirPlayOnly) => true,
            (Self::SpecificOrAggregate(a), Self::SpecificOrAggregate(b)) => {
                a.len() == b.len()
                    && a.iter()
                        .zip(b.iter())
                        .all(|(x, y)| x.device_uid == y.device_uid)
            }
            _ => false,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct RoutingPlan {
    pub local_mode: LocalOutputMode,
    pub airplay_targets: Vec<AirPlayTarget>,
    pub local_sync_delay_ms: u32,
}

impl RoutingPlan {
    pub(super) fn uses_spatial_mac(&self) -> bool {
        if !cfg!(target_os = "macos") || !self.airplay_targets.is_empty() {
            return false;
        }
        match &self.local_mode {
            LocalOutputMode::FollowSystemDefault { .. } => true,
            LocalOutputMode::SpecificOrAggregate(targets) => targets.len() == 1,
            LocalOutputMode::SilentAirPlayOnly => false,
        }
    }

    pub(super) fn same_local_backend_shape(&self, other: &Self) -> bool {
        self.local_mode.same_routing_shape(&other.local_mode)
            && self.uses_spatial_mac() == other.uses_spatial_mac()
    }
}

pub(super) struct OutputRouterState {
    discovered: Vec<AudioOutputDevice>,
    active_ids: HashSet<String>,
    has_explicit_selection: bool,
    per_device_volumes: HashMap<String, f32>,
    sync_offset_ms: i32,
    speaker_statuses: HashMap<String, AirPlaySpeakerStatus>,
    is_discovering: bool,
    last_error: Option<String>,
}

impl OutputRouterState {
    pub(super) fn new(sync_offset_ms: i32) -> Self {
        Self {
            discovered: Vec::new(),
            active_ids: HashSet::new(),
            has_explicit_selection: false,
            per_device_volumes: HashMap::new(),
            sync_offset_ms: clamp_sync_offset_ms(sync_offset_ms),
            speaker_statuses: HashMap::new(),
            is_discovering: false,
            last_error: None,
        }
    }

    pub(super) fn set_discovering(&mut self, is_discovering: bool) {
        self.is_discovering = is_discovering;
    }

    pub(super) fn set_last_error(&mut self, err: Option<String>) {
        self.last_error = err;
    }

    pub(super) fn update_discovered(&mut self, mut devices: Vec<AudioOutputDevice>) -> RoutingPlan {
        let mut seen_ids: HashSet<String> = devices.iter().map(|d| d.id.clone()).collect();
        for prev in &self.discovered {
            if !seen_ids.contains(&prev.id)
                && self.active_ids.contains(&prev.id)
                && self
                    .speaker_statuses
                    .get(&prev.id)
                    .is_some_and(|status| status.is_connected)
            {
                seen_ids.insert(prev.id.clone());
                devices.push(prev.clone());
            }
        }
        sort_outputs(&mut devices);
        let valid_ids: HashSet<&str> = devices.iter().map(|d| d.id.as_str()).collect();
        let prev_active_len = self.active_ids.len();
        if self.has_explicit_selection {
            self.active_ids.retain(|id| valid_ids.contains(id.as_str()));
        }
        self.discovered = devices;
        if self.has_explicit_selection
            && (self.active_ids.is_empty() || self.active_ids.len() < prev_active_len)
        {
            let remaining = std::mem::take(&mut self.active_ids);
            self.normalize_explicit_selection(remaining);
        }
        self.routing_plan()
    }

    pub(super) fn update_speaker_status(&mut self, status: AirPlaySpeakerStatus) {
        if let Some(ref err) = status.error {
            self.last_error = Some(err.clone());
        }
        self.speaker_statuses.insert(status.id.clone(), status);
    }

    pub(super) fn clear_speaker_status(&mut self, id: &str) {
        self.speaker_statuses.remove(id);
    }

    pub(super) fn sync_offset_ms(&self) -> i32 {
        self.sync_offset_ms
    }

    pub(super) fn set_sync_offset_ms(&mut self, offset_ms: i32) -> RoutingPlan {
        self.sync_offset_ms = clamp_sync_offset_ms(offset_ms);
        self.routing_plan()
    }

    fn normalize_explicit_selection(&mut self, next_ids: HashSet<String>) {
        let is_only_default_local = next_ids.len() == 1
            && next_ids.iter().all(|id| {
                self.discovered
                    .iter()
                    .any(|d| d.id == *id && d.kind.is_local() && d.is_default)
            });
        if next_ids.is_empty() || is_only_default_local {
            self.active_ids.clear();
            self.has_explicit_selection = false;
        } else {
            self.active_ids = next_ids;
            self.has_explicit_selection = true;
        }
    }

    fn effective_active_ids(&self) -> HashSet<String> {
        if self.has_explicit_selection && !self.active_ids.is_empty() {
            return self.active_ids.clone();
        }
        let mut set = HashSet::new();
        if let Some(default_dev) = self
            .discovered
            .iter()
            .find(|d| d.kind.is_local() && d.is_default)
        {
            set.insert(default_dev.id.clone());
        }
        set
    }

    fn effective_volume(&self, dev: &AudioOutputDevice) -> f32 {
        self.per_device_volumes
            .get(&dev.id)
            .copied()
            .unwrap_or(dev.volume)
            .clamp(0.0, 1.0)
    }

    pub(super) fn snapshot(&self) -> AudioOutputsSnapshot {
        let active = self.effective_active_ids();
        let devices = self
            .discovered
            .iter()
            .map(|dev| {
                let mut item = dev.clone();
                item.is_active = active.contains(&dev.id);
                item.volume = self.effective_volume(dev);
                if let Some(status) = self.speaker_statuses.get(&dev.id)
                    && item.is_active
                {
                    item.status_error = status.error.clone();
                } else {
                    item.status_error = None;
                }
                item
            })
            .collect();
        AudioOutputsSnapshot {
            devices,
            sync_offset_ms: self.sync_offset_ms,
            is_discovering: self.is_discovering,
            last_error: self.last_error.clone(),
        }
    }

    pub(super) fn routing_plan(&self) -> RoutingPlan {
        let active = self.effective_active_ids();
        let mut local_devices: Vec<&AudioOutputDevice> = self
            .discovered
            .iter()
            .filter(|d| d.kind.is_local() && active.contains(&d.id))
            .collect();

        // Put macOS default output first so it serves as aggregate master clock when included.
        local_devices.sort_by_key(|d| !d.is_default);

        let airplay_targets: Vec<AirPlayTarget> = self
            .discovered
            .iter()
            .filter(|d| d.kind.is_airplay() && active.contains(&d.id))
            .filter_map(|d| {
                let host = d.host.clone()?;
                let port = d.port.unwrap_or(7000);
                Some(AirPlayTarget {
                    id: d.id.clone(),
                    name: d.name.clone(),
                    host,
                    port,
                    volume: self.effective_volume(d),
                    has_explicit_volume: self.per_device_volumes.contains_key(&d.id),
                    model: d.model.clone(),
                    requires_home_access: d.requires_home_access,
                })
            })
            .collect();

        let local_mode = if local_devices.is_empty() {
            if airplay_targets.is_empty() {
                LocalOutputMode::FollowSystemDefault {
                    default_volume: 1.0,
                    default_uid: None,
                }
            } else {
                LocalOutputMode::SilentAirPlayOnly
            }
        } else if local_devices.len() == 1
            && (!self.has_explicit_selection || local_devices[0].is_default)
        {
            if local_devices[0].is_default {
                LocalOutputMode::FollowSystemDefault {
                    default_volume: self.effective_volume(local_devices[0]),
                    default_uid: local_devices[0].device_uid.clone(),
                }
            } else {
                LocalOutputMode::FollowSystemDefault {
                    default_volume: 1.0,
                    default_uid: None,
                }
            }
        } else {
            let targets: Vec<LocalOutputTarget> = local_devices
                .iter()
                .filter_map(|d| {
                    let uid = d.device_uid.clone()?;
                    Some(LocalOutputTarget {
                        device_uid: uid,
                        volume: self.effective_volume(d),
                    })
                })
                .collect();
            if targets.is_empty() {
                LocalOutputMode::FollowSystemDefault {
                    default_volume: 1.0,
                    default_uid: local_devices.first().and_then(|d| d.device_uid.clone()),
                }
            } else {
                LocalOutputMode::SpecificOrAggregate(targets)
            }
        };

        let has_mixed = !airplay_targets.is_empty()
            && !matches!(local_mode, LocalOutputMode::SilentAirPlayOnly);
        let local_sync_delay_ms = compute_local_sync_delay_ms(has_mixed, self.sync_offset_ms);

        RoutingPlan {
            local_mode,
            airplay_targets,
            local_sync_delay_ms,
        }
    }

    pub(super) fn resolve_device_selector(&self, selector: &str) -> Result<AudioOutputDevice, String> {
        let trimmed = selector.trim();
        if trimmed.is_empty() {
            return Err("Output selector cannot be empty.".to_string());
        }

        if let Some(dev) = self
            .discovered
            .iter()
            .find(|d| d.id == trimmed || d.device_uid.as_deref() == Some(trimmed))
        {
            return Ok(dev.clone());
        }

        let needle = normalize_match_name(trimmed);
        let exact: Vec<&AudioOutputDevice> = self
            .discovered
            .iter()
            .filter(|d| normalize_match_name(&d.name) == needle)
            .collect();
        if exact.len() == 1 {
            return Ok(exact[0].clone());
        }
        if exact.len() > 1 {
            let ids: Vec<&str> = exact.iter().map(|d| d.id.as_str()).collect();
            return Err(format!(
                "Multiple outputs match '{trimmed}' ({}). Specify an output id.",
                ids.join(", ")
            ));
        }

        let partial: Vec<&AudioOutputDevice> = self
            .discovered
            .iter()
            .filter(|d| normalize_match_name(&d.name).contains(&needle))
            .collect();
        if partial.len() == 1 {
            return Ok(partial[0].clone());
        }
        if partial.len() > 1 {
            let names: Vec<String> = partial
                .iter()
                .map(|d| format!("{} ({})", d.name, d.id))
                .collect();
            return Err(format!(
                "Ambiguous output '{trimmed}'. Matches: {}",
                names.join(", ")
            ));
        }

        let available: Vec<&str> = self.discovered.iter().map(|d| d.name.as_str()).collect();
        if available.is_empty() {
            Err(format!("Output '{trimmed}' not found (no outputs discovered yet)."))
        } else {
            Err(format!(
                "Output '{trimmed}' not found. Available: {}",
                available.join(", ")
            ))
        }
    }

    pub(super) fn set_outputs(
        &mut self,
        selectors: &[String],
        all_home: Option<bool>,
    ) -> Result<RoutingPlan, String> {
        let mut next_ids: HashSet<String> = HashSet::new();

        for sel in selectors {
            let dev = self.resolve_device_selector(sel)?;
            next_ids.insert(dev.id);
        }

        if let Some(enable_home) = all_home {
            if enable_home {
                let home_ids: Vec<String> = self
                    .discovered
                    .iter()
                    .filter(|d| d.kind.is_airplay())
                    .map(|d| d.id.clone())
                    .collect();
                if home_ids.is_empty() && next_ids.is_empty() {
                    return Err("No AirPlay or HomePod speakers discovered on the network.".to_string());
                }
                for id in home_ids {
                    next_ids.insert(id);
                }
            } else {
                if selectors.is_empty() {
                    next_ids = self.effective_active_ids();
                }
                let airplay_ids: HashSet<&str> = self
                    .discovered
                    .iter()
                    .filter(|d| d.kind.is_airplay())
                    .map(|d| d.id.as_str())
                    .collect();
                next_ids.retain(|id| !airplay_ids.contains(id.as_str()));
            }
        }

        self.last_error = None;
        self.normalize_explicit_selection(next_ids);

        Ok(self.routing_plan())
    }

    pub(super) fn toggle_output(&mut self, selector: &str) -> Result<RoutingPlan, String> {
        let dev = self.resolve_device_selector(selector)?;
        let mut next_ids = self.effective_active_ids();
        if !next_ids.remove(&dev.id) {
            next_ids.insert(dev.id.clone());
        } else {
            self.speaker_statuses.remove(&dev.id);
        }

        self.last_error = None;
        self.normalize_explicit_selection(next_ids);
        Ok(self.routing_plan())
    }

    pub(super) fn set_all_home_outputs(&mut self, enabled: bool) -> RoutingPlan {
        let mut next_ids = self.effective_active_ids();
        let airplay_ids: Vec<String> = self
            .discovered
            .iter()
            .filter(|d| d.kind.is_airplay())
            .map(|d| d.id.clone())
            .collect();

        if enabled {
            for id in airplay_ids {
                next_ids.insert(id);
            }
        } else {
            let ap_set: HashSet<&str> = airplay_ids.iter().map(String::as_str).collect();
            next_ids.retain(|id| !ap_set.contains(id.as_str()));
            for id in &airplay_ids {
                self.speaker_statuses.remove(id);
            }
        }

        self.last_error = None;
        self.normalize_explicit_selection(next_ids);
        self.routing_plan()
    }

    pub(super) fn set_output_volume(
        &mut self,
        selector: &str,
        volume: f32,
    ) -> Result<(AudioOutputDevice, f32, RoutingPlan), String> {
        if !volume.is_finite() {
            return Err("Output volume must be a finite number between 0.0 and 1.0.".to_string());
        }
        let dev = self.resolve_device_selector(selector)?;
        let clamped = volume.clamp(0.0, 1.0);
        self.per_device_volumes.insert(dev.id.clone(), clamped);
        let plan = self.routing_plan();
        Ok((dev, clamped, plan))
    }
}

pub(super) struct SyncDelayState {
    sample_rate: u32,
    channels: u16,
    buffer: SyncDelayBuffer,
    scratch: Vec<f32>,
}

impl SyncDelayState {
    pub(super) fn new() -> Self {
        Self {
            sample_rate: 44_100,
            channels: 2,
            buffer: SyncDelayBuffer::new(44_100, 2, 0),
            scratch: Vec::new(),
        }
    }

    pub(super) fn clear(&mut self) {
        self.buffer.clear();
        self.scratch.clear();
    }

    pub(super) fn set_delay_ms(&mut self, delay_ms: u32) {
        self.buffer.set_delay_ms(delay_ms);
    }

    pub(super) fn buffered_frames(&self) -> usize {
        self.buffer.buffered_frames()
    }

    pub(super) fn target_delay_frames(&self) -> usize {
        self.buffer.target_delay_frames()
    }

    pub(super) fn delay_ms(&self) -> u32 {
        self.buffer.delay_ms()
    }

    pub(super) fn process(
        &mut self,
        sample_rate: u32,
        channels: u16,
        delay_ms: u32,
        input: &[f32],
    ) -> Vec<f32> {
        if self.sample_rate != sample_rate || self.channels != channels {
            self.sample_rate = sample_rate.max(1);
            self.channels = channels.max(1);
            self.buffer = SyncDelayBuffer::new(self.sample_rate, self.channels, delay_ms);
        } else if self.buffer.delay_ms() != delay_ms {
            self.buffer.set_delay_ms(delay_ms);
        }
        self.buffer.push_and_pop(input, &mut self.scratch);
        self.scratch.clone()
    }
}

fn normalize_match_name(raw: &str) -> String {
    raw.trim()
        .replace(['\u{2019}', '\u{2018}'], "'")
        .to_ascii_lowercase()
}

fn lock_unpoison<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{AudioOutputKind, DEFAULT_AIRPLAY_SYNC_DELAY_MS};

    fn local_dev(uid: &str, name: &str, kind: AudioOutputKind, is_default: bool) -> AudioOutputDevice {
        AudioOutputDevice {
            id: format!("local:{uid}"),
            name: name.to_string(),
            kind,
            is_active: false,
            volume: 1.0,
            is_default,
            is_stereo_pair: false,
            requires_home_access: false,
            model: None,
            host: None,
            port: None,
            device_uid: Some(uid.to_string()),
            group_id: None,
            status_error: None,
        }
    }

    fn airplay_dev(id: &str, name: &str, host: &str, is_pair: bool) -> AudioOutputDevice {
        AudioOutputDevice {
            id: format!("airplay:{id}"),
            name: name.to_string(),
            kind: AudioOutputKind::HomePod,
            is_active: false,
            volume: 1.0,
            is_default: false,
            is_stereo_pair: is_pair,
            requires_home_access: true,
            model: Some("AudioAccessory5,1".to_string()),
            host: Some(host.to_string()),
            port: Some(7000),
            device_uid: Some(id.to_string()),
            group_id: None,
            status_error: None,
        }
    }

    fn sample_router() -> OutputRouterState {
        let mut r = OutputRouterState::new(0);
        r.update_discovered(vec![
            local_dev("BuiltInSpeakerDevice", "MacBook Pro Speakers", AudioOutputKind::BuiltIn, true),
            local_dev("AirPods-1", "Alex's AirPods Pro", AudioOutputKind::AirPods, false),
            local_dev("AirPods-2", "Guest AirPods", AudioOutputKind::AirPods, false),
            airplay_dev("AA:BB:CC:DD:EE:01", "Living Room", "192.0.2.10", false),
            airplay_dev("AA:BB:CC:DD:EE:02", "Office", "192.0.2.11", false),
            airplay_dev("AA:BB:CC:DD:EE:03", "Kitchen (Pair)", "192.0.2.12", true),
        ]);
        r
    }

    #[test]
    fn default_routing_follows_system_default_with_zero_delay() {
        let r = sample_router();
        let plan = r.routing_plan();
        assert!(matches!(plan.local_mode, LocalOutputMode::FollowSystemDefault { .. }));
        assert!(plan.airplay_targets.is_empty());
        assert_eq!(plan.local_sync_delay_ms, 0);

        let snap = r.snapshot();
        let active: Vec<&str> = snap
            .devices
            .iter()
            .filter(|d| d.is_active)
            .map(|d| d.name.as_str())
            .collect();
        assert_eq!(active, vec!["MacBook Pro Speakers"]);
    }

    #[test]
    fn multi_airpods_switches_to_specific_or_aggregate_mode() {
        let mut r = sample_router();
        let plan = r
            .set_outputs(
                &["Alex's AirPods Pro".to_string(), "Guest AirPods".to_string()],
                None,
            )
            .expect("multi airpods should resolve");
        match plan.local_mode {
            LocalOutputMode::SpecificOrAggregate(ref targets) => {
                assert_eq!(targets.len(), 2);
            }
            other => panic!("expected SpecificOrAggregate, got {other:?}"),
        }
        assert!(plan.airplay_targets.is_empty());
        assert_eq!(plan.local_sync_delay_ms, 0);
    }

    #[test]
    fn airplay_only_uses_silent_pacer_and_zero_local_delay() {
        let mut r = sample_router();
        let plan = r
            .set_outputs(&["living room".to_string(), "office".to_string()], None)
            .expect("homepods should resolve");
        assert_eq!(plan.local_mode, LocalOutputMode::SilentAirPlayOnly);
        assert_eq!(plan.airplay_targets.len(), 2);
        assert_eq!(plan.local_sync_delay_ms, 0);
    }

    #[test]
    fn mixed_local_and_homepod_enables_calibrated_sync_delay_with_offset() {
        let mut r = sample_router();
        let plan = r
            .set_outputs(&["MacBook Pro Speakers".to_string()], Some(true))
            .expect("mixed local + all_home should resolve");
        assert!(matches!(plan.local_mode, LocalOutputMode::FollowSystemDefault { .. }));
        assert_eq!(plan.airplay_targets.len(), 3);
        assert_eq!(plan.local_sync_delay_ms, DEFAULT_AIRPLAY_SYNC_DELAY_MS);

        let adjusted = r.set_sync_offset_ms(-150);
        assert_eq!(adjusted.local_sync_delay_ms, DEFAULT_AIRPLAY_SYNC_DELAY_MS - 150);

        let clamped = r.set_sync_offset_ms(9999);
        assert_eq!(r.sync_offset_ms(), 500);
        assert_eq!(clamped.local_sync_delay_ms, DEFAULT_AIRPLAY_SYNC_DELAY_MS + 500);
    }

    #[test]
    fn deselecting_last_output_falls_back_to_system_default() {
        let mut r = sample_router();
        let _ = r.set_outputs(&["Living Room".to_string()], None).unwrap();
        let plan = r.toggle_output("Living Room").unwrap();
        assert!(matches!(plan.local_mode, LocalOutputMode::FollowSystemDefault { .. }));
        assert!(plan.airplay_targets.is_empty());
    }

    #[test]
    fn set_output_volume_clamps_and_persists_across_discovery() {
        let mut r = sample_router();
        let (dev, vol, _) = r.set_output_volume("Living Room", 0.42).unwrap();
        assert_eq!(dev.name, "Living Room");
        assert!((vol - 0.42).abs() < 1e-6);

        let snap = r.snapshot();
        let living_room = snap.devices.iter().find(|d| d.name == "Living Room").unwrap();
        assert!((living_room.volume - 0.42).abs() < 1e-6);
    }

    #[test]
    fn rune_output_ignores_inactive_local_device_volume_updates() {
        let spec = rune::AudioOutputSpec::new(rune::SampleFormat::F32, 48_000, 2);
        let silent = AudioOutput::open_silent(spec).expect("silent output should open");
        let active = ActiveAudioOutput::from_rune(
            silent,
            false,
            false,
            0.8,
            1.0,
            Some("BuiltInSpeakerDevice".to_string()),
        );

        // Updating an inactive device UID must not alter the active stream's local scale.
        active.set_local_device_volume("AirPods-1", 0.25);
        assert!((active.local_volume_scale().unwrap() - 1.0).abs() < 1e-6);

        // Updating the matching active device UID updates the local scale.
        active.set_local_device_volume("BuiltInSpeakerDevice", 0.5);
        assert!((active.local_volume_scale().unwrap() - 0.5).abs() < 1e-6);
    }

    #[test]
    fn update_discovered_preserves_connected_active_airplay_speaker_on_mdns_miss() {
        let mut r = sample_router();
        let plan = r.set_outputs(&["Living Room".to_string()], None).unwrap();
        assert_eq!(plan.local_mode, LocalOutputMode::SilentAirPlayOnly);
        assert_eq!(plan.airplay_targets.len(), 1);
        let living_room_id = plan.airplay_targets[0].id.clone();

        // Mark Living Room as actively connected.
        r.update_speaker_status(AirPlaySpeakerStatus {
            id: living_room_id.clone(),
            is_connected: true,
            error: None,
        });

        // Transient mDNS scan omits Living Room; router must preserve it and NOT flip to MacBook speakers.
        let local_only = vec![local_dev(
            "BuiltInSpeakerDevice",
            "MacBook Pro Speakers",
            AudioOutputKind::BuiltIn,
            true,
        )];
        let preserved_plan = r.update_discovered(local_only.clone());
        assert_eq!(preserved_plan.local_mode, LocalOutputMode::SilentAirPlayOnly);
        assert_eq!(preserved_plan.airplay_targets.len(), 1);
        assert_eq!(preserved_plan.airplay_targets[0].id, living_room_id);

        // Once disconnected, omitting it from discovery falls back cleanly to system default.
        r.update_speaker_status(AirPlaySpeakerStatus {
            id: living_room_id,
            is_connected: false,
            error: Some("disconnected".to_string()),
        });
        let fallback_plan = r.update_discovered(local_only);
        assert!(matches!(
            fallback_plan.local_mode,
            LocalOutputMode::FollowSystemDefault {
                default_uid: Some(ref uid),
                ..
            } if uid == "BuiltInSpeakerDevice"
        ));
        assert!(fallback_plan.airplay_targets.is_empty());
    }

    #[test]
    fn sync_delay_state_tail_drain_emits_exact_remaining_delayed_samples() {
        // 1000 Hz stereo, 10 ms => 10 frames (20 samples) delay.
        let mut delay = SyncDelayState::new();
        let mut input = Vec::new();
        for f in 1..=25 {
            input.push(f as f32);
            input.push(-(f as f32));
        }

        let main_out = delay.process(1000, 2, 10, &input);
        assert_eq!(delay.buffered_frames(), 10);
        assert_eq!(main_out.len(), 50);
        // First 10 frames are silence, next 15 frames are frames 1..=15.
        assert!(main_out[..20].iter().all(|&s| s == 0.0));
        assert_eq!(&main_out[20..50], &input[..30]);

        // Feed buffered_frames (10 frames) of silence in two 5-frame chunks at EOF.
        let remaining = delay.buffered_frames();
        let silence_chunk = [0.0f32; 5 * 2];
        let mut drained = Vec::new();
        let mut left = remaining;
        while left > 0 {
            let n = left.min(5);
            drained.extend_from_slice(&delay.process(1000, 2, 10, &silence_chunk[..n * 2]));
            left -= n;
        }
        // Tail drain must emit the exact final 10 frames (frames 16..=25).
        assert_eq!(drained, input[30..50]);

        // Combined output after initial 10-frame delay equals the full original track.
        let mut full_audio = main_out[20..].to_vec();
        full_audio.extend_from_slice(&drained);
        assert_eq!(full_audio, input);
    }

    #[test]
    fn routing_plan_uses_spatial_mac_for_single_local_only() {
        let mut r = sample_router();

        // Default output only uses SpatialMac on macOS.
        let default_plan = r.routing_plan();
        assert_eq!(default_plan.uses_spatial_mac(), cfg!(target_os = "macos"));

        // Single specific local output (AirPods Pro only) uses SpatialMac on macOS.
        let single_local = r
            .set_outputs(&["Alex's AirPods Pro".to_string()], None)
            .expect("single local output should resolve");
        assert_eq!(single_local.uses_spatial_mac(), cfg!(target_os = "macos"));

        // Two local outputs (multi-AirPods) must use MultiLocal, not SpatialMac.
        let multi_local = r
            .set_outputs(
                &["Alex's AirPods Pro".to_string(), "Guest AirPods".to_string()],
                None,
            )
            .expect("multi local outputs should resolve");
        assert!(!multi_local.uses_spatial_mac());

        // AirPlay only uses silent pacer, not SpatialMac.
        let airplay_only = r
            .set_outputs(&["Living Room".to_string()], None)
            .expect("airplay output should resolve");
        assert!(!airplay_only.uses_spatial_mac());

        // Mixed local + AirPlay must not use SpatialMac, and toggling AirPlay changes backend shape on macOS.
        let mixed = r
            .set_outputs(&["MacBook Pro Speakers".to_string()], Some(true))
            .expect("mixed local + airplay should resolve");
        assert!(!mixed.uses_spatial_mac());
        assert_eq!(
            default_plan.same_local_backend_shape(&mixed),
            !cfg!(target_os = "macos")
        );
    }

    #[test]
    fn toggling_airplay_on_then_off_resets_explicit_selection_and_follows_control_center_airplay() {
        let mut r = sample_router();
        let _ = r.set_output_volume("MacBook Pro Speakers", 0.4).unwrap();

        let with_airplay = r.toggle_output("Living Room").unwrap();
        assert!(r.has_explicit_selection);
        assert_eq!(with_airplay.airplay_targets.len(), 1);

        let back_to_default = r.toggle_output("Living Room").unwrap();
        assert!(!r.has_explicit_selection);
        assert!(back_to_default.airplay_targets.is_empty());
        assert!(matches!(
            back_to_default.local_mode,
            LocalOutputMode::FollowSystemDefault {
                default_volume,
                default_uid: Some(ref uid),
            } if uid == "BuiltInSpeakerDevice" && (default_volume - 0.4).abs() < 1e-6
        ));

        // Simulate macOS Control Center switching system default to an excluded AirPlay device
        // so no discovered local non-AirPlay device has is_default = true.
        let cc_plan = r.update_discovered(vec![
            local_dev("BuiltInSpeakerDevice", "MacBook Pro Speakers", AudioOutputKind::BuiltIn, false),
            local_dev("AirPods-1", "Alex's AirPods Pro", AudioOutputKind::AirPods, false),
            airplay_dev("AA:BB:CC:DD:EE:01", "Living Room", "192.0.2.10", false),
        ]);
        assert!(!r.has_explicit_selection);
        assert_eq!(
            cc_plan.local_mode,
            LocalOutputMode::FollowSystemDefault {
                default_volume: 1.0,
                default_uid: None,
            }
        );
    }

    #[test]
    fn explicit_non_default_local_device_remains_pinned_across_discovery() {
        let mut r = sample_router();
        let pinned = r
            .set_outputs(&["Alex's AirPods Pro".to_string()], None)
            .expect("non-default local device should resolve");
        assert!(r.has_explicit_selection);
        match pinned.local_mode {
            LocalOutputMode::SpecificOrAggregate(ref targets) => {
                assert_eq!(targets.len(), 1);
                assert_eq!(targets[0].device_uid, "AirPods-1");
            }
            other => panic!("expected SpecificOrAggregate, got {other:?}"),
        }

        let after_discovery = r.update_discovered(vec![
            local_dev("BuiltInSpeakerDevice", "MacBook Pro Speakers", AudioOutputKind::BuiltIn, true),
            local_dev("AirPods-1", "Alex's AirPods Pro", AudioOutputKind::AirPods, false),
            airplay_dev("AA:BB:CC:DD:EE:01", "Living Room", "192.0.2.10", false),
        ]);
        assert!(r.has_explicit_selection);
        match after_discovery.local_mode {
            LocalOutputMode::SpecificOrAggregate(ref targets) => {
                assert_eq!(targets.len(), 1);
                assert_eq!(targets[0].device_uid, "AirPods-1");
            }
            other => panic!("expected SpecificOrAggregate after discovery, got {other:?}"),
        }
    }

    #[test]
    fn set_all_home_outputs_false_resets_explicit_selection_when_default_local_remains() {
        let mut r = sample_router();
        let enabled = r.set_all_home_outputs(true);
        assert!(r.has_explicit_selection);
        assert_eq!(enabled.airplay_targets.len(), 3);

        let disabled = r.set_all_home_outputs(false);
        assert!(!r.has_explicit_selection);
        assert!(disabled.airplay_targets.is_empty());
        assert!(matches!(
            disabled.local_mode,
            LocalOutputMode::FollowSystemDefault {
                default_uid: Some(ref uid),
                ..
            } if uid == "BuiltInSpeakerDevice"
        ));

        let cc_plan = r.update_discovered(vec![
            local_dev("BuiltInSpeakerDevice", "MacBook Pro Speakers", AudioOutputKind::BuiltIn, false),
            local_dev("AirPods-1", "Alex's AirPods Pro", AudioOutputKind::AirPods, false),
            airplay_dev("AA:BB:CC:DD:EE:01", "Living Room", "192.0.2.10", false),
        ]);
        assert!(!r.has_explicit_selection);
        assert_eq!(
            cc_plan.local_mode,
            LocalOutputMode::FollowSystemDefault {
                default_volume: 1.0,
                default_uid: None,
            }
        );
    }

    #[test]
    fn airplay_target_has_explicit_volume_tracks_set_output_volume() {
        let mut r = sample_router();
        let before = r.set_outputs(&["Living Room".to_string()], None).unwrap();
        assert_eq!(before.airplay_targets.len(), 1);
        assert!(!before.airplay_targets[0].has_explicit_volume);

        let (_, _, after) = r.set_output_volume("Living Room", 0.65).unwrap();
        assert_eq!(after.airplay_targets.len(), 1);
        assert!(after.airplay_targets[0].has_explicit_volume);
        assert!((after.airplay_targets[0].volume - 0.65).abs() < 1e-6);
    }

    #[test]
    fn update_follow_default_device_resets_and_restores_volume_scale() {
        let spec = rune::AudioOutputSpec::new(rune::SampleFormat::F32, 48_000, 2);
        let silent = AudioOutput::open_silent(spec).expect("silent output should open");
        let mut active = ActiveAudioOutput::from_rune(
            silent,
            false,
            false,
            0.8,
            0.35,
            Some("BuiltInSpeakerDevice".to_string()),
        );
        assert!((active.local_volume_scale().unwrap() - 0.35).abs() < 1e-6);

        active.update_follow_default_device(&None, 1.0);
        assert!((active.local_volume_scale().unwrap() - 1.0).abs() < 1e-6);

        active.update_follow_default_device(&Some("BuiltInSpeakerDevice".to_string()), 0.45);
        assert!((active.local_volume_scale().unwrap() - 0.45).abs() < 1e-6);
    }

    #[test]
    fn control_center_airplay_allows_pinning_local_or_toggling_homepod_cleanly() {
        let mut r = sample_router();
        // Switch macOS Control Center default to an excluded AirPlay device (all local is_default = false).
        let cc_devices = vec![
            local_dev("BuiltInSpeakerDevice", "MacBook Pro Speakers", AudioOutputKind::BuiltIn, false),
            local_dev("AirPods-1", "Alex's AirPods Pro", AudioOutputKind::AirPods, false),
            airplay_dev("AA:BB:CC:DD:EE:01", "Living Room", "192.0.2.10", false),
        ];
        let cc_plan = r.update_discovered(cc_devices.clone());
        assert_eq!(
            cc_plan.local_mode,
            LocalOutputMode::FollowSystemDefault {
                default_volume: 1.0,
                default_uid: None,
            }
        );
        assert!(r.snapshot().devices.iter().all(|d| !d.is_active));

        // Toggling a HomePod ON then OFF while Control Center AirPlay is active returns cleanly to FollowSystemDefault.
        let ap_on = r.toggle_output("Living Room").unwrap();
        assert_eq!(ap_on.local_mode, LocalOutputMode::SilentAirPlayOnly);
        assert_eq!(ap_on.airplay_targets.len(), 1);
        let ap_off = r.toggle_output("Living Room").unwrap();
        assert!(!r.has_explicit_selection);
        assert!(ap_off.airplay_targets.is_empty());
        assert_eq!(
            ap_off.local_mode,
            LocalOutputMode::FollowSystemDefault {
                default_volume: 1.0,
                default_uid: None,
            }
        );

        // Toggling BuiltInSpeakerDevice while Control Center AirPlay is active pins it explicitly.
        let pinned_via_toggle = r.toggle_output("MacBook Pro Speakers").unwrap();
        assert!(r.has_explicit_selection);
        match pinned_via_toggle.local_mode {
            LocalOutputMode::SpecificOrAggregate(ref targets) => {
                assert_eq!(targets.len(), 1);
                assert_eq!(targets[0].device_uid, "BuiltInSpeakerDevice");
            }
            other => panic!("expected SpecificOrAggregate via toggle, got {other:?}"),
        }

        // Pinning via set_outputs also pins BuiltInSpeakerDevice explicitly.
        let pinned_via_set = r
            .set_outputs(&["MacBook Pro Speakers".to_string()], None)
            .unwrap();
        assert!(r.has_explicit_selection);
        match pinned_via_set.local_mode {
            LocalOutputMode::SpecificOrAggregate(ref targets) => {
                assert_eq!(targets.len(), 1);
                assert_eq!(targets[0].device_uid, "BuiltInSpeakerDevice");
            }
            other => panic!("expected SpecificOrAggregate via set_outputs, got {other:?}"),
        }
    }

    #[test]
    fn disappearing_airplay_from_mixed_mode_resets_explicit_selection_to_default() {
        let mut r = sample_router();
        let mixed = r.toggle_output("Living Room").unwrap();
        assert!(r.has_explicit_selection);
        assert_eq!(mixed.airplay_targets.len(), 1);

        // Living Room disappears from discovery, leaving only default BuiltInSpeakerDevice.
        let after_drop = r.update_discovered(vec![
            local_dev("BuiltInSpeakerDevice", "MacBook Pro Speakers", AudioOutputKind::BuiltIn, true),
            local_dev("AirPods-1", "Alex's AirPods Pro", AudioOutputKind::AirPods, false),
        ]);
        assert!(!r.has_explicit_selection);
        assert!(after_drop.airplay_targets.is_empty());

        // Subsequent switch to Control Center AirPlay follows system default cleanly.
        let cc_plan = r.update_discovered(vec![
            local_dev("BuiltInSpeakerDevice", "MacBook Pro Speakers", AudioOutputKind::BuiltIn, false),
            local_dev("AirPods-1", "Alex's AirPods Pro", AudioOutputKind::AirPods, false),
        ]);
        assert!(!r.has_explicit_selection);
        assert_eq!(
            cc_plan.local_mode,
            LocalOutputMode::FollowSystemDefault {
                default_volume: 1.0,
                default_uid: None,
            }
        );
    }
}
