use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

use librespot_core::SpotifyUri;
use librespot_playback::audio_backend::{Sink, SinkError, SinkResult};
use librespot_playback::config::{Bitrate, PlayerConfig};
use librespot_playback::convert::Converter;
use librespot_playback::decoder::AudioPacket;
use librespot_playback::mixer::NoOpVolume;
use librespot_playback::player::{Player, PlayerEvent, PlayerEventChannel};
use tokio::sync::mpsc::error::TryRecvError;

use crate::models::{AudioQuality, PlaybackStatus};

use super::router::ActiveAudioOutput;
use super::{
    CANCEL_SLEEP_SLICE, DEVICE_LOST_FALLBACK_WINDOW, DEVICE_LOST_RETRY_BACKOFFS, DrainResult,
    EngineShared, OpenOutputResult, OutputEventOutcome, PushResult, drain_sync_delay_tail, eq,
    finish_session_output, handle_detached_output, inspect_output_events, lock_unpoison,
    mark_track_ended, maybe_wake_playing_ui, open_and_attach_output, park_while_paused,
    peek_pending_seek, push_pcm_with_backpressure, release_audio_output, release_warm_output,
    take_pending_seek, wait_after_ended, wait_for_drain,
};

const SPOTIFY_SAMPLE_RATE: u32 = librespot_playback::SAMPLE_RATE;
const SPOTIFY_CHANNELS: u16 = librespot_playback::NUM_CHANNELS as u16;

const PCM_QUEUE_CAPACITY: usize = 8;
const PCM_POP_TIMEOUT: Duration = Duration::from_millis(20);
const SPOTIFY_SEEK_TIMEOUT: Duration = Duration::from_secs(10);
const SPOTIFY_SEEK_POLL_SLICE: Duration = Duration::from_millis(10);

#[derive(Debug, PartialEq)]
enum PcmPop {
    Samples(Vec<f32>),
    Timeout,
    Closed,
}

struct PcmQueueInner {
    packets: VecDeque<Vec<f32>>,
    closed: bool,
    paused_drop: bool,
    flush_generation: u64,
}

pub(super) struct SpotifyPcmQueue {
    inner: Mutex<PcmQueueInner>,
    not_full: Condvar,
    not_empty: Condvar,
    capacity: usize,
}

impl SpotifyPcmQueue {
    fn new() -> Self {
        Self::with_capacity(PCM_QUEUE_CAPACITY)
    }

    fn with_capacity(capacity: usize) -> Self {
        let cap = capacity.max(1);
        Self {
            inner: Mutex::new(PcmQueueInner {
                packets: VecDeque::with_capacity(cap),
                closed: false,
                paused_drop: false,
                flush_generation: 0,
            }),
            not_full: Condvar::new(),
            not_empty: Condvar::new(),
            capacity: cap,
        }
    }

    fn push(&self, samples: Vec<f32>) -> bool {
        let mut guard = lock_unpoison(&self.inner);
        let start_gen = guard.flush_generation;
        while guard.packets.len() >= self.capacity
            && !guard.closed
            && !guard.paused_drop
            && guard.flush_generation == start_gen
        {
            guard = self
                .not_full
                .wait(guard)
                .unwrap_or_else(PoisonError::into_inner);
        }
        if guard.closed {
            return false;
        }
        if guard.paused_drop || guard.flush_generation != start_gen {
            return true;
        }
        guard.packets.push_back(samples);
        self.not_empty.notify_one();
        true
    }

    fn pop_timeout(&self, timeout: Duration) -> PcmPop {
        let mut guard = lock_unpoison(&self.inner);
        if let Some(pkt) = guard.packets.pop_front() {
            self.not_full.notify_one();
            return PcmPop::Samples(pkt);
        }
        if guard.closed {
            return PcmPop::Closed;
        }

        let deadline = Instant::now() + timeout;
        loop {
            if let Some(pkt) = guard.packets.pop_front() {
                self.not_full.notify_one();
                return PcmPop::Samples(pkt);
            }
            if guard.closed {
                return PcmPop::Closed;
            }
            let now = Instant::now();
            if now >= deadline {
                return PcmPop::Timeout;
            }
            let remaining = deadline.saturating_duration_since(now);
            let (next_guard, _) = self
                .not_empty
                .wait_timeout(guard, remaining)
                .unwrap_or_else(PoisonError::into_inner);
            guard = next_guard;
        }
    }

    fn try_pop(&self) -> Option<Vec<f32>> {
        let mut guard = lock_unpoison(&self.inner);
        let pkt = guard.packets.pop_front();
        if pkt.is_some() {
            self.not_full.notify_one();
        }
        pkt
    }

    fn flush(&self) {
        let mut guard = lock_unpoison(&self.inner);
        guard.packets.clear();
        guard.flush_generation = guard.flush_generation.wrapping_add(1);
        self.not_full.notify_all();
    }

    fn set_paused_drop(&self, dropping: bool) {
        let mut guard = lock_unpoison(&self.inner);
        guard.paused_drop = dropping;
        if dropping {
            guard.packets.clear();
            guard.flush_generation = guard.flush_generation.wrapping_add(1);
        }
        self.not_full.notify_all();
        self.not_empty.notify_all();
    }

    pub(super) fn close(&self) {
        let mut guard = lock_unpoison(&self.inner);
        guard.closed = true;
        guard.packets.clear();
        guard.flush_generation = guard.flush_generation.wrapping_add(1);
        self.not_full.notify_all();
        self.not_empty.notify_all();
    }

    fn is_closed(&self) -> bool {
        lock_unpoison(&self.inner).closed
    }
}

struct RuneSpotifySink {
    queue: Arc<SpotifyPcmQueue>,
}

impl RuneSpotifySink {
    fn new(queue: Arc<SpotifyPcmQueue>) -> Self {
        Self { queue }
    }
}

fn convert_f64_samples_to_f32(samples: &[f64]) -> Vec<f32> {
    samples
        .iter()
        .map(|&s| {
            let v = s as f32;
            if v.is_finite() { v } else { 0.0 }
        })
        .collect()
}

impl Sink for RuneSpotifySink {
    fn start(&mut self) -> SinkResult<()> {
        Ok(())
    }

    fn stop(&mut self) -> SinkResult<()> {
        Ok(())
    }

    fn write(&mut self, packet: AudioPacket, _converter: &mut Converter) -> SinkResult<()> {
        match packet {
            AudioPacket::Samples(samples) => {
                if samples.is_empty() {
                    return Ok(());
                }
                let f32_samples = convert_f64_samples_to_f32(&samples);
                if self.queue.push(f32_samples) {
                    Ok(())
                } else {
                    Err(SinkError::NotConnected("spotify sink closed".to_string()))
                }
            }
            AudioPacket::Raw(_) => Ok(()),
        }
    }
}

struct SpotifyCleanupGuard<'a> {
    shared: &'a EngineShared,
    generation: u64,
    pcm_queue: Arc<SpotifyPcmQueue>,
    player: Option<Arc<Player>>,
}

impl Drop for SpotifyCleanupGuard<'_> {
    fn drop(&mut self) {
        // Detach and release any active AudioOutput for this session before stopping
        // Player so audio stops immediately even on early `?` error returns.
        let old_output = {
            let mut state = lock_unpoison(&self.shared.state);
            if state
                .active_spotify_queue
                .as_ref()
                .is_some_and(|active| Arc::ptr_eq(active, &self.pcm_queue))
            {
                state.active_spotify_queue = None;
            }
            if self.shared.is_current(self.generation) && state.output.is_some() {
                state.detach_output()
            } else {
                None
            }
        };
        release_audio_output(old_output);

        // Close the PCM queue before stopping/dropping Player so Sink::write unblocks
        // immediately and Player::drop's thread_handle.join() cannot deadlock.
        self.pcm_queue.close();
        if let Some(player) = self.player.take() {
            player.stop();
            drop(player);
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LibrespotState {
    Playing,
    Paused,
    Ended,
}

#[derive(Default)]
struct SpotifyEventTracker {
    issued_loads: u64,
    observed_loads: u64,
    latest_play_request_id: Option<u64>,
    event_channel_closed: bool,
}

#[derive(Default)]
struct PolledEvents {
    ended: bool,
}

enum SpotifySeekOutcome {
    Completed { actual_secs: f64, should_play: bool },
    Superseded,
    OutputDetached(f64),
    Cancelled,
}

fn parse_spotify_track_uri(track_id: &str) -> Result<SpotifyUri, String> {
    let trimmed = track_id.trim();
    if trimmed.is_empty() {
        return Err("Spotify track ID cannot be empty.".to_string());
    }
    let uri_str = if trimmed.starts_with("spotify:") {
        trimmed.to_string()
    } else {
        format!("spotify:track:{trimmed}")
    };
    let uri = SpotifyUri::from_uri(&uri_str)
        .map_err(|err| format!("Invalid Spotify track URI '{uri_str}': {err}"))?;
    if !uri.is_playable() {
        return Err(format!("Spotify URI '{uri_str}' is not playable."));
    }
    Ok(uri)
}

fn secs_to_ms(secs: f64) -> u32 {
    if !secs.is_finite() || secs <= 0.0 {
        return 0;
    }
    let ms = (secs * 1000.0).round();
    if ms >= f64::from(u32::MAX) {
        u32::MAX
    } else {
        ms as u32
    }
}

fn update_track_duration(shared: &EngineShared, generation: u64, duration_ms: u32) -> bool {
    if duration_ms == 0 {
        return false;
    }
    let dur = f64::from(duration_ms) / 1000.0;
    if !dur.is_finite() || dur <= 0.0 {
        return false;
    }
    let mut state = lock_unpoison(&shared.state);
    if shared.is_current(generation) {
        state.duration_secs = dur;
        true
    } else {
        false
    }
}

fn poll_player_events(
    shared: &EngineShared,
    generation: u64,
    event_rx: &mut PlayerEventChannel,
    tracker: &mut SpotifyEventTracker,
) -> Result<PolledEvents, String> {
    let mut polled = PolledEvents::default();
    let mut duration_updated = false;

    loop {
        match event_rx.try_recv() {
            Ok(PlayerEvent::PlayRequestIdChanged { play_request_id }) => {
                tracker.observed_loads = tracker.observed_loads.saturating_add(1);
                tracker.latest_play_request_id = Some(play_request_id);
            }
            Ok(PlayerEvent::TrackChanged { audio_item }) => {
                if update_track_duration(shared, generation, audio_item.duration_ms) {
                    duration_updated = true;
                }
            }
            Ok(PlayerEvent::EndOfTrack {
                play_request_id, ..
            }) => {
                if tracker.observed_loads >= tracker.issued_loads
                    && tracker.latest_play_request_id == Some(play_request_id)
                {
                    polled.ended = true;
                }
            }
            Ok(PlayerEvent::Unavailable {
                play_request_id, ..
            }) => {
                if tracker.observed_loads >= tracker.issued_loads
                    && (tracker.latest_play_request_id.is_none()
                        || tracker.latest_play_request_id == Some(play_request_id))
                {
                    return Err(
                        "Spotify track is unavailable (requires Spotify Premium or track is region-restricted)."
                            .to_string(),
                    );
                }
            }
            Ok(_) => {}
            Err(TryRecvError::Empty) => break,
            Err(TryRecvError::Disconnected) => {
                tracker.event_channel_closed = true;
                break;
            }
        }
    }

    if duration_updated {
        shared.wake_ui();
    }

    Ok(polled)
}

#[allow(clippy::too_many_arguments)]
fn seek_spotify_player(
    shared: &EngineShared,
    generation: u64,
    player: &Player,
    uri: &SpotifyUri,
    pcm_queue: &SpotifyPcmQueue,
    event_rx: &mut PlayerEventChannel,
    event_tracker: &mut SpotifyEventTracker,
    librespot_state: &mut LibrespotState,
    track_eof: &mut bool,
    eq_processor: &mut Option<eq::EqProcessor>,
    output: Option<(&ActiveAudioOutput, u64)>,
    target_secs: f64,
    seek_seq: Option<u64>,
) -> Result<SpotifySeekOutcome, String> {
    if !shared.is_current(generation) || pcm_queue.is_closed() {
        return Ok(SpotifySeekOutcome::Cancelled);
    }

    pcm_queue.set_paused_drop(true);
    shared.flush_airplay_and_delay();
    {
        let mut state = lock_unpoison(&shared.state);
        if !shared.is_current(generation) {
            return Ok(SpotifySeekOutcome::Cancelled);
        }
        if let Some((out, local_epoch)) = output
            && state.output_epoch == local_epoch
        {
            out.flush();
            state.base_secs = target_secs;
            state.fallback_position_secs = target_secs;
            state.heard_offset_frames = out.heard_frames();
        } else {
            state.base_secs = target_secs;
            state.fallback_position_secs = target_secs;
            state.heard_offset_frames = 0;
        }
    }

    let target_ms = secs_to_ms(target_secs);
    event_tracker.issued_loads = event_tracker.issued_loads.saturating_add(1);
    let target_load_seq = event_tracker.issued_loads;
    player.load(uri.clone(), false, target_ms);

    let deadline = Instant::now() + SPOTIFY_SEEK_TIMEOUT;
    let position_ms = 'wait_paused: loop {
        let mut duration_updated = false;
        loop {
            match event_rx.try_recv() {
                Ok(PlayerEvent::PlayRequestIdChanged { play_request_id }) => {
                    event_tracker.observed_loads = event_tracker.observed_loads.saturating_add(1);
                    event_tracker.latest_play_request_id = Some(play_request_id);
                }
                Ok(PlayerEvent::TrackChanged { audio_item }) => {
                    if update_track_duration(shared, generation, audio_item.duration_ms) {
                        duration_updated = true;
                    }
                }
                Ok(PlayerEvent::Paused {
                    play_request_id,
                    position_ms,
                    ..
                }) => {
                    if event_tracker.observed_loads >= target_load_seq
                        && event_tracker.latest_play_request_id == Some(play_request_id)
                    {
                        if duration_updated {
                            shared.wake_ui();
                        }
                        break 'wait_paused position_ms;
                    }
                }
                Ok(PlayerEvent::Unavailable {
                    play_request_id, ..
                }) => {
                    if event_tracker.observed_loads >= target_load_seq
                        && (event_tracker.latest_play_request_id.is_none()
                            || event_tracker.latest_play_request_id == Some(play_request_id))
                    {
                        return Err(
                            "Spotify track is unavailable (requires Spotify Premium or track is region-restricted)."
                                .to_string(),
                        );
                    }
                }
                Ok(_) => {}
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    event_tracker.event_channel_closed = true;
                    if !shared.is_current(generation) || pcm_queue.is_closed() {
                        return Ok(SpotifySeekOutcome::Cancelled);
                    }
                    return Err("Spotify playback stopped unexpectedly.".to_string());
                }
            }
        }
        if duration_updated {
            shared.wake_ui();
        }

        if !shared.is_current(generation) || pcm_queue.is_closed() {
            return Ok(SpotifySeekOutcome::Cancelled);
        }
        if peek_pending_seek(shared).is_some_and(|(_, seq)| Some(seq) != seek_seq) {
            return Ok(SpotifySeekOutcome::Superseded);
        }
        let now = Instant::now();
        if now >= deadline {
            return Err("Timed out seeking Spotify playback.".to_string());
        }
        let remaining = deadline.saturating_duration_since(now);
        shared.wait_control(remaining.min(SPOTIFY_SEEK_POLL_SLICE));
    };

    *librespot_state = LibrespotState::Paused;
    *track_eof = false;
    let actual_secs = f64::from(position_ms) / 1000.0;
    pcm_queue.flush();
    if let Some(eq) = eq_processor.as_mut() {
        eq.reset_state();
    }

    enum PostSeekAction {
        Cancelled,
        Superseded,
        OutputDetached,
        Apply {
            should_play: bool,
            waker: Option<rune::Waker>,
        },
    }

    let action = {
        let mut state = lock_unpoison(&shared.state);
        if !shared.is_current(generation) {
            PostSeekAction::Cancelled
        } else if state
            .pending_seek
            .is_some_and(|(_, seq)| Some(seq) != seek_seq)
        {
            PostSeekAction::Superseded
        } else {
            if let Some(expected_seq) = seek_seq
                && state.pending_seek.map(|(_, seq)| seq) == Some(expected_seq)
            {
                state.pending_seek = None;
            }
            if let Some((out, local_epoch)) = output {
                if state.output_epoch != local_epoch {
                    state.base_secs = actual_secs;
                    state.fallback_position_secs = actual_secs;
                    state.heard_offset_frames = 0;
                    PostSeekAction::OutputDetached
                } else {
                    out.flush();
                    state.base_secs = actual_secs;
                    state.fallback_position_secs = actual_secs;
                    state.heard_offset_frames = out.heard_frames();
                    let should_play =
                        state.desired_playing && state.status != PlaybackStatus::Paused;
                    if should_play {
                        out.play();
                        state.status = PlaybackStatus::Playing;
                    } else {
                        out.pause();
                        state.status = PlaybackStatus::Paused;
                    }
                    PostSeekAction::Apply {
                        should_play,
                        waker: state.waker.clone(),
                    }
                }
            } else {
                state.base_secs = actual_secs;
                state.fallback_position_secs = actual_secs;
                state.heard_offset_frames = 0;
                let should_play = state.desired_playing && state.status != PlaybackStatus::Paused;
                PostSeekAction::Apply {
                    should_play,
                    waker: state.waker.clone(),
                }
            }
        }
    };

    match action {
        PostSeekAction::Cancelled => Ok(SpotifySeekOutcome::Cancelled),
        PostSeekAction::Superseded => Ok(SpotifySeekOutcome::Superseded),
        PostSeekAction::OutputDetached => {
            pcm_queue.set_paused_drop(true);
            Ok(SpotifySeekOutcome::OutputDetached(actual_secs))
        }
        PostSeekAction::Apply { should_play, waker } => {
            shared.flush_airplay_and_delay();
            pcm_queue.set_paused_drop(!should_play);
            if should_play {
                player.play();
                *librespot_state = LibrespotState::Playing;
            }
            if let Some(w) = waker {
                w();
            }
            Ok(SpotifySeekOutcome::Completed {
                actual_secs,
                should_play,
            })
        }
    }
}

fn detach_output_if_epoch(shared: &EngineShared, generation: u64, epoch: u64) {
    let old_state_output = {
        let mut state = lock_unpoison(&shared.state);
        if shared.is_current(generation) && state.output_epoch == epoch {
            state.detach_output()
        } else {
            None
        }
    };
    release_audio_output(old_state_output);
}

enum SpotifyDeviceLostOutcome {
    Reopened {
        output: ActiveAudioOutput,
        epoch: u64,
        base_secs: f64,
    },
    OutputDetached(f64),
    SeekRequested,
    Paused(f64),
    Cancelled,
}

#[allow(clippy::too_many_arguments)]
fn recover_spotify_device_lost(
    shared: &EngineShared,
    generation: u64,
    player: &Player,
    uri: &SpotifyUri,
    pcm_queue: &SpotifyPcmQueue,
    event_rx: &mut PlayerEventChannel,
    event_tracker: &mut SpotifyEventTracker,
    librespot_state: &mut LibrespotState,
    track_eof: &mut bool,
    eq_processor: &mut Option<eq::EqProcessor>,
    output: &mut Option<ActiveAudioOutput>,
) -> Result<SpotifyDeviceLostOutcome, String> {
    let (resume_secs, desired_playing, old_state_output, old_warm) = {
        let mut state = lock_unpoison(&shared.state);
        if !shared.is_current(generation) {
            drop(state);
            release_audio_output(output.take());
            return Ok(SpotifyDeviceLostOutcome::Cancelled);
        }
        let pos = state.compute_position_secs();
        let desired_playing = state.desired_playing && state.status != PlaybackStatus::Paused;
        let old_state_output = state.detach_output();
        let old_warm = state.warm_output.take();
        state.base_secs = pos;
        state.fallback_position_secs = pos;
        state.heard_offset_frames = 0;
        (pos, desired_playing, old_state_output, old_warm)
    };

    release_audio_output(output.take());
    release_audio_output(old_state_output);
    release_warm_output(old_warm);

    pcm_queue.set_paused_drop(true);
    shared.flush_airplay_and_delay();
    if *librespot_state == LibrespotState::Playing {
        player.pause();
        *librespot_state = LibrespotState::Paused;
    }

    if !shared.is_current(generation) || pcm_queue.is_closed() {
        return Ok(SpotifyDeviceLostOutcome::Cancelled);
    }

    if !desired_playing {
        shared.routing_arbiter.mark_needs_arbitration();
        return Ok(SpotifyDeviceLostOutcome::Paused(resume_secs));
    }

    if let Some(prev_device) = shared.check_speaker_fallback(DEVICE_LOST_FALLBACK_WINDOW) {
        shared.pause_for_route_change(&prev_device);
        return Ok(SpotifyDeviceLostOutcome::Paused(resume_secs));
    }

    for delay in DEVICE_LOST_RETRY_BACKOFFS {
        let deadline = Instant::now() + delay;
        loop {
            if !shared.is_current(generation) || pcm_queue.is_closed() {
                return Ok(SpotifyDeviceLostOutcome::Cancelled);
            }
            if shared.is_paused(generation) {
                return Ok(SpotifyDeviceLostOutcome::Paused(resume_secs));
            }
            if peek_pending_seek(shared).is_some() {
                return Ok(SpotifyDeviceLostOutcome::SeekRequested);
            }
            if let Some(prev_device) = shared.check_speaker_fallback(DEVICE_LOST_FALLBACK_WINDOW) {
                shared.pause_for_route_change(&prev_device);
                return Ok(SpotifyDeviceLostOutcome::Paused(resume_secs));
            }

            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let remaining = deadline.saturating_duration_since(now);
            shared.wait_control(remaining.min(CANCEL_SLEEP_SLICE));
        }

        if !shared.is_current(generation) || pcm_queue.is_closed() {
            return Ok(SpotifyDeviceLostOutcome::Cancelled);
        }
        if shared.is_paused(generation) {
            return Ok(SpotifyDeviceLostOutcome::Paused(resume_secs));
        }
        if peek_pending_seek(shared).is_some() {
            return Ok(SpotifyDeviceLostOutcome::SeekRequested);
        }
        if let Some(prev_device) = shared.check_speaker_fallback(DEVICE_LOST_FALLBACK_WINDOW) {
            shared.pause_for_route_change(&prev_device);
            return Ok(SpotifyDeviceLostOutcome::Paused(resume_secs));
        }

        match open_and_attach_output(
            shared,
            generation,
            SPOTIFY_SAMPLE_RATE,
            SPOTIFY_CHANNELS,
            resume_secs,
        ) {
            Ok(OpenOutputResult::Opened(new_out, new_epoch)) => {
                match seek_spotify_player(
                    shared,
                    generation,
                    player,
                    uri,
                    pcm_queue,
                    event_rx,
                    event_tracker,
                    librespot_state,
                    track_eof,
                    eq_processor,
                    Some((&new_out, new_epoch)),
                    resume_secs,
                    None,
                )? {
                    SpotifySeekOutcome::Completed {
                        actual_secs,
                        should_play,
                    } => {
                        if should_play {
                            return Ok(SpotifyDeviceLostOutcome::Reopened {
                                output: new_out,
                                epoch: new_epoch,
                                base_secs: actual_secs,
                            });
                        }
                        detach_output_if_epoch(shared, generation, new_epoch);
                        release_audio_output(Some(new_out));
                        return Ok(SpotifyDeviceLostOutcome::Paused(actual_secs));
                    }
                    SpotifySeekOutcome::Superseded => {
                        detach_output_if_epoch(shared, generation, new_epoch);
                        release_audio_output(Some(new_out));
                        return Ok(SpotifyDeviceLostOutcome::SeekRequested);
                    }
                    SpotifySeekOutcome::OutputDetached(actual_secs) => {
                        release_audio_output(Some(new_out));
                        if shared.is_paused(generation) {
                            return Ok(SpotifyDeviceLostOutcome::Paused(actual_secs));
                        }
                        return Ok(SpotifyDeviceLostOutcome::OutputDetached(actual_secs));
                    }
                    SpotifySeekOutcome::Cancelled => {
                        release_audio_output(Some(new_out));
                        return Ok(SpotifyDeviceLostOutcome::Cancelled);
                    }
                }
            }
            Ok(OpenOutputResult::Paused) => {
                return Ok(SpotifyDeviceLostOutcome::Paused(resume_secs));
            }
            Ok(OpenOutputResult::Cancelled) => {
                return Ok(SpotifyDeviceLostOutcome::Cancelled);
            }
            Err(_) => continue,
        }
    }

    if !shared.is_current(generation) || pcm_queue.is_closed() {
        return Ok(SpotifyDeviceLostOutcome::Cancelled);
    }
    if shared.is_paused(generation) {
        return Ok(SpotifyDeviceLostOutcome::Paused(resume_secs));
    }
    if let Some(prev_device) = shared.check_speaker_fallback(DEVICE_LOST_FALLBACK_WINDOW) {
        shared.pause_for_route_change(&prev_device);
        return Ok(SpotifyDeviceLostOutcome::Paused(resume_secs));
    }

    shared.pause_with_notice(Some("Paused · Audio output unavailable".to_string()));
    Ok(SpotifyDeviceLostOutcome::Paused(resume_secs))
}

pub(super) fn run_spotify_playback_session(
    shared: &Arc<EngineShared>,
    generation: u64,
    track_id: &str,
) -> Result<(), String> {
    if !shared.is_current(generation) {
        return Ok(());
    }

    let spotify_client = {
        let guard = lock_unpoison(&shared.spotify_client);
        guard.clone()
    }
    .ok_or_else(|| "Spotify is not configured. Sign in to Spotify in Settings.".to_string())?;

    let uri = parse_spotify_track_uri(track_id)?;

    let session = spotify_client.ensure_session()?;
    if !shared.is_current(generation) {
        return Ok(());
    }

    let quality = shared.audio_quality();
    let (bitrate, bitrate_kbps) = match quality {
        AudioQuality::Best => (Bitrate::Bitrate320, 320),
        AudioQuality::High => (Bitrate::Bitrate160, 160),
        AudioQuality::Standard => (Bitrate::Bitrate96, 96),
    };

    let pcm_queue = Arc::new(SpotifyPcmQueue::new());
    {
        let mut state = lock_unpoison(&shared.state);
        if !shared.is_current(generation) {
            return Ok(());
        }
        state.active_spotify_queue = Some(Arc::clone(&pcm_queue));
        state.codec = Some("Vorbis".to_string());
        state.bitrate_kbps = Some(bitrate_kbps);
    }
    shared.wake_ui();

    let mut cleanup = SpotifyCleanupGuard {
        shared,
        generation,
        pcm_queue: Arc::clone(&pcm_queue),
        player: None,
    };

    let config = PlayerConfig {
        bitrate,
        normalisation: true,
        passthrough: false,
        position_update_interval: None,
        ..PlayerConfig::default()
    };

    let sink_queue = Arc::clone(&pcm_queue);
    cleanup.player = Some(Player::new(
        config,
        session,
        Box::new(NoOpVolume),
        move || Box::new(RuneSpotifySink::new(sink_queue)),
    ));
    let Some(player) = cleanup.player.as_deref() else {
        return Err("Spotify player failed to initialize.".to_string());
    };
    let mut event_rx = player.get_player_event_channel();

    let (start_playing, mut initial_base_secs) = {
        let mut state = lock_unpoison(&shared.state);
        if !shared.is_current(generation) {
            return Ok(());
        }
        let start_playing = state.desired_playing && state.status != PlaybackStatus::Paused;
        let start_secs = if let Some((target, _)) = state.pending_seek.take() {
            state.base_secs = target;
            state.fallback_position_secs = target;
            state.heard_offset_frames = 0;
            target
        } else {
            0.0
        };
        (start_playing, start_secs)
    };

    if !start_playing {
        pcm_queue.set_paused_drop(true);
    }
    let mut event_tracker = SpotifyEventTracker {
        issued_loads: 1,
        ..SpotifyEventTracker::default()
    };
    player.load(uri.clone(), start_playing, secs_to_ms(initial_base_secs));

    let mut librespot_state = if start_playing {
        LibrespotState::Playing
    } else {
        LibrespotState::Paused
    };
    let mut track_eof = false;

    let mut output: Option<ActiveAudioOutput> = None;
    let mut local_output_epoch: u64 = 0;
    let mut resume_seek_secs: Option<f64> = None;
    let mut has_decoded_audio = false;
    let mut last_ui_wake = Instant::now();
    let mut eq_processor: Option<eq::EqProcessor> = None;
    let mut eq_version: u64 = 0;

    'session: loop {
        if !shared.is_current(generation) || pcm_queue.is_closed() {
            break 'session;
        }

        let polled = poll_player_events(shared, generation, &mut event_rx, &mut event_tracker)?;
        if polled.ended {
            track_eof = true;
            librespot_state = LibrespotState::Ended;
        }

        if output.is_some() && shared.is_output_stale(generation, local_output_epoch) {
            pcm_queue.set_paused_drop(true);
            if librespot_state == LibrespotState::Playing {
                player.pause();
                librespot_state = LibrespotState::Paused;
            }
            if !handle_detached_output(shared, generation, &mut output, &mut resume_seek_secs) {
                break 'session;
            }
            continue 'session;
        }

        if let Some((target_secs, seek_seq)) = take_pending_seek(shared) {
            match seek_spotify_player(
                shared,
                generation,
                player,
                &uri,
                &pcm_queue,
                &mut event_rx,
                &mut event_tracker,
                &mut librespot_state,
                &mut track_eof,
                &mut eq_processor,
                output.as_ref().map(|out| (out, local_output_epoch)),
                target_secs,
                Some(seek_seq),
            )? {
                SpotifySeekOutcome::Completed { actual_secs, .. } => {
                    initial_base_secs = actual_secs;
                    resume_seek_secs = None;
                    last_ui_wake = Instant::now();
                }
                SpotifySeekOutcome::Superseded => {
                    resume_seek_secs = None;
                    continue 'session;
                }
                SpotifySeekOutcome::OutputDetached(actual_secs) => {
                    initial_base_secs = actual_secs;
                    resume_seek_secs = None;
                    if !handle_detached_output(
                        shared,
                        generation,
                        &mut output,
                        &mut resume_seek_secs,
                    ) {
                        break 'session;
                    }
                    continue 'session;
                }
                SpotifySeekOutcome::Cancelled => break 'session,
            }

            if output.is_some() && shared.is_output_stale(generation, local_output_epoch) {
                pcm_queue.set_paused_drop(true);
                if librespot_state == LibrespotState::Playing {
                    player.pause();
                    librespot_state = LibrespotState::Paused;
                }
                if !handle_detached_output(shared, generation, &mut output, &mut resume_seek_secs) {
                    break 'session;
                }
                continue 'session;
            }
        }

        if shared.is_paused(generation) {
            let was_playing = librespot_state == LibrespotState::Playing;
            pcm_queue.set_paused_drop(true);
            if was_playing {
                player.pause();
                librespot_state = LibrespotState::Paused;
            }
            if !park_while_paused(
                shared,
                generation,
                &mut output,
                &mut resume_seek_secs,
                was_playing,
            ) {
                break 'session;
            }
            continue 'session;
        }

        if let Some(resume_pos) = resume_seek_secs.take() {
            match seek_spotify_player(
                shared,
                generation,
                player,
                &uri,
                &pcm_queue,
                &mut event_rx,
                &mut event_tracker,
                &mut librespot_state,
                &mut track_eof,
                &mut eq_processor,
                output.as_ref().map(|out| (out, local_output_epoch)),
                resume_pos,
                None,
            )? {
                SpotifySeekOutcome::Completed { actual_secs, .. } => {
                    initial_base_secs = actual_secs;
                    last_ui_wake = Instant::now();
                }
                SpotifySeekOutcome::Superseded => continue 'session,
                SpotifySeekOutcome::OutputDetached(actual_secs) => {
                    initial_base_secs = actual_secs;
                    if !handle_detached_output(
                        shared,
                        generation,
                        &mut output,
                        &mut resume_seek_secs,
                    ) {
                        break 'session;
                    }
                    continue 'session;
                }
                SpotifySeekOutcome::Cancelled => break 'session,
            }
        } else if librespot_state == LibrespotState::Paused {
            pcm_queue.set_paused_drop(false);
            pcm_queue.flush();
            player.play();
            librespot_state = LibrespotState::Playing;
        }

        let next_pcm = if track_eof {
            pcm_queue.try_pop()
        } else {
            match pcm_queue.pop_timeout(PCM_POP_TIMEOUT) {
                PcmPop::Samples(samples) => Some(samples),
                PcmPop::Timeout => {
                    if let Some(ref out) = output {
                        let outcome = match inspect_output_events(shared, out) {
                            OutputEventOutcome::None
                                if matches!(out.state(), rune::AudioOutputState::DeviceLost(_)) =>
                            {
                                OutputEventOutcome::DeviceLost
                            }
                            other => other,
                        };
                        match outcome {
                            OutputEventOutcome::None => {
                                maybe_wake_playing_ui(shared, &mut last_ui_wake);
                            }
                            OutputEventOutcome::Paused => {
                                pcm_queue.set_paused_drop(true);
                                if librespot_state == LibrespotState::Playing {
                                    player.pause();
                                    librespot_state = LibrespotState::Paused;
                                }
                                if !park_while_paused(
                                    shared,
                                    generation,
                                    &mut output,
                                    &mut resume_seek_secs,
                                    true,
                                ) {
                                    break 'session;
                                }
                            }
                            OutputEventOutcome::DeviceLost => {
                                match recover_spotify_device_lost(
                                    shared,
                                    generation,
                                    player,
                                    &uri,
                                    &pcm_queue,
                                    &mut event_rx,
                                    &mut event_tracker,
                                    &mut librespot_state,
                                    &mut track_eof,
                                    &mut eq_processor,
                                    &mut output,
                                )? {
                                    SpotifyDeviceLostOutcome::Reopened {
                                        output: reopened,
                                        epoch,
                                        base_secs,
                                    } => {
                                        output = Some(reopened);
                                        local_output_epoch = epoch;
                                        initial_base_secs = base_secs;
                                        last_ui_wake = Instant::now();
                                    }
                                    SpotifyDeviceLostOutcome::OutputDetached(pos) => {
                                        resume_seek_secs = Some(pos);
                                    }
                                    SpotifyDeviceLostOutcome::SeekRequested => {
                                        resume_seek_secs = None;
                                    }
                                    SpotifyDeviceLostOutcome::Paused(pos) => {
                                        resume_seek_secs = Some(pos);
                                        shared.wait_while_paused(generation);
                                    }
                                    SpotifyDeviceLostOutcome::Cancelled => break 'session,
                                }
                            }
                        }
                    }
                    if event_tracker.event_channel_closed {
                        if !shared.is_current(generation) || pcm_queue.is_closed() {
                            break 'session;
                        }
                        return Err("Spotify playback stopped unexpectedly.".to_string());
                    }
                    continue 'session;
                }
                PcmPop::Closed => break 'session,
            }
        };

        let Some(mut pcm) = next_pcm else {
            if output.is_some() && shared.is_output_stale(generation, local_output_epoch) {
                pcm_queue.set_paused_drop(true);
                if !handle_detached_output(shared, generation, &mut output, &mut resume_seek_secs) {
                    break 'session;
                }
                continue 'session;
            }
            let Some(out) = output.clone() else {
                if has_decoded_audio {
                    mark_track_ended(shared, generation, track_id);
                    if !wait_after_ended(shared, generation) {
                        break 'session;
                    }
                    continue 'session;
                }
                return Err(format!("decoded zero Spotify audio frames for {track_id}"));
            };
            if !shared.is_current(generation) {
                break 'session;
            }
            match drain_sync_delay_tail(
                shared,
                generation,
                &out,
                local_output_epoch,
                SPOTIFY_SAMPLE_RATE,
                SPOTIFY_CHANNELS,
                &mut last_ui_wake,
            )? {
                PushResult::Pushed => {}
                PushResult::SeekRequested => continue 'session,
                PushResult::Paused => {
                    pcm_queue.set_paused_drop(true);
                    if !park_while_paused(
                        shared,
                        generation,
                        &mut output,
                        &mut resume_seek_secs,
                        true,
                    ) {
                        break 'session;
                    }
                    continue 'session;
                }
                PushResult::OutputDetached => {
                    pcm_queue.set_paused_drop(true);
                    if !handle_detached_output(
                        shared,
                        generation,
                        &mut output,
                        &mut resume_seek_secs,
                    ) {
                        break 'session;
                    }
                    continue 'session;
                }
                PushResult::DeviceLost => {
                    match recover_spotify_device_lost(
                        shared,
                        generation,
                        player,
                        &uri,
                        &pcm_queue,
                        &mut event_rx,
                        &mut event_tracker,
                        &mut librespot_state,
                        &mut track_eof,
                        &mut eq_processor,
                        &mut output,
                    )? {
                        SpotifyDeviceLostOutcome::Reopened {
                            output: reopened,
                            epoch,
                            base_secs,
                        } => {
                            output = Some(reopened);
                            local_output_epoch = epoch;
                            initial_base_secs = base_secs;
                            last_ui_wake = Instant::now();
                            continue 'session;
                        }
                        SpotifyDeviceLostOutcome::OutputDetached(pos) => {
                            resume_seek_secs = Some(pos);
                            continue 'session;
                        }
                        SpotifyDeviceLostOutcome::SeekRequested => {
                            resume_seek_secs = None;
                            continue 'session;
                        }
                        SpotifyDeviceLostOutcome::Paused(pos) => {
                            resume_seek_secs = Some(pos);
                            shared.wait_while_paused(generation);
                            continue 'session;
                        }
                        SpotifyDeviceLostOutcome::Cancelled => break 'session,
                    }
                }
                PushResult::Cancelled => break 'session,
            }
            out.finish();

            match wait_for_drain(shared, generation, &out, local_output_epoch, &mut last_ui_wake)? {
                DrainResult::Ended => {
                    release_audio_output(output.take());
                    mark_track_ended(shared, generation, track_id);
                    if !wait_after_ended(shared, generation) {
                        break 'session;
                    }
                    continue 'session;
                }
                DrainResult::SeekRequested => continue 'session,
                DrainResult::Paused => {
                    pcm_queue.set_paused_drop(true);
                    if !park_while_paused(
                        shared,
                        generation,
                        &mut output,
                        &mut resume_seek_secs,
                        true,
                    ) {
                        break 'session;
                    }
                    continue 'session;
                }
                DrainResult::OutputDetached => {
                    pcm_queue.set_paused_drop(true);
                    if !handle_detached_output(
                        shared,
                        generation,
                        &mut output,
                        &mut resume_seek_secs,
                    ) {
                        break 'session;
                    }
                    continue 'session;
                }
                DrainResult::DeviceLost => {
                    match recover_spotify_device_lost(
                        shared,
                        generation,
                        player,
                        &uri,
                        &pcm_queue,
                        &mut event_rx,
                        &mut event_tracker,
                        &mut librespot_state,
                        &mut track_eof,
                        &mut eq_processor,
                        &mut output,
                    )? {
                        SpotifyDeviceLostOutcome::Reopened {
                            output: reopened,
                            epoch,
                            base_secs,
                        } => {
                            output = Some(reopened);
                            local_output_epoch = epoch;
                            initial_base_secs = base_secs;
                            last_ui_wake = Instant::now();
                            continue 'session;
                        }
                        SpotifyDeviceLostOutcome::OutputDetached(pos) => {
                            resume_seek_secs = Some(pos);
                            continue 'session;
                        }
                        SpotifyDeviceLostOutcome::SeekRequested => {
                            resume_seek_secs = None;
                            continue 'session;
                        }
                        SpotifyDeviceLostOutcome::Paused(pos) => {
                            resume_seek_secs = Some(pos);
                            shared.wait_while_paused(generation);
                            continue 'session;
                        }
                        SpotifyDeviceLostOutcome::Cancelled => break 'session,
                    }
                }
                DrainResult::Cancelled => break 'session,
            }
        };

        has_decoded_audio = true;

        if !shared.is_current(generation) || pcm_queue.is_closed() {
            break 'session;
        }

        if shared.is_paused(generation) {
            pcm_queue.set_paused_drop(true);
            if librespot_state == LibrespotState::Playing {
                player.pause();
                librespot_state = LibrespotState::Paused;
            }
            if !park_while_paused(shared, generation, &mut output, &mut resume_seek_secs, true) {
                break 'session;
            }
            continue 'session;
        }

        if output.is_some() && shared.is_output_stale(generation, local_output_epoch) {
            pcm_queue.set_paused_drop(true);
            if librespot_state == LibrespotState::Playing {
                player.pause();
                librespot_state = LibrespotState::Paused;
            }
            if !handle_detached_output(shared, generation, &mut output, &mut resume_seek_secs) {
                break 'session;
            }
            continue 'session;
        }

        if output.is_none() {
            match open_and_attach_output(
                shared,
                generation,
                SPOTIFY_SAMPLE_RATE,
                SPOTIFY_CHANNELS,
                initial_base_secs,
            ) {
                Ok(OpenOutputResult::Opened(out, epoch)) => {
                    output = Some(out);
                    local_output_epoch = epoch;
                    last_ui_wake = Instant::now();
                }
                Ok(OpenOutputResult::Paused) => {
                    pcm_queue.set_paused_drop(true);
                    if librespot_state == LibrespotState::Playing {
                        player.pause();
                        librespot_state = LibrespotState::Paused;
                    }
                    if !park_while_paused(
                        shared,
                        generation,
                        &mut output,
                        &mut resume_seek_secs,
                        true,
                    ) {
                        break 'session;
                    }
                    continue 'session;
                }
                Ok(OpenOutputResult::Cancelled) => break 'session,
                Err(_) => {
                    match recover_spotify_device_lost(
                        shared,
                        generation,
                        player,
                        &uri,
                        &pcm_queue,
                        &mut event_rx,
                        &mut event_tracker,
                        &mut librespot_state,
                        &mut track_eof,
                        &mut eq_processor,
                        &mut output,
                    )? {
                        SpotifyDeviceLostOutcome::Reopened {
                            output: reopened,
                            epoch,
                            base_secs,
                        } => {
                            output = Some(reopened);
                            local_output_epoch = epoch;
                            initial_base_secs = base_secs;
                            last_ui_wake = Instant::now();
                            continue 'session;
                        }
                        SpotifyDeviceLostOutcome::OutputDetached(pos) => {
                            resume_seek_secs = Some(pos);
                            continue 'session;
                        }
                        SpotifyDeviceLostOutcome::SeekRequested => {
                            resume_seek_secs = None;
                            continue 'session;
                        }
                        SpotifyDeviceLostOutcome::Paused(pos) => {
                            resume_seek_secs = Some(pos);
                            shared.wait_while_paused(generation);
                            continue 'session;
                        }
                        SpotifyDeviceLostOutcome::Cancelled => break 'session,
                    }
                }
            }
        }

        let Some(ref out) = output else {
            break 'session;
        };

        let eq_channels = usize::from(SPOTIFY_CHANNELS.max(1));
        match eq_processor.as_mut() {
            Some(eq) => {
                eq.reconfigure(SPOTIFY_SAMPLE_RATE as f32, eq_channels);
                let current_eq_version = shared.eq.version();
                if current_eq_version != eq_version {
                    eq_version = current_eq_version;
                    eq.update_target(&shared.eq.get());
                }
            }
            None => {
                eq_version = shared.eq.version();
                let settings = shared.eq.get();
                eq_processor = Some(eq::EqProcessor::new(
                    SPOTIFY_SAMPLE_RATE as f32,
                    eq_channels,
                    &settings,
                ));
            }
        }
        if let Some(ref mut eq) = eq_processor {
            eq.process_interleaved(&mut pcm);
        }

        match push_pcm_with_backpressure(
            shared,
            generation,
            out,
            local_output_epoch,
            &pcm,
            SPOTIFY_SAMPLE_RATE,
            SPOTIFY_CHANNELS,
            &mut last_ui_wake,
        )? {
            PushResult::Pushed => {}
            PushResult::SeekRequested => continue 'session,
            PushResult::Paused => {
                pcm_queue.set_paused_drop(true);
                if librespot_state == LibrespotState::Playing {
                    player.pause();
                    librespot_state = LibrespotState::Paused;
                }
                if !park_while_paused(shared, generation, &mut output, &mut resume_seek_secs, true)
                {
                    break 'session;
                }
                continue 'session;
            }
            PushResult::OutputDetached => {
                pcm_queue.set_paused_drop(true);
                if librespot_state == LibrespotState::Playing {
                    player.pause();
                    librespot_state = LibrespotState::Paused;
                }
                if !handle_detached_output(shared, generation, &mut output, &mut resume_seek_secs) {
                    break 'session;
                }
                continue 'session;
            }
            PushResult::DeviceLost => {
                match recover_spotify_device_lost(
                    shared,
                    generation,
                    player,
                    &uri,
                    &pcm_queue,
                    &mut event_rx,
                    &mut event_tracker,
                    &mut librespot_state,
                    &mut track_eof,
                    &mut eq_processor,
                    &mut output,
                )? {
                    SpotifyDeviceLostOutcome::Reopened {
                        output: reopened,
                        epoch,
                        base_secs,
                    } => {
                        output = Some(reopened);
                        local_output_epoch = epoch;
                        initial_base_secs = base_secs;
                        last_ui_wake = Instant::now();
                        continue 'session;
                    }
                    SpotifyDeviceLostOutcome::OutputDetached(pos) => {
                        resume_seek_secs = Some(pos);
                        continue 'session;
                    }
                    SpotifyDeviceLostOutcome::SeekRequested => {
                        resume_seek_secs = None;
                        continue 'session;
                    }
                    SpotifyDeviceLostOutcome::Paused(pos) => {
                        resume_seek_secs = Some(pos);
                        shared.wait_while_paused(generation);
                        continue 'session;
                    }
                    SpotifyDeviceLostOutcome::Cancelled => break 'session,
                }
            }
            PushResult::Cancelled => break 'session,
        }
    }

    pcm_queue.close();
    finish_session_output(
        shared,
        generation,
        output,
        local_output_epoch,
        SPOTIFY_SAMPLE_RATE,
        SPOTIFY_CHANNELS,
    );

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f64::consts::TAU;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread;

    #[test]
    fn pcm_queue_push_pop_preserves_order_and_times_out_when_empty() {
        let queue = SpotifyPcmQueue::with_capacity(4);
        assert_eq!(queue.pop_timeout(Duration::from_millis(5)), PcmPop::Timeout);

        assert!(queue.push(vec![0.1, -0.1]));
        assert!(queue.push(vec![0.2, -0.2]));

        assert_eq!(
            queue.pop_timeout(Duration::from_millis(50)),
            PcmPop::Samples(vec![0.1, -0.1])
        );
        assert_eq!(
            queue.pop_timeout(Duration::from_millis(50)),
            PcmPop::Samples(vec![0.2, -0.2])
        );
        assert_eq!(queue.pop_timeout(Duration::from_millis(5)), PcmPop::Timeout);
    }

    #[test]
    fn pcm_queue_backpressure_blocks_producer_until_consumer_pops() {
        let queue = Arc::new(SpotifyPcmQueue::with_capacity(2));
        assert!(queue.push(vec![1.0, 1.0]));
        assert!(queue.push(vec![2.0, 2.0]));

        let pushed_third = Arc::new(AtomicBool::new(false));
        let producer_queue = Arc::clone(&queue);
        let producer_flag = Arc::clone(&pushed_third);
        let producer = thread::spawn(move || {
            let ok = producer_queue.push(vec![3.0, 3.0]);
            producer_flag.store(true, Ordering::Release);
            ok
        });

        thread::sleep(Duration::from_millis(30));
        assert!(
            !pushed_third.load(Ordering::Acquire),
            "producer should remain blocked while queue is at capacity"
        );

        assert_eq!(
            queue.pop_timeout(Duration::from_millis(100)),
            PcmPop::Samples(vec![1.0, 1.0])
        );
        assert!(producer.join().expect("producer thread panicked"));
        assert!(pushed_third.load(Ordering::Acquire));

        assert_eq!(
            queue.pop_timeout(Duration::from_millis(100)),
            PcmPop::Samples(vec![2.0, 2.0])
        );
        assert_eq!(
            queue.pop_timeout(Duration::from_millis(100)),
            PcmPop::Samples(vec![3.0, 3.0])
        );
    }

    #[test]
    fn pcm_queue_flush_drains_and_drops_blocked_stale_packet() {
        let queue = Arc::new(SpotifyPcmQueue::with_capacity(2));
        assert!(queue.push(vec![1.0, 1.0]));
        assert!(queue.push(vec![2.0, 2.0]));

        let producer_queue = Arc::clone(&queue);
        let producer = thread::spawn(move || producer_queue.push(vec![99.0, 99.0]));

        thread::sleep(Duration::from_millis(25));
        queue.flush();

        assert!(
            producer.join().expect("producer thread panicked"),
            "flush should unblock producer without closing the queue"
        );
        assert_eq!(
            queue.pop_timeout(Duration::from_millis(10)),
            PcmPop::Timeout,
            "flushed stale packet must not leak into post-flush stream"
        );

        assert!(queue.push(vec![4.0, 4.0]));
        assert_eq!(
            queue.pop_timeout(Duration::from_millis(50)),
            PcmPop::Samples(vec![4.0, 4.0])
        );
    }

    #[test]
    fn pcm_queue_close_unblocks_blocked_producer_and_signals_sink_error() {
        let queue = Arc::new(SpotifyPcmQueue::with_capacity(1));
        assert!(queue.push(vec![0.5, 0.5]));

        let producer_queue = Arc::clone(&queue);
        let producer = thread::spawn(move || {
            let mut sink = RuneSpotifySink::new(producer_queue);
            let mut converter = Converter::new(None);
            sink.write(AudioPacket::Samples(vec![0.25, -0.25]), &mut converter)
        });

        thread::sleep(Duration::from_millis(25));
        queue.close();

        let write_result = producer.join().expect("producer thread panicked");
        assert!(
            matches!(write_result, Err(SinkError::NotConnected(_))),
            "closed queue should cause Sink::write to return NotConnected"
        );
        assert_eq!(queue.pop_timeout(Duration::from_millis(50)), PcmPop::Closed);
    }

    #[test]
    fn spotify_sink_converts_f64_to_f32_and_runs_through_eq_processor() {
        let queue = Arc::new(SpotifyPcmQueue::new());
        let mut sink = RuneSpotifySink::new(Arc::clone(&queue));
        let mut converter = Converter::new(None);

        let frames = 2048usize;
        let freq_hz = 1000.0f64;
        let sample_rate = f64::from(SPOTIFY_SAMPLE_RATE);
        let mut raw_f64 = Vec::with_capacity(frames * usize::from(SPOTIFY_CHANNELS));
        for i in 0..frames {
            let sample = 0.25 * (TAU * freq_hz * (i as f64) / sample_rate).sin();
            raw_f64.push(sample);
            raw_f64.push(-sample);
        }
        // Verify non-finite values are sanitized to 0.0 instead of poisoning the EQ biquads.
        raw_f64[0] = f64::NAN;
        raw_f64[1] = f64::INFINITY;

        sink.start().expect("sink start should succeed");
        sink.write(AudioPacket::Samples(raw_f64.clone()), &mut converter)
            .expect("sink write should succeed");
        sink.stop().expect("sink stop should succeed");

        let PcmPop::Samples(mut pcm) = queue.pop_timeout(Duration::from_millis(50)) else {
            panic!("expected PCM samples from SpotifyPcmQueue");
        };
        assert_eq!(pcm.len(), frames * usize::from(SPOTIFY_CHANNELS));
        assert_eq!(pcm[0], 0.0);
        assert_eq!(pcm[1], 0.0);
        assert!((pcm[2] - raw_f64[2] as f32).abs() < 1e-6);

        let dry_rms = rms_tail(&pcm);

        let mut bands = [0.0f32; eq::EQ_BAND_COUNT];
        bands[5] = 6.0; // +6 dB at 1 kHz
        let settings = eq::EqSettings {
            enabled: true,
            preset: eq::EqPreset::Custom,
            preamp_db: 0.0,
            bands,
        };
        let mut eq_proc = eq::EqProcessor::new(
            SPOTIFY_SAMPLE_RATE as f32,
            usize::from(SPOTIFY_CHANNELS),
            &settings,
        );
        eq_proc.process_interleaved(&mut pcm);

        assert!(pcm.iter().all(|s| s.is_finite()));
        let wet_rms = rms_tail(&pcm);
        assert!(
            wet_rms > dry_rms * 1.5,
            "expected +6 dB 1 kHz boost on 44.1 kHz stereo Spotify PCM (dry={dry_rms}, wet={wet_rms})"
        );
    }

    #[test]
    fn parse_spotify_track_uri_accepts_bare_id_and_full_uri() {
        let bare = parse_spotify_track_uri("5sWHDYs0csV6RS48xBl0tH")
            .expect("bare track ID should parse");
        let full = parse_spotify_track_uri("spotify:track:5sWHDYs0csV6RS48xBl0tH")
            .expect("full track URI should parse");
        assert_eq!(bare, full);

        assert!(parse_spotify_track_uri("").is_err());
        assert!(parse_spotify_track_uri("   ").is_err());
        assert!(parse_spotify_track_uri("spotify:album:5sWHDYs0csV6RS48xBl0tH").is_err());
    }

    fn rms_tail(samples: &[f32]) -> f32 {
        let tail = &samples[samples.len() / 2..];
        let sum_sq: f64 = tail.iter().map(|&s| f64::from(s) * f64::from(s)).sum();
        (sum_sq / (tail.len().max(1) as f64)).sqrt() as f32
    }
}
