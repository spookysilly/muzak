pub mod outputs;
pub mod route_monitor;
pub mod routing_arbiter;
mod router;
#[cfg(target_os = "macos")]
pub mod spatial_macos;
mod spotify_sink;
pub mod webkit_player;

pub use muzak_core::eq;
use muzak_core::ios_player;

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use rune::{
    AudioEvent, AudioOutput, AudioOutputSpec, AudioOutputState, AudioPushError, SampleFormat, Waker,
};

use crate::models::{
    AudioOutputDevice, AudioOutputKind, AudioOutputsSnapshot, AudioQuality, AuthCredentials, MusicProvider, PlaybackSnapshot,
    PlaybackStatus,
};

use outputs::OutputWatcher;
use router::ActiveAudioOutput;
#[cfg(target_os = "macos")]
use spatial_macos::SpatialMacAudioOutput;

pub use webkit_player::WebKitSyncedCookies;
use webkit_player::{
    WebKitBridgeEvent, WebKitEventType, WebKitPlaybackStatus, WebKitPlayerEvent, WebKitYtmPlayer,
};

const DEFAULT_VOLUME: f32 = 0.85;
const CANCEL_SLEEP_SLICE: Duration = Duration::from_millis(25);
const UI_PROGRESS_WAKE_INTERVAL: Duration = Duration::from_millis(125);
const AUDIO_BUFFER_DURATION: Duration = Duration::from_millis(200);
const ROUTE_CHANGE_FALLBACK_WINDOW: Duration = Duration::from_secs(2);
const DEVICE_LOST_FALLBACK_WINDOW: Duration = Duration::from_secs(3);
/// After the user picks an output in Muzak, the resulting route change is
/// intentional and must not trigger the "headphones disconnected" auto-pause.
const EXPLICIT_ROUTE_CHANGE_WINDOW: Duration = Duration::from_secs(3);
const DEVICE_LOST_RETRY_BACKOFFS: [Duration; 5] = [
    Duration::from_millis(100),
    Duration::from_millis(250),
    Duration::from_millis(500),
    Duration::from_millis(500),
    Duration::from_millis(650),
];
const YOUTUBE_UNSUPPORTED: &str =
    "YouTube Music playback needs the macOS WebKit player and isn't available here.";

/// `known` is the AirPods set recorded when suppression started. A pair not in
/// it ends suppression; pairs that disconnected are forgotten so reconnecting
/// them later also counts as new.
fn update_arbitration_suppression(
    suppressed_with: &mut Option<HashSet<String>>,
    connected_airpods: &HashSet<String>,
) {
    if let Some(known) = suppressed_with.as_mut() {
        if connected_airpods.iter().any(|uid| !known.contains(uid)) {
            *suppressed_with = None;
        } else {
            known.retain(|uid| connected_airpods.contains(uid));
        }
    }
}

fn airpods_uids(devices: &[AudioOutputDevice]) -> HashSet<String> {
    devices
        .iter()
        .filter(|d| d.kind == AudioOutputKind::AirPods)
        .filter_map(|d| d.device_uid.clone())
        .collect()
}

pub fn fetch_track_metadata_fast(video_id: &str) -> Result<crate::models::Track, String> {
    ios_player::fetch_ios_track_metadata(video_id)
}

/// What to do when the macOS default output changes.
#[derive(Debug, PartialEq)]
enum RouteReaction {
    /// Headphones went away mid-playback: pause rather than blast the speakers.
    AutoPause { previous_device: String },
    /// Playing and the device changed: reopen the Rust output on the new default.
    Reattach,
    /// Not playing: drop the warm output and reset AirPods arbitration.
    Settle { leave_arbitration: bool },
    None,
}

/// `is_explicit` is true right after the user picked an output in Muzak; that
/// switch is intentional, so it never auto-pauses but still reattaches.
fn route_reaction(
    previous: &route_monitor::OutputRouteInfo,
    current: &route_monitor::OutputRouteInfo,
    is_actively_playing: bool,
    is_explicit: bool,
) -> RouteReaction {
    let device_changed = previous.device_id != current.device_id;
    match route_monitor::evaluate_route_transition(Some(previous), current, is_actively_playing) {
        route_monitor::RouteTransitionAction::AutoPause {
            previous_device, ..
        } if !is_explicit => RouteReaction::AutoPause { previous_device },
        route_monitor::RouteTransitionAction::AutoPause { .. }
        | route_monitor::RouteTransitionAction::Continue => {
            if device_changed {
                RouteReaction::Reattach
            } else {
                RouteReaction::None
            }
        }
        route_monitor::RouteTransitionAction::NoOp => {
            if device_changed || previous.kind != current.kind {
                RouteReaction::Settle {
                    leave_arbitration: previous.kind
                        == route_monitor::OutputRouteKind::ExternalOrHeadphones
                        && current.kind == route_monitor::OutputRouteKind::BuiltInSpeakers,
                }
            } else {
                RouteReaction::None
            }
        }
    }
}

pub struct AudioEngine {
    shared: Arc<EngineShared>,
}

impl Default for AudioEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for AudioEngine {
    fn drop(&mut self) {
        self.shutdown();
    }
}

impl AudioEngine {
    pub fn new() -> Self {
        Self {
            shared: Arc::new(EngineShared {
                generation: AtomicU64::new(0),
                is_shutdown: AtomicBool::new(false),
                state: Mutex::new(EngineState::new()),
                control_cv: Condvar::new(),
                audio_quality: Mutex::new(AudioQuality::Best),
                eq: eq::EqHandle::new(eq::EqSettings::default()),
                route_monitor: Mutex::new(None),
                routing_arbiter: routing_arbiter::RoutingArbiterController::new(),
                spotify_client: Mutex::new(None),
                output_watcher: Mutex::new(None),
                explicit_route_change_at: Mutex::new(None),
                arbitration_suppressed_with: Mutex::new(None),
                allow_webkit: AtomicBool::new(false),
                youtube_cookie: Mutex::new(None),
                last_seeded_webkit_cookie: Mutex::new(None),
                pending_synced_cookies: Mutex::new(None),
                webkit_player: Mutex::new(None),
                #[cfg(test)]
                webkit_prebuffer_requests: Mutex::new(Vec::new()),
            }),
        }
    }

    pub fn set_allow_webkit(&self, allow: bool) {
        self.shared.allow_webkit.store(allow, Ordering::Release);
    }

    #[cfg(test)]
    pub fn take_webkit_prebuffer_requests(&self) -> Vec<String> {
        std::mem::take(&mut *lock_unpoison(&self.shared.webkit_prebuffer_requests))
    }

    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub fn open_webkit_login_window(&self) {
        if !cfg!(target_os = "macos")
            || !self.shared.allow_webkit.load(Ordering::Acquire)
            || self.shared.is_shutdown.load(Ordering::Acquire)
        {
            return;
        }
        if let Ok(player) = self.shared.ensure_webkit_player() {
            self.shared.seed_webkit_cookies_if_needed(&player, false);
            player.open_login_window();
        }
    }

    pub fn set_audio_quality(&self, quality: AudioQuality) {
        let mut guard = lock_unpoison(&self.shared.audio_quality);
        *guard = quality;
    }

    pub fn set_youtube_auth(&self, creds: Option<&AuthCredentials>) {
        let cookie = creds.map(|c| c.cookie.clone());
        {
            let mut guard = lock_unpoison(&self.shared.youtube_cookie);
            *guard = cookie.clone();
        }
        if cookie.is_none() {
            *lock_unpoison(&self.shared.last_seeded_webkit_cookie) = None;
        } else if let Some(player) = self.shared.webkit_player_handle() {
            self.shared.seed_webkit_cookies_if_needed(&player, false);
        }
    }

    pub fn set_youtube_auth_forced(&self, creds: &AuthCredentials) {
        {
            let mut guard = lock_unpoison(&self.shared.youtube_cookie);
            *guard = Some(creds.cookie.clone());
        }
        *lock_unpoison(&self.shared.pending_synced_cookies) = None;
        if cfg!(target_os = "macos")
            && self.shared.allow_webkit.load(Ordering::Acquire)
            && !self.shared.is_shutdown.load(Ordering::Acquire)
        {
            if let Ok(player) = self.shared.ensure_webkit_player() {
                self.shared.seed_webkit_cookies_if_needed(&player, true);
            }
        } else if let Some(player) = self.shared.webkit_player_handle() {
            self.shared.seed_webkit_cookies_if_needed(&player, true);
        }
    }

    pub fn sync_youtube_auth_from_webkit(&self, creds: &AuthCredentials) {
        {
            let mut guard = lock_unpoison(&self.shared.youtube_cookie);
            *guard = Some(creds.cookie.clone());
        }
        {
            let mut last = lock_unpoison(&self.shared.last_seeded_webkit_cookie);
            *last = Some(creds.cookie.clone());
        }
    }

    pub fn clear_youtube_auth(&self) {
        *lock_unpoison(&self.shared.youtube_cookie) = None;
        *lock_unpoison(&self.shared.last_seeded_webkit_cookie) = None;
        *lock_unpoison(&self.shared.pending_synced_cookies) = None;
        if cfg!(target_os = "macos")
            && self.shared.allow_webkit.load(Ordering::Acquire)
            && !self.shared.is_shutdown.load(Ordering::Acquire)
        {
            if let Ok(player) = self.shared.ensure_webkit_player() {
                player.clear_cookies();
            }
        } else if let Some(player) = self.shared.webkit_player_handle() {
            player.clear_cookies();
        }
    }

    pub fn take_synced_cookies(&self) -> Option<WebKitSyncedCookies> {
        lock_unpoison(&self.shared.pending_synced_cookies).take()
    }

    pub fn set_spotify_client(&self, client: crate::spotify::SpotifyClient) {
        let mut guard = lock_unpoison(&self.shared.spotify_client);
        *guard = Some(client);
    }

    pub fn enable_route_monitor(&self) {
        if self.shared.is_shutdown.load(Ordering::Acquire) {
            return;
        }
        let mut guard = lock_unpoison(&self.shared.route_monitor);
        if guard.is_some() {
            return;
        }

        let shared_cb = Arc::clone(&self.shared);
        let monitor = Arc::new(route_monitor::AudioRouteMonitor::start(move |ev| {
            if shared_cb.is_shutdown.load(Ordering::Acquire) {
                return;
            }
            let is_actively_playing = {
                let state = lock_unpoison(&shared_cb.state);
                state.desired_playing
                    && matches!(
                        state.status,
                        PlaybackStatus::Playing | PlaybackStatus::Buffering
                    )
            };
            if let Some(watcher) = lock_unpoison(&shared_cb.output_watcher).as_ref() {
                watcher.mark_dirty();
            }
            let is_explicit = shared_cb.is_explicit_route_change();
            match route_reaction(&ev.previous, &ev.current, is_actively_playing, is_explicit) {
                RouteReaction::AutoPause { previous_device } => {
                    shared_cb.pause_for_route_change(&previous_device);
                }
                RouteReaction::Reattach => shared_cb.detach_active_output_preserving_position(),
                RouteReaction::Settle { leave_arbitration } => {
                    shared_cb.clear_warm_output();
                    if leave_arbitration {
                        shared_cb.routing_arbiter.leave_now();
                    } else {
                        shared_cb.routing_arbiter.mark_needs_arbitration();
                    }
                }
                RouteReaction::None => {}
            }
        }));
        *guard = Some(monitor);
    }

    pub fn take_route_pause_notice(&self) -> Option<String> {
        let mut state = lock_unpoison(&self.shared.state);
        state.pending_route_pause_notice.take()
    }

    /// Starts watching CoreAudio for output devices coming and going.
    pub fn enable_output_watch(&self) {
        if self.shared.is_shutdown.load(Ordering::Acquire) {
            return;
        }
        let mut guard = lock_unpoison(&self.shared.output_watcher);
        if guard.is_some() {
            return;
        }
        let shared = Arc::clone(&self.shared);
        *guard = Some(OutputWatcher::start(move || {
            if !shared.is_shutdown.load(Ordering::Acquire) {
                shared.refresh_arbitration_suppression();
                shared.wake_ui();
            }
        }));
    }

    /// Local outputs plus the current AirPlay default (if any), with the
    /// macOS default output marked active.
    pub fn outputs_snapshot(&self) -> AudioOutputsSnapshot {
        match lock_unpoison(&self.shared.output_watcher).as_ref() {
            Some(watcher) => watcher.snapshot(),
            None => AudioOutputsSnapshot {
                devices: outputs::enumerate_outputs(),
                last_error: None,
            },
        }
    }

    pub fn refresh_outputs(&self) {
        if let Some(watcher) = lock_unpoison(&self.shared.output_watcher).as_ref() {
            watcher.mark_dirty();
        }
    }

    /// Plays through `selector` (id, CoreAudio UID or name) by making it the
    /// macOS default output. WebKit and the Spotify pipeline follow it.
    pub fn select_output(&self, selector: &str) -> Result<AudioOutputsSnapshot, String> {
        self.refresh_outputs();
        let snapshot = self.outputs_snapshot();
        let device = outputs::find_output(&snapshot.devices, selector)?.clone();
        if device.kind.is_airplay() {
            if device.is_active {
                return Ok(snapshot);
            }
            return Err(
                "AirPlay speakers are chosen from the macOS Control Center sound menu."
                    .to_string(),
            );
        }
        let uid = device
            .device_uid
            .as_deref()
            .ok_or_else(|| format!("{} has no CoreAudio device id", device.name))?;
        *lock_unpoison(&self.shared.explicit_route_change_at) = Some(Instant::now());
        self.shared.clear_speaker_fallback();
        if device.kind == AudioOutputKind::AirPods {
            *lock_unpoison(&self.shared.arbitration_suppressed_with) = None;
        } else {
            // The user chose this device over the AirPods: stop asking macOS to
            // route to AirPods until they pick AirPods again or a new pair
            // connects (see `refresh_arbitration_suppression`).
            let connected = airpods_uids(&snapshot.devices);
            *lock_unpoison(&self.shared.arbitration_suppressed_with) = Some(connected);
            self.shared.routing_arbiter.leave_now();
        }
        let result = outputs::set_system_default_output(uid);
        if let Some(watcher) = lock_unpoison(&self.shared.output_watcher).as_ref() {
            watcher.set_last_error(result.as_ref().err().cloned());
            watcher.mark_dirty();
        }
        result?;
        self.shared.wake_ui();
        Ok(self.outputs_snapshot())
    }

    pub fn prewarm(&self) {
        if self.shared.is_shutdown.load(Ordering::Acquire) {
            return;
        }
        if cfg!(target_os = "macos")
            && self.shared.allow_webkit.load(Ordering::Acquire)
            && let Ok(player) = self.shared.ensure_webkit_player()
        {
            self.shared.probe_webkit_cookies_on_startup(&player);
            if self.shared.should_use_webkit_for_youtube() {
                player.prewarm();
            }
        }
    }

    /// Hover/visible-row hint: high-priority hints prebuffer the track in the
    /// WebKit standby deck; low-priority ones are ignored so they can't thrash it.
    pub fn prewarm_head(&self, video_id: String, high_priority: bool) {
        if self.shared.is_shutdown.load(Ordering::Acquire) || !high_priority {
            return;
        }
        let trimmed = video_id.trim();
        if trimmed.is_empty() || !self.shared.is_webkit_preferred() {
            return;
        }
        self.shared.prebuffer_webkit_video(trimmed);
    }

    pub fn shutdown(&self) {
        self.shared.is_shutdown.store(true, Ordering::Release);
        let (old_output, old_warm) = {
            let mut state = lock_unpoison(&self.shared.state);
            state.is_shutdown = true;
            if let Some(queue) = state.active_spotify_queue.take() {
                queue.close();
            }
            self.shared.generation.fetch_add(1, Ordering::AcqRel);
            let old_output = state.detach_output();
            let old_warm = state.warm_output.take();
            state.track_id = None;
            state.provider = MusicProvider::default();
            state.is_webkit_active = false;
            state.webkit_seek_settle_until = None;
            state.status = PlaybackStatus::Stopped;
            state.desired_playing = false;
            state.base_secs = 0.0;
            state.heard_offset_frames = 0;
            state.sample_rate = 0;
            state.output_channels = 0;
            state.fallback_position_secs = 0.0;
            state.duration_secs = 0.0;
            state.codec = None;
            state.bitrate_kbps = None;
            state.error = None;
            state.pending_seek = None;
            state.ended_track_id = None;
            state.pending_route_pause_notice = None;
            (old_output, old_warm)
        };

        *lock_unpoison(&self.shared.pending_synced_cookies) = None;
        let old_webkit = lock_unpoison(&self.shared.webkit_player).take();
        if let Some(player) = old_webkit {
            player.shutdown();
        }
        let old_monitor = lock_unpoison(&self.shared.route_monitor).take();
        drop(old_monitor);
        let old_watcher = lock_unpoison(&self.shared.output_watcher).take();
        drop(old_watcher);

        self.shared.control_cv.notify_all();

        release_audio_output(old_output);
        release_warm_output(old_warm);

        self.shared.routing_arbiter.shutdown();
    }

    pub fn set_waker(&self, waker: Waker) {
        let output = {
            let mut state = lock_unpoison(&self.shared.state);
            state.waker = Some(waker.clone());
            state.output.clone()
        };
        if let Some(out) = output {
            out.set_waker(waker);
        }
    }

    pub fn play_track_for_provider(
        &self,
        track_id: String,
        provider: MusicProvider,
        known_duration: Option<f64>,
    ) {
        let trimmed = track_id.trim().to_string();
        if trimmed.is_empty() || self.shared.is_shutdown.load(Ordering::Acquire) {
            return;
        }

        let use_webkit = provider == MusicProvider::YouTubeMusic;
        let webkit_unavailable =
            use_webkit && !self.shared.should_use_webkit_for_youtube();

        let (generation, old_output, old_warm, volume, is_muted, waker) = {
            let mut state = lock_unpoison(&self.shared.state);
            if state.is_shutdown {
                return;
            }
            if let Some(queue) = state.active_spotify_queue.take() {
                queue.close();
            }
            let generation = self.shared.generation.fetch_add(1, Ordering::AcqRel) + 1;
            let old_output = state.detach_output();
            let old_warm = if use_webkit {
                state.warm_output.take()
            } else {
                None
            };
            state.track_id = Some(trimmed.clone());
            state.provider = provider;
            state.is_webkit_active = use_webkit && !webkit_unavailable;
            state.webkit_seek_settle_until = None;
            state.status = if webkit_unavailable {
                PlaybackStatus::Error
            } else {
                PlaybackStatus::Buffering
            };
            state.desired_playing = !webkit_unavailable;
            state.base_secs = 0.0;
            state.heard_offset_frames = 0;
            state.sample_rate = 0;
            state.output_channels = 0;
            state.fallback_position_secs = 0.0;
            state.duration_secs = known_duration
                .filter(|d| d.is_finite() && *d > 0.0)
                .unwrap_or(0.0);
            state.codec = if use_webkit {
                Some("WebKit".to_string())
            } else {
                None
            };
            state.bitrate_kbps = None;
            state.error = webkit_unavailable.then(|| YOUTUBE_UNSUPPORTED.to_string());
            state.pending_seek = None;
            state.ended_track_id = None;
            state.pending_route_pause_notice = None;
            (
                generation,
                old_output,
                old_warm,
                state.volume,
                state.is_muted,
                state.waker.clone(),
            )
        };

        self.shared.routing_arbiter.cancel_pending_leave();
        self.shared.clear_speaker_fallback();
        self.shared.control_cv.notify_all();

        release_audio_output(old_output);
        release_warm_output(old_warm);

        if let Some(w) = waker {
            w();
        }

        if webkit_unavailable {
            return;
        }

        if use_webkit {
            match self.shared.ensure_webkit_player() {
                Ok(player) => {
                    self.shared.seed_webkit_cookies_if_needed(&player, false);
                    let eq = self.shared.eq.get().normalized();
                    if self.shared.is_current(generation) {
                        player.load_and_play(generation, &trimmed, volume, is_muted, &eq);
                    }
                }
                Err(err) => {
                    let waker = {
                        let mut state = lock_unpoison(&self.shared.state);
                        if self.shared.is_current(generation) {
                            state.is_webkit_active = false;
                            state.status = PlaybackStatus::Error;
                            state.desired_playing = false;
                            state.error = Some(err);
                            state.waker.clone()
                        } else {
                            None
                        }
                    };
                    if let Some(w) = waker {
                        w();
                    }
                }
            }
            return;
        }

        if let Some(player) = self.shared.webkit_player_handle() {
            player.stop();
        }

        let shared = Arc::clone(&self.shared);
        let spawn_res = thread::Builder::new()
            .name(format!("audio-play-{generation}"))
            .spawn(move || playback_worker(shared, generation, trimmed, provider));

        if let Err(err) = spawn_res {
            let (is_current_gen, old_warm, waker) = {
                let mut state = lock_unpoison(&self.shared.state);
                let is_current_gen = self.shared.generation.load(Ordering::Acquire) == generation;
                let old_warm = if is_current_gen {
                    state.status = PlaybackStatus::Error;
                    state.desired_playing = false;
                    state.error = Some(format!("failed to spawn playback thread: {err}"));
                    state.warm_output.take()
                } else {
                    None
                };
                (is_current_gen, old_warm, state.waker.clone())
            };
            release_warm_output(old_warm);
            if is_current_gen && self.shared.is_current(generation) {
                self.shared.routing_arbiter.leave_now();
            }
            if let Some(w) = waker {
                w();
            }
        }
    }

    pub fn prefetch_for_provider(&self, track_id: String, provider: MusicProvider) {
        match provider {
            MusicProvider::YouTubeMusic => self.prefetch(track_id),
            MusicProvider::Spotify => {}
        }
    }

    /// Next-in-queue hint: prebuffers the track in the WebKit standby deck.
    pub fn prefetch(&self, video_id: String) {
        if self.shared.is_shutdown.load(Ordering::Acquire) || !self.shared.is_webkit_preferred() {
            return;
        }
        let trimmed = video_id.trim();
        if !trimmed.is_empty() {
            self.shared.prebuffer_webkit_video(trimmed);
        }
    }

    pub fn toggle_play_pause(&self) {
        let action = {
            let state = lock_unpoison(&self.shared.state);
            match state.status {
                PlaybackStatus::Playing => ToggleAction::Pause,
                PlaybackStatus::Paused | PlaybackStatus::Ended => ToggleAction::Play,
                PlaybackStatus::Buffering => {
                    if state.desired_playing {
                        ToggleAction::Pause
                    } else {
                        ToggleAction::Play
                    }
                }
                PlaybackStatus::Stopped | PlaybackStatus::Error => ToggleAction::None,
            }
        };

        match action {
            ToggleAction::Play => self.play(),
            ToggleAction::Pause => self.pause(),
            ToggleAction::None => {}
        }
    }

    pub fn play(&self) {
        let (webkit_action, waker) = {
            let mut state = lock_unpoison(&self.shared.state);
            if state.track_id.is_none()
                || matches!(state.status, PlaybackStatus::Stopped | PlaybackStatus::Error)
            {
                return;
            }

            state.pending_route_pause_notice = None;
            let is_webkit = state.is_webkit_active;
            let was_ended = state.status == PlaybackStatus::Ended;
            let mut webkit_action = WebKitPlayAction::None;

            if is_webkit {
                state.desired_playing = true;
                if was_ended {
                    let generation = self.shared.generation.fetch_add(1, Ordering::AcqRel) + 1;
                    state.pending_seek = None;
                    state.base_secs = 0.0;
                    state.fallback_position_secs = 0.0;
                    state.heard_offset_frames = 0;
                    state.ended_track_id = None;
                    state.webkit_seek_settle_until = None;
                    state.status = PlaybackStatus::Buffering;
                    if let Some(track_id) = state.track_id.clone() {
                        webkit_action = WebKitPlayAction::Reload {
                            generation,
                            track_id,
                            volume: state.volume,
                            is_muted: state.is_muted,
                        };
                    }
                } else {
                    state.status = PlaybackStatus::Playing;
                    webkit_action = WebKitPlayAction::Resume;
                }
            } else if was_ended {
                state.desired_playing = true;
                state.seek_seq = state.seek_seq.wrapping_add(1);
                let seq = state.seek_seq;
                state.pending_seek = Some((0.0, seq));
                state.base_secs = 0.0;
                state.fallback_position_secs = 0.0;
                state.heard_offset_frames = 0;
                state.status = PlaybackStatus::Playing;
                state.ended_track_id = None;
            } else {
                state.desired_playing = true;
                if let Some(ref output) = state.output {
                    output.play();
                    state.status = PlaybackStatus::Playing;
                } else if state.sample_rate > 0 {
                    state.status = PlaybackStatus::Playing;
                } else {
                    state.status = PlaybackStatus::Buffering;
                }
            }
            (webkit_action, state.waker.clone())
        };

        match webkit_action {
            WebKitPlayAction::None => {}
            WebKitPlayAction::Resume => {
                if let Some(player) = self.shared.webkit_player_handle() {
                    player.play();
                }
            }
            WebKitPlayAction::Reload {
                generation,
                track_id,
                volume,
                is_muted,
            } => {
                if let Some(player) = self.shared.webkit_player_handle()
                    && self.shared.is_current(generation)
                {
                    let eq = self.shared.eq.get().normalized();
                    player.load_and_play(generation, &track_id, volume, is_muted, &eq);
                }
            }
        }

        self.shared.routing_arbiter.cancel_pending_leave();
        self.shared.clear_speaker_fallback();
        self.shared.control_cv.notify_all();
        if let Some(w) = waker {
            w();
        }
    }

    pub fn pause(&self) {
        self.shared.pause_with_notice(None);
    }

    pub fn stop(&self) {
        let (old_output, old_warm, waker) = {
            let mut state = lock_unpoison(&self.shared.state);
            if let Some(queue) = state.active_spotify_queue.take() {
                queue.close();
            }
            self.shared.generation.fetch_add(1, Ordering::AcqRel);
            let old_output = state.detach_output();
            let old_warm = state.warm_output.take();
            state.track_id = None;
            state.provider = MusicProvider::default();
            state.is_webkit_active = false;
            state.webkit_seek_settle_until = None;
            state.status = PlaybackStatus::Stopped;
            state.desired_playing = false;
            state.base_secs = 0.0;
            state.heard_offset_frames = 0;
            state.sample_rate = 0;
            state.output_channels = 0;
            state.fallback_position_secs = 0.0;
            state.duration_secs = 0.0;
            state.codec = None;
            state.bitrate_kbps = None;
            state.error = None;
            state.pending_seek = None;
            state.ended_track_id = None;
            state.pending_route_pause_notice = None;
            (old_output, old_warm, state.waker.clone())
        };

        if let Some(player) = self.shared.webkit_player_handle() {
            player.stop();
        }
        self.shared.control_cv.notify_all();

        release_audio_output(old_output);
        release_warm_output(old_warm);
        self.shared.routing_arbiter.leave_now();

        if let Some(w) = waker {
            w();
        }
    }

    pub fn seek(&self, seconds: f64) {
        if !seconds.is_finite() {
            return;
        }

        let (is_webkit, target, waker) = {
            let mut state = lock_unpoison(&self.shared.state);
            if state.track_id.is_none()
                || matches!(state.status, PlaybackStatus::Stopped | PlaybackStatus::Error)
            {
                return;
            }

            let target = if state.duration_secs > 0.0 {
                seconds.clamp(0.0, state.duration_secs)
            } else {
                seconds.max(0.0)
            };

            let is_webkit = state.is_webkit_active;

            if is_webkit {
                state.pending_seek = None;
                state.base_secs = target;
                state.fallback_position_secs = target;
                state.webkit_seek_settle_until =
                    Some((target, Instant::now() + Duration::from_millis(450)));
            } else {
                state.seek_seq = state.seek_seq.wrapping_add(1);
                let seq = state.seek_seq;
                state.pending_seek = Some((target, seq));
                state.fallback_position_secs = target;
            }
            if state.status == PlaybackStatus::Ended {
                state.ended_track_id = None;
                state.status = if state.desired_playing {
                    PlaybackStatus::Playing
                } else {
                    PlaybackStatus::Paused
                };
            }
            (is_webkit, target, state.waker.clone())
        };

        if is_webkit
            && let Some(player) = self.shared.webkit_player_handle()
        {
            player.seek(target);
        }

        self.shared.control_cv.notify_all();
        if let Some(w) = waker {
            w();
        }
    }

    pub fn set_volume(&self, volume: f32) {
        if !volume.is_finite() {
            return;
        }
        let clamped = volume.clamp(0.0, 1.0);
        let waker = {
            let mut state = lock_unpoison(&self.shared.state);
            state.volume = clamped;
            if let Some(ref output) = state.output {
                output.set_volume(clamped);
            }
            state.waker.clone()
        };
        if let Some(player) = self.shared.webkit_player_handle() {
            player.set_volume(clamped);
        }
        if let Some(w) = waker {
            w();
        }
    }

    pub fn set_muted(&self, muted: bool) {
        let waker = {
            let mut state = lock_unpoison(&self.shared.state);
            state.is_muted = muted;
            if let Some(ref output) = state.output {
                output.set_muted(muted);
            }
            state.waker.clone()
        };
        if let Some(player) = self.shared.webkit_player_handle() {
            player.set_muted(muted);
        }
        if let Some(w) = waker {
            w();
        }
    }

    pub fn snapshot(&self) -> PlaybackSnapshot {
        let state = lock_unpoison(&self.shared.state);
        PlaybackSnapshot {
            track_id: state.track_id.clone(),
            provider: state.provider,
            status: state.status,
            position_secs: state.compute_position_secs(),
            duration_secs: state.duration_secs,
            volume: state.volume,
            is_muted: state.is_muted,
            error: state.error.clone(),
            codec: state.codec.clone(),
            bitrate_kbps: state.bitrate_kbps,
        }
    }

    pub fn take_track_ended(&self) -> Option<String> {
        let mut state = lock_unpoison(&self.shared.state);
        state.ended_track_id.take()
    }

    pub fn set_eq(&self, settings: eq::EqSettings) {
        let normalized = settings.normalized();
        self.shared.eq.set(settings);
        if let Some(player) = self.shared.webkit_player_handle() {
            player.set_eq(&normalized);
        }
    }

}

enum ToggleAction {
    Play,
    Pause,
    None,
}

enum WebKitPlayAction {
    None,
    Resume,
    Reload {
        generation: u64,
        track_id: String,
        volume: f32,
        is_muted: bool,
    },
}

struct WarmAudioOutput {
    output: AudioOutput,
    sample_rate: u32,
    channels: u16,
    is_airplay_default: bool,
}

struct EngineShared {
    generation: AtomicU64,
    is_shutdown: AtomicBool,
    state: Mutex<EngineState>,
    control_cv: Condvar,
    audio_quality: Mutex<AudioQuality>,
    eq: eq::EqHandle,
    route_monitor: Mutex<Option<Arc<route_monitor::AudioRouteMonitor>>>,
    routing_arbiter: routing_arbiter::RoutingArbiterController,
    spotify_client: Mutex<Option<crate::spotify::SpotifyClient>>,
    output_watcher: Mutex<Option<OutputWatcher>>,
    explicit_route_change_at: Mutex<Option<Instant>>,
    /// Set after the user picks a non-AirPods output in Muzak: AirPods
    /// arbitration stays off. Holds the AirPods UIDs connected at the time, so
    /// a pair that connects afterwards re-enables automatic switching.
    arbitration_suppressed_with: Mutex<Option<HashSet<String>>>,
    allow_webkit: AtomicBool,
    youtube_cookie: Mutex<Option<String>>,
    last_seeded_webkit_cookie: Mutex<Option<String>>,
    pending_synced_cookies: Mutex<Option<WebKitSyncedCookies>>,
    webkit_player: Mutex<Option<Arc<WebKitYtmPlayer>>>,
    #[cfg(test)]
    webkit_prebuffer_requests: Mutex<Vec<String>>,
}

impl EngineShared {
    pub(super) fn audio_quality(&self) -> AudioQuality {
        *lock_unpoison(&self.audio_quality)
    }

    fn webkit_player_handle(&self) -> Option<Arc<WebKitYtmPlayer>> {
        lock_unpoison(&self.webkit_player).clone()
    }

    fn is_webkit_preferred(&self) -> bool {
        cfg!(target_os = "macos")
    }

    fn is_arbitration_suppressed(&self) -> bool {
        lock_unpoison(&self.arbitration_suppressed_with).is_some()
    }

    /// Called when CoreAudio's device list or default changes. AirPods that
    /// disconnected are forgotten; AirPods that are newly connected end the
    /// suppression so automatic switching works for a fresh connection.
    fn refresh_arbitration_suppression(&self) {
        if !self.is_arbitration_suppressed() {
            return;
        }
        let devices = lock_unpoison(&self.output_watcher)
            .as_ref()
            .map(|w| w.snapshot().devices)
            .unwrap_or_default();
        update_arbitration_suppression(
            &mut lock_unpoison(&self.arbitration_suppressed_with),
            &airpods_uids(&devices),
        );
    }

    /// True shortly after the user picked an output in Muzak.
    fn is_explicit_route_change(&self) -> bool {
        lock_unpoison(&self.explicit_route_change_at)
            .is_some_and(|at| at.elapsed() < EXPLICIT_ROUTE_CHANGE_WINDOW)
    }

    fn should_use_webkit_for_youtube(&self) -> bool {
        self.is_webkit_preferred()
            && self.allow_webkit.load(Ordering::Acquire)
            && !self.is_shutdown.load(Ordering::Acquire)
    }

    fn prebuffer_webkit_video(self: &Arc<Self>, video_id: &str) {
        let trimmed = video_id.trim();
        if trimmed.is_empty() || self.is_shutdown.load(Ordering::Acquire) {
            return;
        }
        #[cfg(test)]
        {
            lock_unpoison(&self.webkit_prebuffer_requests).push(trimmed.to_string());
        }
        if self.should_use_webkit_for_youtube()
            && let Ok(player) = self.ensure_webkit_player()
        {
            self.seed_webkit_cookies_if_needed(&player, false);
            player.prebuffer(trimmed);
        }
    }

    fn ensure_webkit_player(self: &Arc<Self>) -> Result<Arc<WebKitYtmPlayer>, String> {
        if self.is_shutdown.load(Ordering::Acquire) {
            return Err("Audio engine is shut down".to_string());
        }
        if let Some(existing) = self.webkit_player_handle() {
            return Ok(existing);
        }
        let weak_shared = Arc::downgrade(self);
        let new_player = WebKitYtmPlayer::new(move |ev| {
            if let Some(shared) = weak_shared.upgrade() {
                shared.handle_webkit_bridge_event(ev);
            }
        })?;
        let mut slot = lock_unpoison(&self.webkit_player);
        if self.is_shutdown.load(Ordering::Acquire) {
            drop(slot);
            new_player.shutdown();
            return Err("Audio engine is shut down".to_string());
        }
        if let Some(existing) = slot.as_ref() {
            let winner = Arc::clone(existing);
            drop(slot);
            new_player.shutdown();
            return Ok(winner);
        }
        let player = Arc::new(new_player);
        *slot = Some(Arc::clone(&player));
        Ok(player)
    }

    fn probe_webkit_cookies_on_startup(&self, player: &WebKitYtmPlayer) {
        let has_cookie = lock_unpoison(&self.youtube_cookie).is_some();
        if has_cookie {
            self.seed_webkit_cookies_if_needed(player, false);
        } else {
            player.seed_cookies("", false);
        }
    }

    fn seed_webkit_cookies_if_needed(&self, player: &WebKitYtmPlayer, force_overwrite: bool) {
        let cookie = lock_unpoison(&self.youtube_cookie).clone();
        let Some(cookie) = cookie else {
            return;
        };
        if !force_overwrite {
            let last = lock_unpoison(&self.last_seeded_webkit_cookie);
            if last.as_deref() == Some(cookie.as_str()) {
                return;
            }
        }
        player.seed_cookies(&cookie, force_overwrite);
        let mut last = lock_unpoison(&self.last_seeded_webkit_cookie);
        *last = Some(cookie);
    }

    fn handle_webkit_bridge_event(&self, event: WebKitBridgeEvent) {
        match event {
            WebKitBridgeEvent::Playback(ev) => self.handle_webkit_event(ev),
            WebKitBridgeEvent::Cookies(mut synced) => {
                if self.is_shutdown.load(Ordering::Acquire) {
                    return;
                }
                {
                    let mut slot = lock_unpoison(&self.pending_synced_cookies);
                    if let Some(existing) = slot.as_ref() {
                        synced.from_login |= existing.from_login;
                    }
                    *slot = Some(synced);
                }
                self.wake_ui();
            }
        }
    }

    fn handle_webkit_event(&self, event: WebKitPlayerEvent) {
        if self.is_shutdown.load(Ordering::Acquire) {
            return;
        }

        if matches!(event.event_type, WebKitEventType::Ended)
            || matches!(event.status, WebKitPlaybackStatus::Ended)
        {
            let (needs_fallback_leave, waker) = {
                let mut state = lock_unpoison(&self.state);
                if !self.is_current(event.generation) || !state.is_webkit_active {
                    return;
                }
                if matches!(
                    state.status,
                    PlaybackStatus::Stopped | PlaybackStatus::Ended | PlaybackStatus::Error
                ) {
                    return;
                }
                if event.duration_secs.is_finite() && event.duration_secs > 0.0 {
                    state.duration_secs = event.duration_secs;
                }
                let ended_track_id = state
                    .track_id
                    .clone()
                    .unwrap_or_else(|| event.video_id.clone());
                state.status = PlaybackStatus::Ended;
                state.desired_playing = false;
                state.pending_seek = None;
                state.webkit_seek_settle_until = None;
                state.fallback_position_secs = if state.duration_secs > 0.0 {
                    state.duration_secs
                } else if event.position_secs.is_finite() && event.position_secs >= 0.0 {
                    event.position_secs
                } else {
                    state.fallback_position_secs
                };
                state.base_secs = state.fallback_position_secs;
                state.ended_track_id = Some(ended_track_id);
                let needs_fallback_leave = self
                    .routing_arbiter
                    .arm_delayed_leave_without_blocking(false);
                (needs_fallback_leave, state.waker.clone())
            };
            if needs_fallback_leave && self.is_current(event.generation) {
                self.routing_arbiter.leave_now();
            }
            if let Some(w) = waker {
                w();
            }
            return;
        }

        if matches!(event.event_type, WebKitEventType::Error)
            || matches!(event.status, WebKitPlaybackStatus::Error)
        {
            let waker = {
                let mut state = lock_unpoison(&self.state);
                if !self.is_current(event.generation) || !state.is_webkit_active {
                    return;
                }
                state.status = PlaybackStatus::Error;
                state.desired_playing = false;
                state.pending_seek = None;
                state.webkit_seek_settle_until = None;
                state.error = event
                    .error
                    .filter(|msg| !msg.trim().is_empty())
                    .or_else(|| Some("WebKit playback error".to_string()));
                state.waker.clone()
            };
            if self.is_current(event.generation) {
                self.routing_arbiter.leave_now();
            }
            if let Some(w) = waker {
                w();
            }
            return;
        }

        let waker = {
            let mut state = lock_unpoison(&self.state);
            if !self.is_current(event.generation) || !state.is_webkit_active {
                return;
            }
            if matches!(
                state.status,
                PlaybackStatus::Stopped | PlaybackStatus::Ended | PlaybackStatus::Error
            ) {
                return;
            }
            if event.duration_secs.is_finite() && event.duration_secs > 0.0 {
                state.duration_secs = event.duration_secs;
            }
            if event.position_secs.is_finite() && event.position_secs >= 0.0 {
                let pos = if state.duration_secs > 0.0 {
                    event.position_secs.min(state.duration_secs)
                } else {
                    event.position_secs
                };
                let skip_stale_seek_pos = if let Some((seek_target, deadline)) =
                    state.webkit_seek_settle_until
                {
                    if Instant::now() < deadline && (pos - seek_target).abs() > 2.0 {
                        true
                    } else {
                        state.webkit_seek_settle_until = None;
                        false
                    }
                } else {
                    false
                };
                if !skip_stale_seek_pos {
                    state.fallback_position_secs = pos;
                    state.base_secs = pos;
                }
            }
            if let Some(codec) = event.codec {
                let trimmed = codec.trim();
                if !trimmed.is_empty() {
                    state.codec = Some(trimmed.to_string());
                }
            }
            if let Some(kbps) = event.bitrate_kbps {
                state.bitrate_kbps = Some(kbps);
            }
            if !state.desired_playing {
                state.status = PlaybackStatus::Paused;
            } else {
                match event.status {
                    WebKitPlaybackStatus::Playing => {
                        state.status = PlaybackStatus::Playing;
                        state.error = None;
                    }
                    WebKitPlaybackStatus::Buffering => {
                        state.status = PlaybackStatus::Buffering;
                    }
                    WebKitPlaybackStatus::Paused
                    | WebKitPlaybackStatus::Ended
                    | WebKitPlaybackStatus::Error => {}
                }
            }
            state.waker.clone()
        };
        if let Some(w) = waker {
            w();
        }
    }

    fn detach_active_output_preserving_position(&self) {
        let (old_output, old_warm) = {
            let mut state = lock_unpoison(&self.state);
            let old_warm = state.warm_output.take();
            let old_out = if state.output.is_some() {
                let pos = state.compute_position_secs();
                state.base_secs = pos;
                state.fallback_position_secs = pos;
                state.heard_offset_frames = 0;
                state.detach_output()
            } else {
                state.output_epoch = state.output_epoch.wrapping_add(1);
                None
            };
            (old_out, old_warm)
        };
        self.control_cv.notify_all();
        release_audio_output(old_output);
        release_warm_output(old_warm);
    }

    fn clear_warm_output(&self) {
        let old_warm = {
            let mut state = lock_unpoison(&self.state);
            state.warm_output.take()
        };
        release_warm_output(old_warm);
    }

    fn is_current(&self, generation: u64) -> bool {
        self.generation.load(Ordering::Acquire) == generation
    }

    fn is_paused(&self, generation: u64) -> bool {
        let state = lock_unpoison(&self.state);
        self.is_current(generation)
            && (!state.desired_playing || state.status == PlaybackStatus::Paused)
    }

    fn is_output_stale(&self, generation: u64, local_epoch: u64) -> bool {
        let state = lock_unpoison(&self.state);
        !self.is_current(generation) || state.output_epoch != local_epoch
    }

    fn poll_route_monitor_now(&self) {
        let monitor = lock_unpoison(&self.route_monitor).clone();
        if let Some(m) = monitor {
            let _ = m.poll_route_now();
        }
    }

    fn clear_speaker_fallback(&self) {
        let monitor = lock_unpoison(&self.route_monitor).clone();
        if let Some(m) = monitor {
            m.clear_speaker_fallback();
        }
    }

    fn pause_for_route_change(&self, previous_device: &str) {
        self.pause_with_notice_inner(
            Some(route_monitor::format_route_pause_toast(previous_device)),
            true,
        );
    }

    fn pause_with_notice(&self, notice: Option<String>) {
        let leave_immediately = notice.is_some();
        self.pause_with_notice_inner(notice, leave_immediately);
    }

    fn pause_with_notice_inner(&self, notice: Option<String>, leave_immediately: bool) {
        let (is_webkit, old_output, old_warm, waker) = {
            let mut state = lock_unpoison(&self.state);
            if matches!(
                state.status,
                PlaybackStatus::Stopped | PlaybackStatus::Ended | PlaybackStatus::Error
            ) {
                drop(state);
                if leave_immediately {
                    self.routing_arbiter.leave_now();
                }
                return;
            }

            let was_paused = state.status == PlaybackStatus::Paused && !state.desired_playing;
            let current_pos = state.compute_position_secs();
            state.desired_playing = false;
            state.status = PlaybackStatus::Paused;
            state.base_secs = current_pos;
            state.fallback_position_secs = current_pos;
            state.heard_offset_frames = 0;
            if !was_paused
                && let Some(msg) = notice
            {
                state.pending_route_pause_notice = Some(msg);
            }
            let is_webkit = state.is_webkit_active;
            let old_output = state.detach_output();
            let old_warm = state.warm_output.take();
            (is_webkit, old_output, old_warm, state.waker.clone())
        };

        if is_webkit
            && let Some(player) = self.webkit_player_handle()
        {
            player.pause();
        }
        self.control_cv.notify_all();
        release_audio_output(old_output);
        release_warm_output(old_warm);
        if leave_immediately {
            self.routing_arbiter.leave_now();
        } else {
            self.routing_arbiter.schedule_delayed_leave(true);
        }
        if let Some(w) = waker {
            w();
        }
    }

    fn check_speaker_fallback(&self, window: Duration) -> Option<String> {
        let monitor = lock_unpoison(&self.route_monitor).clone();
        monitor.and_then(|m| m.take_recent_speaker_fallback(window))
    }

    fn check_route_after_device_change(&self) -> bool {
        let is_actively_playing = {
            let state = lock_unpoison(&self.state);
            state.desired_playing
                && matches!(
                    state.status,
                    PlaybackStatus::Playing | PlaybackStatus::Buffering
                )
        };
        if !is_actively_playing || self.is_explicit_route_change() {
            return false;
        }
        if let Some(prev_device) = self.check_speaker_fallback(ROUTE_CHANGE_FALLBACK_WINDOW) {
            self.pause_for_route_change(&prev_device);
            return true;
        }
        false
    }

    fn wake_ui(&self) {
        let waker = {
            let state = lock_unpoison(&self.state);
            state.waker.clone()
        };
        if let Some(w) = waker {
            w();
        }
    }

    fn wait_control(&self, timeout: Duration) {
        let guard = lock_unpoison(&self.state);
        let _ = self
            .control_cv
            .wait_timeout(guard, timeout)
            .unwrap_or_else(PoisonError::into_inner);
    }

    fn wait_while_paused(&self, generation: u64) -> bool {
        let mut state = lock_unpoison(&self.state);
        if state.desired_playing && state.status != PlaybackStatus::Paused {
            return false;
        }
        while self.is_current(generation)
            && state.pending_seek.is_none()
            && (!state.desired_playing || state.status == PlaybackStatus::Paused)
        {
            state = self
                .control_cv
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
        true
    }
}

struct EngineState {
    is_shutdown: bool,
    waker: Option<Waker>,
    track_id: Option<String>,
    provider: MusicProvider,
    is_webkit_active: bool,
    webkit_seek_settle_until: Option<(f64, Instant)>,
    status: PlaybackStatus,
    desired_playing: bool,
    base_secs: f64,
    heard_offset_frames: u64,
    sample_rate: u32,
    output_channels: u16,
    fallback_position_secs: f64,
    duration_secs: f64,
    codec: Option<String>,
    bitrate_kbps: Option<u32>,
    volume: f32,
    is_muted: bool,
    error: Option<String>,
    output: Option<ActiveAudioOutput>,
    output_epoch: u64,
    warm_output: Option<WarmAudioOutput>,
    active_spotify_queue: Option<Arc<spotify_sink::SpotifyPcmQueue>>,
    pending_seek: Option<(f64, u64)>,
    seek_seq: u64,
    ended_track_id: Option<String>,
    pending_route_pause_notice: Option<String>,
}

impl EngineState {
    fn new() -> Self {
        Self {
            is_shutdown: false,
            waker: None,
            track_id: None,
            provider: MusicProvider::default(),
            is_webkit_active: false,
            webkit_seek_settle_until: None,
            status: PlaybackStatus::Stopped,
            desired_playing: false,
            base_secs: 0.0,
            heard_offset_frames: 0,
            sample_rate: 0,
            output_channels: 0,
            fallback_position_secs: 0.0,
            duration_secs: 0.0,
            codec: None,
            bitrate_kbps: None,
            volume: DEFAULT_VOLUME,
            is_muted: false,
            error: None,
            output: None,
            output_epoch: 0,
            warm_output: None,
            active_spotify_queue: None,
            pending_seek: None,
            seek_seq: 0,
            ended_track_id: None,
            pending_route_pause_notice: None,
        }
    }

    fn detach_output(&mut self) -> Option<ActiveAudioOutput> {
        self.output_epoch = self.output_epoch.wrapping_add(1);
        self.output.take()
    }

    fn compute_position_secs(&self) -> f64 {
        if let Some((target, _)) = self.pending_seek {
            return target;
        }
        match self.status {
            PlaybackStatus::Stopped | PlaybackStatus::Error => 0.0,
            PlaybackStatus::Ended => {
                if self.duration_secs > 0.0 {
                    self.duration_secs
                } else {
                    self.fallback_position_secs
                }
            }
            PlaybackStatus::Buffering | PlaybackStatus::Playing | PlaybackStatus::Paused => {
                if let Some(ref output) = self.output
                    && self.sample_rate > 0
                {
                    let heard = output.heard_frames();
                    let delta_frames = heard.saturating_sub(self.heard_offset_frames);
                    let delta_secs = delta_frames as f64 / f64::from(self.sample_rate);
                    let pos = (self.base_secs + delta_secs).max(0.0);
                    if self.duration_secs > 0.0 {
                        pos.min(self.duration_secs)
                    } else {
                        pos
                    }
                } else {
                    self.fallback_position_secs
                }
            }
        }
    }
}

fn release_audio_output(output: Option<ActiveAudioOutput>) {
    if let Some(output) = output {
        output.pause();
        output.flush();
        drop(output);
    }
}

fn release_warm_output(warm: Option<WarmAudioOutput>) {
    if let Some(warm) = warm {
        warm.output.pause();
        warm.output.flush();
        drop(warm);
    }
}

fn playback_worker(
    shared: Arc<EngineShared>,
    generation: u64,
    track_id: String,
    provider: MusicProvider,
) {
    let result = match provider {
        MusicProvider::YouTubeMusic => Err(YOUTUBE_UNSUPPORTED.to_string()),
        MusicProvider::Spotify => {
            spotify_sink::run_spotify_playback_session(&shared, generation, &track_id)
        }
    };
    if let Err(err) = result {
        if !shared.is_current(generation) {
            return;
        }
        let (old_output, old_warm, waker) = {
            let mut state = lock_unpoison(&shared.state);
            if !shared.is_current(generation) {
                return;
            }
            if let Some(queue) = state.active_spotify_queue.take() {
                queue.close();
            }
            let old_output = state.detach_output();
            let old_warm = state.warm_output.take();
            state.status = PlaybackStatus::Error;
            state.desired_playing = false;
            state.error = Some(err);
            (old_output, old_warm, state.waker.clone())
        };
        release_audio_output(old_output);
        release_warm_output(old_warm);
        if shared.is_current(generation) {
            shared.routing_arbiter.leave_now();
        }
        if let Some(w) = waker {
            w();
        }
    }
}

fn finish_session_output(
    shared: &EngineShared,
    generation: u64,
    output: Option<ActiveAudioOutput>,
    local_output_epoch: u64,
    output_rate: u32,
    output_channels: u16,
) {
    if let Some(out) = output {
        out.pause();
        out.flush();
        let can_recycle = output_rate > 0
            && output_channels > 0
            && !matches!(out.state(), AudioOutputState::DeviceLost(_));
        let mut drop_out = Some(out);
        let mut stale_state_output = None;
        {
            let mut state = lock_unpoison(&shared.state);
            if shared.is_current(generation) && state.output_epoch == local_output_epoch {
                stale_state_output = state.detach_output();
            }
            if can_recycle
                && !state.is_shutdown
                && state.desired_playing
                && state.status == PlaybackStatus::Buffering
                && state.output.is_none()
                && state.warm_output.is_none()
                && let Some((recycled, is_airplay_default)) =
                    drop_out.take().and_then(ActiveAudioOutput::into_reusable_rune)
            {
                state.warm_output = Some(WarmAudioOutput {
                    output: recycled,
                    sample_rate: output_rate,
                    channels: output_channels,
                    is_airplay_default,
                });
            }
        }
        drop(stale_state_output);
        drop(drop_out);
    }
}

fn handle_detached_output(
    shared: &EngineShared,
    generation: u64,
    output: &mut Option<ActiveAudioOutput>,
    resume_seek_secs: &mut Option<f64>,
) -> bool {
    release_audio_output(output.take());
    if !shared.is_current(generation) {
        return false;
    }
    let resume_secs = {
        let state = lock_unpoison(&shared.state);
        if !shared.is_current(generation) {
            return false;
        }
        state.compute_position_secs()
    };
    if resume_seek_secs.is_none() {
        *resume_seek_secs = Some(resume_secs);
    }
    if shared.is_paused(generation) {
        return park_while_paused(shared, generation, output, resume_seek_secs, true);
    }
    shared.is_current(generation)
}

fn park_while_paused(
    shared: &EngineShared,
    generation: u64,
    output: &mut Option<ActiveAudioOutput>,
    resume_seek_secs: &mut Option<f64>,
    force_resume_seek: bool,
) -> bool {
    let (resume_pos, had_output, old_state_output, old_warm) = {
        let mut state = lock_unpoison(&shared.state);
        if !shared.is_current(generation) {
            drop(state);
            release_audio_output(output.take());
            return false;
        }
        let pos = state.compute_position_secs();
        let had_output = force_resume_seek || output.is_some() || state.output.is_some();
        let old_state_output = state.detach_output();
        let old_warm = state.warm_output.take();
        state.base_secs = pos;
        state.fallback_position_secs = pos;
        state.heard_offset_frames = 0;
        (pos, had_output, old_state_output, old_warm)
    };

    release_audio_output(output.take());
    release_audio_output(old_state_output);
    release_warm_output(old_warm);

    if had_output && resume_seek_secs.is_none() {
        *resume_seek_secs = Some(resume_pos);
    }

    shared.wait_while_paused(generation);
    shared.is_current(generation)
}

fn peek_pending_seek(shared: &EngineShared) -> Option<(f64, u64)> {
    let state = lock_unpoison(&shared.state);
    state.pending_seek
}

fn take_pending_seek(shared: &EngineShared) -> Option<(f64, u64)> {
    let mut state = lock_unpoison(&shared.state);
    state.pending_seek.take()
}

enum OpenOutputResult {
    Opened(ActiveAudioOutput, u64),
    Paused,
    Cancelled,
}

fn open_and_attach_output(
    shared: &EngineShared,
    generation: u64,
    sample_rate: u32,
    channels: u16,
    base_secs: f64,
) -> Result<OpenOutputResult, String> {
    const MAX_ROUTE_OPEN_ATTEMPTS: usize = 3;
    for attempt in 0..MAX_ROUTE_OPEN_ATTEMPTS {
        if !shared.is_current(generation) {
            return Ok(OpenOutputResult::Cancelled);
        }
        if shared.is_paused(generation) {
            return Ok(OpenOutputResult::Paused);
        }

        let mut default_is_airplay = route_monitor::is_default_output_airplay();
        if shared.is_arbitration_suppressed() {
            // The user picked a non-AirPods output in Muzak; don't pull the
            // route back to AirPods.
        } else if !default_is_airplay {
            if let Some(arb_result) = shared
                .routing_arbiter
                .begin_playback_if_needed(routing_arbiter::DEFAULT_ARBITRATION_TIMEOUT)
            {
                if !shared.is_current(generation) {
                    return Ok(OpenOutputResult::Cancelled);
                }
                if shared.is_paused(generation) {
                    return Ok(OpenOutputResult::Paused);
                }
                if matches!(
                    arb_result,
                    routing_arbiter::ArbitrationResult::Completed {
                        default_device_changed: true
                    }
                ) {
                    shared.poll_route_monitor_now();
                    shared.clear_speaker_fallback();
                    shared.clear_warm_output();
                }
                default_is_airplay = route_monitor::is_default_output_airplay();
                if default_is_airplay {
                    shared.routing_arbiter.leave_now();
                }
            }
        } else {
            shared.routing_arbiter.leave_now();
        }

        // AVSampleBufferAudioRenderer (spatial audio) for local devices; Rune's
        // CoreAudio output for an AirPlay default chosen in Control Center.
        let use_spatial_mac = cfg!(target_os = "macos") && !default_is_airplay;
        let (open_epoch, reusable, discard_warm, volume, is_muted, waker) = {
            let mut state = lock_unpoison(&shared.state);
            if !shared.is_current(generation) {
                return Ok(OpenOutputResult::Cancelled);
            }
            if !state.desired_playing || state.status == PlaybackStatus::Paused {
                return Ok(OpenOutputResult::Paused);
            }
            let mut reusable = None;
            let mut discard_warm = None;
            if let Some(warm) = state.warm_output.take() {
                if !use_spatial_mac
                    && warm.sample_rate == sample_rate
                    && warm.channels == channels
                    && warm.is_airplay_default == default_is_airplay
                    && !matches!(warm.output.state(), AudioOutputState::DeviceLost(_))
                {
                    reusable = Some(warm.output);
                } else {
                    discard_warm = Some(warm);
                }
            }
            (
                state.output_epoch,
                reusable,
                discard_warm,
                state.volume,
                state.is_muted,
                state.waker.clone(),
            )
        };

        release_warm_output(discard_warm);

        #[cfg(target_os = "macos")]
        let spatial_output = if use_spatial_mac {
            SpatialMacAudioOutput::open(sample_rate, channels, None, volume, is_muted)
                .ok()
                .map(|spatial| ActiveAudioOutput::from_spatial_mac(spatial, volume))
        } else {
            None
        };
        #[cfg(not(target_os = "macos"))]
        let spatial_output: Option<ActiveAudioOutput> = None;

        let output = if let Some(out) = spatial_output {
            out
        } else {
            let rune_out = if let Some(warm_out) = reusable {
                warm_out.flush();
                let _ = warm_out.take_events();
                warm_out
            } else {
                let mut spec = AudioOutputSpec::new(SampleFormat::F32, sample_rate, channels)
                    .buffer_duration(AUDIO_BUFFER_DURATION)
                    .volume(volume.clamp(0.0, 1.0))
                    .muted(is_muted)
                    .app_name(crate::app_env::window_title())
                    .stream_name("Audio Playback");
                if let Some(w) = waker.clone() {
                    spec = spec.waker(w);
                }
                AudioOutput::open(spec).map_err(|e| format!("failed to open audio output: {e}"))?
            };
            ActiveAudioOutput::from_rune(rune_out, default_is_airplay, volume)
        };

        let (attached_epoch, stale_route, wake_now) = {
            let mut state = lock_unpoison(&shared.state);
            if !shared.is_current(generation) {
                drop(state);
                release_audio_output(Some(output));
                return Ok(OpenOutputResult::Cancelled);
            }

            if attempt + 1 < MAX_ROUTE_OPEN_ATTEMPTS && state.output_epoch != open_epoch {
                (None, true, None)
            } else {
                state.sample_rate = sample_rate;
                state.output_channels = channels;

                if !state.desired_playing || state.status == PlaybackStatus::Paused {
                    state.base_secs = base_secs;
                    state.fallback_position_secs = base_secs;
                    state.heard_offset_frames = 0;
                    state.status = PlaybackStatus::Paused;
                    (None, false, state.waker.clone())
                } else {
                    output.set_volume(state.volume);
                    output.set_muted(state.is_muted);
                    state.base_secs = base_secs;
                    state.fallback_position_secs = base_secs;
                    state.heard_offset_frames = output.heard_frames();
                    state.output_epoch = state.output_epoch.wrapping_add(1);
                    let epoch = state.output_epoch;
                    state.output = Some(output.clone());
                    output.play();
                    state.status = PlaybackStatus::Playing;
                    (Some(epoch), false, state.waker.clone())
                }
            }
        };

        if stale_route {
            release_audio_output(Some(output));
            continue;
        }

        let Some(epoch) = attached_epoch else {
            release_audio_output(Some(output));
            if let Some(w) = wake_now {
                w();
            }
            return Ok(OpenOutputResult::Paused);
        };

        if let Some(w) = wake_now {
            output.set_waker(w.clone());
            w();
        }
        return Ok(OpenOutputResult::Opened(output, epoch));
    }

    unreachable!("open_and_attach_output loop always returns before exhausting attempts")
}

enum OutputEventOutcome {
    None,
    Paused,
    DeviceLost,
}

fn inspect_output_events(shared: &EngineShared, output: &ActiveAudioOutput) -> OutputEventOutcome {
    let mut saw_device_changed = false;
    for event in output.take_events() {
        match event {
            AudioEvent::DeviceLost(_) => return OutputEventOutcome::DeviceLost,
            AudioEvent::DeviceChanged { .. } => {
                saw_device_changed = true;
            }
            _ => {}
        }
    }
    if saw_device_changed && shared.check_route_after_device_change() {
        return OutputEventOutcome::Paused;
    }
    OutputEventOutcome::None
}

enum PushResult {
    Pushed,
    SeekRequested,
    Paused,
    OutputDetached,
    DeviceLost,
    Cancelled,
}

#[allow(clippy::too_many_arguments)]
fn push_pcm_with_backpressure(
    shared: &EngineShared,
    generation: u64,
    output: &ActiveAudioOutput,
    local_output_epoch: u64,
    pcm: &[f32],
    _sample_rate: u32,
    channels: u16,
    last_ui_wake: &mut Instant,
) -> Result<PushResult, String> {
    let ch = usize::from(channels.max(1));
    let mut offset = 0usize;

    while offset < pcm.len() {
        if !shared.is_current(generation) {
            return Ok(PushResult::Cancelled);
        }
        if shared.is_output_stale(generation, local_output_epoch) {
            return Ok(if shared.is_current(generation) {
                PushResult::OutputDetached
            } else {
                PushResult::Cancelled
            });
        }
        if peek_pending_seek(shared).is_some() {
            return Ok(PushResult::SeekRequested);
        }
        if shared.is_paused(generation) {
            return Ok(PushResult::Paused);
        }
        match inspect_output_events(shared, output) {
            OutputEventOutcome::None => {}
            OutputEventOutcome::Paused => return Ok(PushResult::Paused),
            OutputEventOutcome::DeviceLost => return Ok(PushResult::DeviceLost),
        }
        if matches!(output.state(), AudioOutputState::DeviceLost(_)) {
            return Ok(PushResult::DeviceLost);
        }

        match output.push_f32(&pcm[offset..]) {
            Ok(frames) if frames > 0 => {
                offset = offset.saturating_add(frames * ch);
                maybe_wake_playing_ui(shared, last_ui_wake);
            }
            Ok(_) | Err(AudioPushError::Full) => {
                if shared.is_output_stale(generation, local_output_epoch) {
                    return Ok(if shared.is_current(generation) {
                        PushResult::OutputDetached
                    } else {
                        PushResult::Cancelled
                    });
                }
                if shared.is_paused(generation) {
                    return Ok(PushResult::Paused);
                }
                maybe_wake_playing_ui(shared, last_ui_wake);
                shared.wait_control(Duration::from_millis(8));
            }
            Err(AudioPushError::DeviceLost) => {
                return Ok(PushResult::DeviceLost);
            }
            Err(AudioPushError::Draining) => {
                if peek_pending_seek(shared).is_some() {
                    return Ok(PushResult::SeekRequested);
                }
                return Err("audio output entered draining unexpectedly".to_string());
            }
            Err(err) => {
                return Err(format!("audio output push failed: {err}"));
            }
        }
    }

    Ok(PushResult::Pushed)
}

enum DrainResult {
    Ended,
    SeekRequested,
    Paused,
    OutputDetached,
    DeviceLost,
    Cancelled,
}

fn wait_for_drain(
    shared: &EngineShared,
    generation: u64,
    output: &ActiveAudioOutput,
    local_output_epoch: u64,
    last_ui_wake: &mut Instant,
) -> Result<DrainResult, String> {
    loop {
        if !shared.is_current(generation) {
            return Ok(DrainResult::Cancelled);
        }
        if shared.is_output_stale(generation, local_output_epoch) {
            return Ok(if shared.is_current(generation) {
                DrainResult::OutputDetached
            } else {
                DrainResult::Cancelled
            });
        }
        if peek_pending_seek(shared).is_some() {
            return Ok(DrainResult::SeekRequested);
        }
        if shared.is_paused(generation) {
            return Ok(DrainResult::Paused);
        }
        match inspect_output_events(shared, output) {
            OutputEventOutcome::None => {}
            OutputEventOutcome::Paused => return Ok(DrainResult::Paused),
            OutputEventOutcome::DeviceLost => return Ok(DrainResult::DeviceLost),
        }

        match output.state() {
            AudioOutputState::Ended => return Ok(DrainResult::Ended),
            AudioOutputState::DeviceLost(_) => return Ok(DrainResult::DeviceLost),
            AudioOutputState::Draining | AudioOutputState::Playing => {
                maybe_wake_playing_ui(shared, last_ui_wake);
                shared.wait_control(Duration::from_millis(20));
            }
            AudioOutputState::Paused => {
                if shared.is_output_stale(generation, local_output_epoch) {
                    return Ok(if shared.is_current(generation) {
                        DrainResult::OutputDetached
                    } else {
                        DrainResult::Cancelled
                    });
                }
                if shared.is_paused(generation) {
                    return Ok(DrainResult::Paused);
                }
                shared.wait_control(Duration::from_millis(20));
            }
            _ => {
                if output.queued_frames() == 0 {
                    return Ok(DrainResult::Ended);
                }
                shared.wait_control(Duration::from_millis(20));
            }
        }
    }
}

fn mark_track_ended(shared: &EngineShared, generation: u64, video_id: &str) {
    let (old_output, old_warm, needs_fallback_leave, waker) = {
        let mut state = lock_unpoison(&shared.state);
        if !shared.is_current(generation) {
            return;
        }
        let pos = state.compute_position_secs();
        let old_output = state.detach_output();
        let old_warm = state.warm_output.take();
        state.status = PlaybackStatus::Ended;
        state.desired_playing = false;
        state.heard_offset_frames = 0;
        state.fallback_position_secs = if state.duration_secs > 0.0 {
            state.duration_secs
        } else {
            pos
        };
        let needs_fallback_leave = shared
            .routing_arbiter
            .arm_delayed_leave_without_blocking(false);
        state.ended_track_id = Some(video_id.to_string());
        (
            old_output,
            old_warm,
            needs_fallback_leave,
            state.waker.clone(),
        )
    };
    release_audio_output(old_output);
    release_warm_output(old_warm);
    if needs_fallback_leave && shared.is_current(generation) {
        shared.routing_arbiter.leave_now();
    }
    if let Some(w) = waker {
        w();
    }
}

fn wait_after_ended(shared: &EngineShared, generation: u64) -> bool {
    let mut guard = lock_unpoison(&shared.state);
    while shared.is_current(generation) {
        if guard.pending_seek.is_some() {
            return true;
        }
        if guard.desired_playing {
            guard.seek_seq = guard.seek_seq.wrapping_add(1);
            let seq = guard.seek_seq;
            guard.pending_seek = Some((0.0, seq));
            guard.base_secs = 0.0;
            guard.fallback_position_secs = 0.0;
            guard.ended_track_id = None;
            return true;
        }
        guard = shared
            .control_cv
            .wait(guard)
            .unwrap_or_else(PoisonError::into_inner);
    }
    false
}

fn maybe_wake_playing_ui(shared: &EngineShared, last_ui_wake: &mut Instant) {
    if last_ui_wake.elapsed() < UI_PROGRESS_WAKE_INTERVAL {
        return;
    }
    let is_playing = {
        let state = lock_unpoison(&shared.state);
        state.status == PlaybackStatus::Playing
    };
    if is_playing {
        *last_ui_wake = Instant::now();
        shared.wake_ui();
    }
}

fn lock_unpoison<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn route(id: u32, name: &str, kind: route_monitor::OutputRouteKind) -> route_monitor::OutputRouteInfo {
        route_monitor::OutputRouteInfo {
            device_id: id,
            name: name.to_string(),
            transport_type: 0,
            data_source: None,
            kind,
        }
    }

    #[test]
    fn explicit_pick_reattaches_instead_of_pausing_or_ignoring() {
        use route_monitor::OutputRouteKind::{BuiltInSpeakers, ExternalOrHeadphones};
        let pods = route(1, "AirPods", ExternalOrHeadphones);
        let speakers = route(2, "Speakers", BuiltInSpeakers);
        let usb = route(3, "USB DAC", ExternalOrHeadphones);

        // Headphones vanished on their own while playing: pause.
        assert_eq!(
            route_reaction(&pods, &speakers, true, false),
            RouteReaction::AutoPause { previous_device: "AirPods".to_string() }
        );
        // The user picked the speakers in Muzak: keep playing on the new device.
        assert_eq!(route_reaction(&pods, &speakers, true, true), RouteReaction::Reattach);
        // Any other device change while playing reattaches, explicit or not.
        assert_eq!(route_reaction(&speakers, &usb, true, true), RouteReaction::Reattach);
        assert_eq!(route_reaction(&speakers, &usb, true, false), RouteReaction::Reattach);
        // Not playing: just settle arbitration.
        assert_eq!(
            route_reaction(&pods, &speakers, false, true),
            RouteReaction::Settle { leave_arbitration: true }
        );
        assert_eq!(
            route_reaction(&speakers, &usb, false, false),
            RouteReaction::Settle { leave_arbitration: false }
        );
        assert_eq!(route_reaction(&speakers, &speakers, true, false), RouteReaction::None);
    }

    #[test]
    fn arbitration_suppression_ends_only_for_newly_connected_airpods() {
        let set = |uids: &[&str]| uids.iter().map(|u| u.to_string()).collect::<HashSet<_>>();
        let mut suppressed = Some(set(&["pods-a"]));

        // Same AirPods still connected: stay suppressed.
        update_arbitration_suppression(&mut suppressed, &set(&["pods-a"]));
        assert_eq!(suppressed, Some(set(&["pods-a"])));
        // They disconnect: forgotten, still suppressed.
        update_arbitration_suppression(&mut suppressed, &set(&[]));
        assert_eq!(suppressed, Some(set(&[])));
        // They (or another pair) connect afresh: automatic switching is back.
        update_arbitration_suppression(&mut suppressed, &set(&["pods-a"]));
        assert_eq!(suppressed, None);
        // Nothing to do when not suppressed.
        update_arbitration_suppression(&mut suppressed, &set(&["pods-b"]));
        assert_eq!(suppressed, None);

        let dev = |uid: &str, kind| AudioOutputDevice {
            id: format!("local:{uid}"),
            name: uid.to_string(),
            kind,
            is_active: false,
            is_default: false,
            device_uid: Some(uid.to_string()),
        };
        let listed = [dev("pods-a", AudioOutputKind::AirPods), dev("spk", AudioOutputKind::BuiltIn)];
        assert_eq!(airpods_uids(&listed), set(&["pods-a"]));
        assert!(!AudioEngine::new().shared.is_arbitration_suppressed());
    }

    fn setup_active_webkit_track(engine: &AudioEngine, video_id: &str) -> u64 {
        let generation = engine.shared.generation.fetch_add(1, Ordering::AcqRel) + 1;
        let mut state = lock_unpoison(&engine.shared.state);
        state.track_id = Some(video_id.to_string());
        state.provider = MusicProvider::YouTubeMusic;
        state.is_webkit_active = true;
        state.webkit_seek_settle_until = None;
        state.status = PlaybackStatus::Buffering;
        state.desired_playing = true;
        state.base_secs = 0.0;
        state.fallback_position_secs = 0.0;
        state.duration_secs = 0.0;
        state.codec = Some("WebKit".to_string());
        state.bitrate_kbps = None;
        state.error = None;
        state.pending_seek = None;
        state.ended_track_id = None;
        generation
    }

    #[test]
    fn webkit_event_ignores_stale_generation() {
        let engine = AudioEngine::new();
        let generation = setup_active_webkit_track(&engine, "abc123");

        engine.shared.handle_webkit_event(WebKitPlayerEvent {
            event_type: WebKitEventType::State,
            generation: generation + 1,
            video_id: "abc123".to_string(),
            status: WebKitPlaybackStatus::Playing,
            position_secs: 42.0,
            duration_secs: 200.0,
            codec: Some("Opus".to_string()),
            bitrate_kbps: Some(160),
            error: None,
        });
        engine.shared.handle_webkit_event(WebKitPlayerEvent {
            event_type: WebKitEventType::Ended,
            generation: generation.saturating_sub(1),
            video_id: "abc123".to_string(),
            status: WebKitPlaybackStatus::Ended,
            position_secs: 200.0,
            duration_secs: 200.0,
            codec: None,
            bitrate_kbps: None,
            error: None,
        });
        engine.shared.handle_webkit_event(WebKitPlayerEvent {
            event_type: WebKitEventType::Error,
            generation: generation + 2,
            video_id: "abc123".to_string(),
            status: WebKitPlaybackStatus::Error,
            position_secs: 0.0,
            duration_secs: 0.0,
            codec: None,
            bitrate_kbps: None,
            error: Some("stale error".to_string()),
        });

        let snap = engine.snapshot();
        assert_eq!(snap.status, PlaybackStatus::Buffering);
        assert_eq!(snap.position_secs, 0.0);
        assert_eq!(snap.duration_secs, 0.0);
        assert_eq!(snap.codec.as_deref(), Some("WebKit"));
        assert_eq!(snap.bitrate_kbps, None);
        assert_eq!(snap.error, None);
        assert_eq!(engine.take_track_ended(), None);
    }

    #[test]
    fn webkit_state_event_updates_playback_fields() {
        let engine = AudioEngine::new();
        let generation = setup_active_webkit_track(&engine, "vid_state");

        engine.shared.handle_webkit_event(WebKitPlayerEvent {
            event_type: WebKitEventType::State,
            generation,
            video_id: "vid_state".to_string(),
            status: WebKitPlaybackStatus::Playing,
            position_secs: 37.5,
            duration_secs: 240.0,
            codec: Some("Opus".to_string()),
            bitrate_kbps: Some(160),
            error: None,
        });

        let snap = engine.snapshot();
        assert_eq!(snap.status, PlaybackStatus::Playing);
        assert!((snap.position_secs - 37.5).abs() < 1e-6);
        assert!((snap.duration_secs - 240.0).abs() < 1e-6);
        assert_eq!(snap.codec.as_deref(), Some("Opus"));
        assert_eq!(snap.bitrate_kbps, Some(160));

        engine.shared.handle_webkit_event(WebKitPlayerEvent {
            event_type: WebKitEventType::State,
            generation,
            video_id: "vid_state".to_string(),
            status: WebKitPlaybackStatus::Playing,
            position_secs: 300.0,
            duration_secs: 240.0,
            codec: None,
            bitrate_kbps: None,
            error: None,
        });

        let clamped = engine.snapshot();
        assert!((clamped.position_secs - 240.0).abs() < 1e-6);
    }

    #[test]
    fn webkit_paused_state_not_overridden_by_late_playing_event() {
        let engine = AudioEngine::new();
        let generation = setup_active_webkit_track(&engine, "vid_pause");

        engine.shared.handle_webkit_event(WebKitPlayerEvent {
            event_type: WebKitEventType::State,
            generation,
            video_id: "vid_pause".to_string(),
            status: WebKitPlaybackStatus::Playing,
            position_secs: 15.0,
            duration_secs: 180.0,
            codec: Some("AAC".to_string()),
            bitrate_kbps: Some(128),
            error: None,
        });
        assert_eq!(engine.snapshot().status, PlaybackStatus::Playing);

        engine.pause();
        assert_eq!(engine.snapshot().status, PlaybackStatus::Paused);

        engine.shared.handle_webkit_event(WebKitPlayerEvent {
            event_type: WebKitEventType::State,
            generation,
            video_id: "vid_pause".to_string(),
            status: WebKitPlaybackStatus::Playing,
            position_secs: 15.25,
            duration_secs: 180.0,
            codec: None,
            bitrate_kbps: None,
            error: None,
        });

        let snap = engine.snapshot();
        assert_eq!(snap.status, PlaybackStatus::Paused);
        assert!(!lock_unpoison(&engine.shared.state).desired_playing);
    }

    #[test]
    fn webkit_ended_event_transitions_and_deduplicates() {
        let engine = AudioEngine::new();
        let generation = setup_active_webkit_track(&engine, "vid_end");

        engine.shared.handle_webkit_event(WebKitPlayerEvent {
            event_type: WebKitEventType::Ended,
            generation,
            video_id: "vid_end".to_string(),
            status: WebKitPlaybackStatus::Ended,
            position_secs: 180.0,
            duration_secs: 180.0,
            codec: None,
            bitrate_kbps: None,
            error: None,
        });

        let snap = engine.snapshot();
        assert_eq!(snap.status, PlaybackStatus::Ended);
        assert!((snap.position_secs - 180.0).abs() < 1e-6);
        assert_eq!(engine.take_track_ended().as_deref(), Some("vid_end"));

        engine.shared.handle_webkit_event(WebKitPlayerEvent {
            event_type: WebKitEventType::Ended,
            generation,
            video_id: "vid_end".to_string(),
            status: WebKitPlaybackStatus::Ended,
            position_secs: 180.0,
            duration_secs: 180.0,
            codec: None,
            bitrate_kbps: None,
            error: None,
        });

        assert_eq!(engine.snapshot().status, PlaybackStatus::Ended);
        assert_eq!(engine.take_track_ended(), None);
    }

    #[test]
    fn webkit_error_event_sets_error_status_and_message() {
        let engine = AudioEngine::new();
        let generation = setup_active_webkit_track(&engine, "vid_err");

        engine.shared.handle_webkit_event(WebKitPlayerEvent {
            event_type: WebKitEventType::Error,
            generation,
            video_id: "vid_err".to_string(),
            status: WebKitPlaybackStatus::Error,
            position_secs: 0.0,
            duration_secs: 0.0,
            codec: None,
            bitrate_kbps: None,
            error: Some("WebKit media failed".to_string()),
        });

        let snap = engine.snapshot();
        assert_eq!(snap.status, PlaybackStatus::Error);
        assert_eq!(snap.error.as_deref(), Some("WebKit media failed"));
    }

    #[test]
    fn youtube_always_plays_through_webkit_on_macos() {
        let engine = AudioEngine::new();
        assert_eq!(engine.shared.is_webkit_preferred(), cfg!(target_os = "macos"));
        assert!(!engine.shared.should_use_webkit_for_youtube());

        engine.set_allow_webkit(true);
        assert_eq!(
            engine.shared.should_use_webkit_for_youtube(),
            cfg!(target_os = "macos")
        );
    }

    #[test]
    fn youtube_without_webkit_reports_unsupported_instead_of_playing() {
        let engine = AudioEngine::new();
        engine.play_track_for_provider("abc123".to_string(), MusicProvider::YouTubeMusic, Some(100.0));
        let snap = engine.snapshot();
        assert_eq!(snap.status, PlaybackStatus::Error);
        assert_eq!(snap.error.as_deref(), Some(YOUTUBE_UNSUPPORTED));
    }

    #[test]
    fn webkit_late_paused_tick_does_not_clobber_desired_playing() {
        let engine = AudioEngine::new();
        let generation = setup_active_webkit_track(&engine, "vid_resume");

        // Late Paused tick while Buffering with desired_playing == true is a no-op.
        engine.shared.handle_webkit_event(WebKitPlayerEvent {
            event_type: WebKitEventType::State,
            generation,
            video_id: "vid_resume".to_string(),
            status: WebKitPlaybackStatus::Paused,
            position_secs: 0.0,
            duration_secs: 180.0,
            codec: None,
            bitrate_kbps: None,
            error: None,
        });
        assert_eq!(engine.snapshot().status, PlaybackStatus::Buffering);
        assert!(lock_unpoison(&engine.shared.state).desired_playing);

        // Transition to Playing, pause, resume, then receive an in-flight Paused telemetry tick.
        engine.shared.handle_webkit_event(WebKitPlayerEvent {
            event_type: WebKitEventType::State,
            generation,
            video_id: "vid_resume".to_string(),
            status: WebKitPlaybackStatus::Playing,
            position_secs: 25.0,
            duration_secs: 180.0,
            codec: Some("Opus".to_string()),
            bitrate_kbps: Some(160),
            error: None,
        });
        engine.pause();
        assert_eq!(engine.snapshot().status, PlaybackStatus::Paused);

        engine.play();
        assert_eq!(engine.snapshot().status, PlaybackStatus::Playing);
        assert!(lock_unpoison(&engine.shared.state).desired_playing);

        engine.shared.handle_webkit_event(WebKitPlayerEvent {
            event_type: WebKitEventType::State,
            generation,
            video_id: "vid_resume".to_string(),
            status: WebKitPlaybackStatus::Paused,
            position_secs: 25.0,
            duration_secs: 180.0,
            codec: None,
            bitrate_kbps: None,
            error: None,
        });

        let snap = engine.snapshot();
        assert_eq!(snap.status, PlaybackStatus::Playing);
        assert!(lock_unpoison(&engine.shared.state).desired_playing);
    }

    #[test]
    fn webkit_ended_event_ignored_after_error_on_same_generation() {
        let engine = AudioEngine::new();
        let generation = setup_active_webkit_track(&engine, "vid_err_end");

        engine.shared.handle_webkit_event(WebKitPlayerEvent {
            event_type: WebKitEventType::Error,
            generation,
            video_id: "vid_err_end".to_string(),
            status: WebKitPlaybackStatus::Error,
            position_secs: 10.0,
            duration_secs: 180.0,
            codec: None,
            bitrate_kbps: None,
            error: Some("decode failed".to_string()),
        });
        assert_eq!(engine.snapshot().status, PlaybackStatus::Error);

        engine.shared.handle_webkit_event(WebKitPlayerEvent {
            event_type: WebKitEventType::Ended,
            generation,
            video_id: "vid_err_end".to_string(),
            status: WebKitPlaybackStatus::Ended,
            position_secs: 180.0,
            duration_secs: 180.0,
            codec: None,
            bitrate_kbps: None,
            error: None,
        });

        let snap = engine.snapshot();
        assert_eq!(snap.status, PlaybackStatus::Error);
        assert_eq!(snap.error.as_deref(), Some("decode failed"));
        assert_eq!(engine.take_track_ended(), None);
    }

    #[test]
    fn webkit_seek_settle_ignores_stale_pre_seek_tick_and_accepts_post_seek_tick() {
        let engine = AudioEngine::new();
        let generation = setup_active_webkit_track(&engine, "vid_seek");

        engine.shared.handle_webkit_event(WebKitPlayerEvent {
            event_type: WebKitEventType::State,
            generation,
            video_id: "vid_seek".to_string(),
            status: WebKitPlaybackStatus::Playing,
            position_secs: 15.0,
            duration_secs: 200.0,
            codec: Some("Opus".to_string()),
            bitrate_kbps: Some(160),
            error: None,
        });
        assert!((engine.snapshot().position_secs - 15.0).abs() < 1e-6);

        engine.seek(90.0);
        assert!((engine.snapshot().position_secs - 90.0).abs() < 1e-6);
        assert!(lock_unpoison(&engine.shared.state).webkit_seek_settle_until.is_some());

        // Stale pre-seek telemetry tick within settle window must not snap scrubber back.
        engine.shared.handle_webkit_event(WebKitPlayerEvent {
            event_type: WebKitEventType::State,
            generation,
            video_id: "vid_seek".to_string(),
            status: WebKitPlaybackStatus::Playing,
            position_secs: 15.2,
            duration_secs: 200.0,
            codec: None,
            bitrate_kbps: None,
            error: None,
        });
        assert!((engine.snapshot().position_secs - 90.0).abs() < 1e-6);
        assert!(lock_unpoison(&engine.shared.state).webkit_seek_settle_until.is_some());

        // Post-seek telemetry tick near target clears settle window and applies position.
        engine.shared.handle_webkit_event(WebKitPlayerEvent {
            event_type: WebKitEventType::State,
            generation,
            video_id: "vid_seek".to_string(),
            status: WebKitPlaybackStatus::Playing,
            position_secs: 90.4,
            duration_secs: 200.0,
            codec: None,
            bitrate_kbps: None,
            error: None,
        });
        assert!((engine.snapshot().position_secs - 90.4).abs() < 1e-6);
        assert!(lock_unpoison(&engine.shared.state).webkit_seek_settle_until.is_none());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn webkit_prewarm_head_and_prefetch_respect_priority() {
        let engine = AudioEngine::new();
        assert!(engine.shared.is_webkit_preferred());
        assert!(!engine.shared.should_use_webkit_for_youtube());

        // Low-priority prewarm (e.g. visible tracks on page load) must not thrash
        // the single WebKit standby deck.
        engine.prewarm_head("dQw4w9WgXcQ".to_string(), false);
        assert!(engine.take_webkit_prebuffer_requests().is_empty());

        // High-priority prewarm (debounced hover) triggers the WebKit standby prebuffer.
        engine.prewarm_head("  hoverVid01A  ".to_string(), true);
        assert_eq!(
            engine.take_webkit_prebuffer_requests(),
            vec!["hoverVid01A".to_string()]
        );

        // Empty/whitespace IDs are ignored.
        engine.prewarm_head("   ".to_string(), true);
        assert!(engine.take_webkit_prebuffer_requests().is_empty());

        // Prefetch (next-in-queue) routes directly to the WebKit standby prebuffer.
        engine.prefetch("  nextVid0002 ".to_string());
        assert_eq!(
            engine.take_webkit_prebuffer_requests(),
            vec!["nextVid0002".to_string()]
        );

        // Provider-dispatched prefetch for YouTubeMusic also routes to WebKit.
        engine.prefetch_for_provider("nextVid0003".to_string(), MusicProvider::YouTubeMusic);
        assert_eq!(
            engine.take_webkit_prebuffer_requests(),
            vec!["nextVid0003".to_string()]
        );

        // Shutdown suppresses subsequent prebuffer requests.
        engine.shutdown();
        engine.prewarm_head("afterShut01".to_string(), true);
        engine.prefetch("afterShut02".to_string());
        assert!(engine.take_webkit_prebuffer_requests().is_empty());
    }
}
