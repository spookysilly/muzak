#![forbid(unsafe_code)]

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, TryLockError};

use librespot_core::SpotifyUri;
use librespot_playback::audio_backend::{Sink, SinkError, SinkResult};
use librespot_playback::config::{Bitrate, PlayerConfig};
use librespot_playback::convert::Converter;
use librespot_playback::decoder::AudioPacket;
use librespot_playback::mixer::NoOpVolume;
use librespot_playback::player::{Player, PlayerEvent, PlayerEventChannel};
use muzak_core::models::AudioQuality;
use muzak_core::spotify::SpotifyClient;
use serde::Serialize;

pub const SPOTIFY_SAMPLE_RATE: u32 = librespot_playback::SAMPLE_RATE;
pub const SPOTIFY_CHANNELS: u16 = librespot_playback::NUM_CHANNELS as u16;

// 4 seconds of stereo f32 PCM pre-allocated once per stream (352,800 samples).
const RING_BUFFER_SECONDS: usize = 4;
const DEFAULT_RING_BUFFER_CAPACITY: usize =
    SPOTIFY_SAMPLE_RATE as usize * SPOTIFY_CHANNELS as usize * RING_BUFFER_SECONDS;

pub const PCM_READ_EOF: i32 = -1;
pub const PCM_READ_ERROR: i32 = -2;

// Lightweight reader slot for the real-time CoreAudio render thread. Holding only
// `Arc<SpotifyRingBuffer>` (and borrowing it under `try_lock` without cloning) guarantees
// `muzak_ios_spotify_read_pcm` never drops `IosRuntime`, `SpotifyStreamPlayer`, or the ring
// buffer on the audio thread during concurrent stop/shutdown.
static ACTIVE_PCM_READER: Mutex<Option<Arc<SpotifyRingBuffer>>> = Mutex::new(None);

pub(crate) fn set_active_pcm_reader(ring: Arc<SpotifyRingBuffer>) {
    let previous = lock_unpoison(&ACTIVE_PCM_READER).replace(ring);
    drop(previous);
}

pub(crate) fn clear_active_pcm_reader() {
    let previous = lock_unpoison(&ACTIVE_PCM_READER).take();
    drop(previous);
}

pub(crate) fn clear_active_pcm_reader_if(ring: &Arc<SpotifyRingBuffer>) {
    let previous = {
        let mut guard = lock_unpoison(&ACTIVE_PCM_READER);
        if guard.as_ref().is_some_and(|active| Arc::ptr_eq(active, ring)) {
            guard.take()
        } else {
            None
        }
    };
    drop(previous);
}

pub fn read_active_spotify_pcm(out: &mut [f32]) -> i32 {
    if out.is_empty() {
        return 0;
    }
    let guard = match ACTIVE_PCM_READER.try_lock() {
        Ok(guard) => guard,
        Err(TryLockError::Poisoned(err)) => err.into_inner(),
        Err(TryLockError::WouldBlock) => return 0,
    };
    match guard.as_ref() {
        Some(ring) => ring.read_nonblocking(out),
        None => PCM_READ_EOF,
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SpotifyLoadInfo {
    pub track_id: String,
    pub sample_rate: u32,
    pub channels: u16,
    pub codec: String,
    pub bitrate_kbps: u32,
    pub duration_ms: u32,
}

struct RingBufferInner {
    buf: Box<[f32]>,
    head: usize,
    len: usize,
    eof: bool,
    closed: bool,
    has_error: bool,
    flush_generation: u64,
}

pub struct SpotifyRingBuffer {
    inner: Mutex<RingBufferInner>,
    not_full: Condvar,
    paused: AtomicBool,
    seek_gen: AtomicU64,
}

impl SpotifyRingBuffer {
    pub fn new() -> Self {
        Self::with_capacity(DEFAULT_RING_BUFFER_CAPACITY)
    }

    pub fn with_capacity(capacity: usize) -> Self {
        let cap = capacity.max(usize::from(SPOTIFY_CHANNELS).max(1));
        Self {
            inner: Mutex::new(RingBufferInner {
                buf: vec![0.0f32; cap].into_boxed_slice(),
                head: 0,
                len: 0,
                eof: false,
                closed: false,
                has_error: false,
                flush_generation: 0,
            }),
            not_full: Condvar::new(),
            paused: AtomicBool::new(false),
            seek_gen: AtomicU64::new(0),
        }
    }

    pub fn seek_gen(&self) -> u64 {
        self.seek_gen.load(Ordering::Acquire)
    }

    pub fn advance_seek_gen(&self) -> u64 {
        let next = self.seek_gen.fetch_add(1, Ordering::AcqRel).wrapping_add(1);
        // Wake any producer blocked waiting for ring space so it observes the new generation
        // immediately and yields back to the librespot command loop.
        {
            let mut guard = lock_unpoison(&self.inner);
            guard.flush_generation = guard.flush_generation.wrapping_add(1);
        }
        self.not_full.notify_all();
        next
    }

    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::Acquire)
    }

    pub fn set_paused(&self, paused: bool) {
        self.paused.store(paused, Ordering::Release);
    }

    pub fn push_f64_samples(&self, samples: &[f64], packet_gen: u64) -> bool {
        if samples.is_empty() {
            return !lock_unpoison(&self.inner).closed;
        }
        if packet_gen < self.seek_gen.load(Ordering::Acquire) {
            return true;
        }

        let mut offset = 0usize;
        while offset < samples.len() {
            let mut guard = lock_unpoison(&self.inner);
            if guard.closed {
                return false;
            }
            if packet_gen < self.seek_gen.load(Ordering::Acquire) {
                return true;
            }
            let start_flush_gen = guard.flush_generation;
            while guard.len >= guard.buf.len()
                && !guard.closed
                && guard.flush_generation == start_flush_gen
                && packet_gen >= self.seek_gen.load(Ordering::Acquire)
            {
                guard = self
                    .not_full
                    .wait(guard)
                    .unwrap_or_else(PoisonError::into_inner);
            }
            if guard.closed {
                return false;
            }
            if guard.flush_generation != start_flush_gen
                || packet_gen < self.seek_gen.load(Ordering::Acquire)
            {
                return true;
            }

            let cap = guard.buf.len();
            let free = cap - guard.len;
            let to_write = free.min(samples.len() - offset);
            let mut tail = (guard.head + guard.len) % cap;
            for &s in &samples[offset..offset + to_write] {
                let v = s as f32;
                guard.buf[tail] = if v.is_finite() { v } else { 0.0 };
                tail += 1;
                if tail == cap {
                    tail = 0;
                }
            }
            guard.len += to_write;
            offset += to_write;
        }
        true
    }

    pub fn read_nonblocking(&self, out: &mut [f32]) -> i32 {
        if out.is_empty() {
            return 0;
        }

        let mut guard = match self.inner.try_lock() {
            Ok(guard) => guard,
            Err(TryLockError::Poisoned(err)) => err.into_inner(),
            Err(TryLockError::WouldBlock) => return 0,
        };

        if guard.closed {
            return if guard.has_error {
                PCM_READ_ERROR
            } else {
                PCM_READ_EOF
            };
        }

        if self.paused.load(Ordering::Acquire) {
            return 0;
        }

        if guard.len > 0 {
            // Keep stereo interleaved L/R frames aligned when the caller provides at least one frame.
            let channels = usize::from(SPOTIFY_CHANNELS).max(1);
            let max_samples = if out.len() >= channels {
                out.len() - (out.len() % channels)
            } else {
                out.len()
            };
            let available = if guard.len >= channels && out.len() >= channels {
                guard.len - (guard.len % channels)
            } else {
                guard.len
            };
            let to_read = available.min(max_samples);
            if to_read == 0 {
                return 0;
            }

            let cap = guard.buf.len();
            let head = guard.head;
            let first = to_read.min(cap - head);
            out[..first].copy_from_slice(&guard.buf[head..head + first]);
            let second = to_read - first;
            if second > 0 {
                out[first..to_read].copy_from_slice(&guard.buf[..second]);
            }
            guard.head = (head + to_read) % cap;
            guard.len -= to_read;

            drop(guard);
            self.not_full.notify_one();
            return i32::try_from(to_read).unwrap_or(i32::MAX);
        }

        if guard.has_error {
            return PCM_READ_ERROR;
        }
        if guard.eof {
            return PCM_READ_EOF;
        }
        0
    }

    pub fn flush(&self) {
        {
            let mut guard = lock_unpoison(&self.inner);
            guard.head = 0;
            guard.len = 0;
            guard.eof = false;
            guard.has_error = false;
            guard.flush_generation = guard.flush_generation.wrapping_add(1);
        }
        self.not_full.notify_all();
    }

    pub fn mark_eof(&self) {
        let mut guard = lock_unpoison(&self.inner);
        guard.eof = true;
    }

    pub fn mark_error(&self) {
        {
            let mut guard = lock_unpoison(&self.inner);
            guard.has_error = true;
            guard.closed = true;
            guard.head = 0;
            guard.len = 0;
            guard.flush_generation = guard.flush_generation.wrapping_add(1);
        }
        self.not_full.notify_all();
    }

    pub fn close(&self) {
        {
            let mut guard = lock_unpoison(&self.inner);
            guard.closed = true;
            guard.head = 0;
            guard.len = 0;
            guard.flush_generation = guard.flush_generation.wrapping_add(1);
        }
        self.not_full.notify_all();
    }
}

impl Default for SpotifyRingBuffer {
    fn default() -> Self {
        Self::new()
    }
}

struct IosSpotifySink {
    ring: Arc<SpotifyRingBuffer>,
    write_gen: u64,
}

impl IosSpotifySink {
    fn new(ring: Arc<SpotifyRingBuffer>) -> Self {
        let write_gen = ring.seek_gen();
        Self { ring, write_gen }
    }
}

impl Sink for IosSpotifySink {
    fn start(&mut self) -> SinkResult<()> {
        self.write_gen = self.ring.seek_gen();
        Ok(())
    }

    fn stop(&mut self) -> SinkResult<()> {
        // With `gapless: false`, librespot calls `stop()` before reloading on seek and before
        // pausing. Preserve buffered samples while paused; clear stale samples on seek/reload.
        if !self.ring.is_paused() {
            self.ring.flush();
        }
        Ok(())
    }

    fn write(&mut self, packet: AudioPacket, _converter: &mut Converter) -> SinkResult<()> {
        match packet {
            AudioPacket::Samples(samples) => {
                if samples.is_empty() {
                    return Ok(());
                }
                if self.ring.push_f64_samples(&samples, self.write_gen) {
                    Ok(())
                } else {
                    Err(SinkError::NotConnected("spotify sink closed".to_string()))
                }
            }
            AudioPacket::Raw(_) => Ok(()),
        }
    }
}

struct ControlState {
    player: Option<Arc<Player>>,
}

pub struct SpotifyStreamPlayer {
    uri: SpotifyUri,
    ring: Arc<SpotifyRingBuffer>,
    control: Mutex<ControlState>,
    duration_ms: Arc<AtomicU32>,
    issued_loads: Arc<AtomicU64>,
    stopped: AtomicBool,
}

impl SpotifyStreamPlayer {
    pub fn load(
        spotify_client: &SpotifyClient,
        rt_handle: &tokio::runtime::Handle,
        track_id: &str,
        quality: AudioQuality,
        start_position_ms: u32,
    ) -> Result<(Arc<Self>, SpotifyLoadInfo), String> {
        let (canonical_id, uri) = parse_spotify_track_uri(track_id)?;
        let session = spotify_client.ensure_session()?;

        let (bitrate, bitrate_kbps) = match quality {
            AudioQuality::Best => (Bitrate::Bitrate320, 320),
            AudioQuality::High => (Bitrate::Bitrate160, 160),
            AudioQuality::Standard => (Bitrate::Bitrate96, 96),
        };

        let ring = Arc::new(SpotifyRingBuffer::new());
        let config = PlayerConfig {
            bitrate,
            gapless: false,
            normalisation: true,
            passthrough: false,
            position_update_interval: None,
            ..PlayerConfig::default()
        };

        let sink_ring = Arc::clone(&ring);
        let player = Player::new(
            config,
            session,
            Box::new(NoOpVolume),
            move || Box::new(IosSpotifySink::new(sink_ring)),
        );
        let event_rx = player.get_player_event_channel();

        let duration_ms = Arc::new(AtomicU32::new(0));
        let issued_loads = Arc::new(AtomicU64::new(1));

        spawn_event_watcher(
            rt_handle,
            event_rx,
            Arc::clone(&ring),
            Arc::clone(&duration_ms),
            Arc::clone(&issued_loads),
        );

        player.load(uri.clone(), true, start_position_ms);

        let stream = Arc::new(Self {
            uri,
            ring,
            control: Mutex::new(ControlState {
                player: Some(player),
            }),
            duration_ms: Arc::clone(&duration_ms),
            issued_loads,
            stopped: AtomicBool::new(false),
        });

        let info = SpotifyLoadInfo {
            track_id: canonical_id,
            sample_rate: SPOTIFY_SAMPLE_RATE,
            channels: SPOTIFY_CHANNELS,
            codec: "Vorbis".to_string(),
            bitrate_kbps,
            duration_ms: duration_ms.load(Ordering::Acquire),
        };

        Ok((stream, info))
    }

    pub fn ring(&self) -> Arc<SpotifyRingBuffer> {
        Arc::clone(&self.ring)
    }

    pub fn read_pcm(&self, out: &mut [f32]) -> i32 {
        if self.stopped.load(Ordering::Acquire) {
            return PCM_READ_EOF;
        }
        self.ring.read_nonblocking(out)
    }

    pub fn seek(&self, position_ms: u32) -> bool {
        let control = lock_unpoison(&self.control);
        if self.stopped.load(Ordering::Acquire) {
            return false;
        }
        let Some(player) = control.player.as_ref() else {
            return false;
        };

        self.ring.advance_seek_gen();
        self.issued_loads.fetch_add(1, Ordering::AcqRel);
        let should_play = !self.ring.is_paused();
        player.load(self.uri.clone(), should_play, position_ms);
        self.ring.flush();
        true
    }

    pub fn set_paused(&self, paused: bool) {
        let control = lock_unpoison(&self.control);
        if self.stopped.load(Ordering::Acquire) {
            return;
        }
        self.ring.set_paused(paused);
        if let Some(player) = control.player.as_ref() {
            if paused {
                player.pause();
            } else {
                player.play();
            }
        }
    }

    pub fn stop(&self) {
        self.stopped.store(true, Ordering::SeqCst);
        // Close the ring buffer before stopping or dropping Player so any blocked Sink::write
        // returns immediately and Player::drop cannot deadlock on its worker thread.
        self.ring.close();
        let player = lock_unpoison(&self.control).player.take();
        if let Some(player) = player {
            player.stop();
            drop(player);
        }
    }

    pub fn duration_ms(&self) -> u32 {
        self.duration_ms.load(Ordering::Acquire)
    }
}

impl Drop for SpotifyStreamPlayer {
    fn drop(&mut self) {
        self.stop();
    }
}

fn spawn_event_watcher(
    rt_handle: &tokio::runtime::Handle,
    mut event_rx: PlayerEventChannel,
    ring: Arc<SpotifyRingBuffer>,
    duration_ms: Arc<AtomicU32>,
    issued_loads: Arc<AtomicU64>,
) {
    rt_handle.spawn(async move {
        let mut observed_loads: u64 = 0;
        let mut latest_play_request_id: Option<u64> = None;

        while let Some(event) = event_rx.recv().await {
            match event {
                PlayerEvent::PlayRequestIdChanged { play_request_id } => {
                    observed_loads = observed_loads.saturating_add(1);
                    latest_play_request_id = Some(play_request_id);
                    if observed_loads < issued_loads.load(Ordering::Acquire) {
                        ring.flush();
                    }
                }
                PlayerEvent::TrackChanged { audio_item } => {
                    if audio_item.duration_ms > 0 {
                        duration_ms.store(audio_item.duration_ms, Ordering::Release);
                    }
                }
                PlayerEvent::Seeked {
                    play_request_id, ..
                }
                | PlayerEvent::PositionCorrection {
                    play_request_id, ..
                } if observed_loads >= issued_loads.load(Ordering::Acquire)
                    && latest_play_request_id == Some(play_request_id) =>
                {
                    ring.flush();
                }
                PlayerEvent::EndOfTrack {
                    play_request_id, ..
                } if observed_loads >= issued_loads.load(Ordering::Acquire)
                    && latest_play_request_id == Some(play_request_id) =>
                {
                    ring.mark_eof();
                }
                PlayerEvent::Unavailable {
                    play_request_id, ..
                } if observed_loads >= issued_loads.load(Ordering::Acquire)
                    && (latest_play_request_id.is_none()
                        || latest_play_request_id == Some(play_request_id)) =>
                {
                    ring.mark_error();
                }
                _ => {}
            }
        }
    });
}

pub fn parse_spotify_track_uri(track_id: &str) -> Result<(String, SpotifyUri), String> {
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
    let canonical = trimmed
        .strip_prefix("spotify:track:")
        .unwrap_or(trimmed)
        .to_string();
    Ok((canonical, uri))
}

fn lock_unpoison<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn parse_spotify_track_uri_accepts_base62_and_uri_and_rejects_invalid() {
        let (id, uri) =
            parse_spotify_track_uri("4cOdK2wGLETKBW3PvgPWqT").expect("valid base62 track id");
        assert_eq!(id, "4cOdK2wGLETKBW3PvgPWqT");
        assert!(uri.is_playable());

        let (id2, uri2) = parse_spotify_track_uri("spotify:track:4cOdK2wGLETKBW3PvgPWqT")
            .expect("valid spotify track uri");
        assert_eq!(id2, "4cOdK2wGLETKBW3PvgPWqT");
        assert!(uri2.is_playable());

        assert!(parse_spotify_track_uri("").is_err());
        assert!(parse_spotify_track_uri("   ").is_err());
        assert!(parse_spotify_track_uri("not-a-valid-spotify-id").is_err());
        assert!(parse_spotify_track_uri("spotify:album:4cOdK2wGLETKBW3PvgPWqT").is_err());
    }

    #[test]
    fn ring_buffer_partial_reads_wrap_around_and_drain_before_eof() {
        let ring = SpotifyRingBuffer::with_capacity(8);
        assert!(ring.push_f64_samples(&[0.1, 0.2, 0.3, 0.4, 0.5, 0.6], 0));

        // Odd-length buffer rounds down to whole stereo frames (2 samples).
        let mut buf = [0.0f32; 3];
        assert_eq!(ring.read_nonblocking(&mut buf), 2);
        assert!((buf[0] - 0.1).abs() < 1e-6);
        assert!((buf[1] - 0.2).abs() < 1e-6);

        // Push more to force circular wrap-around across the end of the backing slice.
        assert!(ring.push_f64_samples(&[0.7, 0.8, 0.9, 1.0], 0));
        ring.mark_eof();

        let mut buf2 = [0.0f32; 8];
        assert_eq!(ring.read_nonblocking(&mut buf2), 8);
        let expected = [0.3f32, 0.4, 0.5, 0.6, 0.7, 0.8, 0.9, 1.0];
        for (actual, exp) in buf2.iter().zip(expected.iter()) {
            assert!((actual - exp).abs() < 1e-6);
        }

        // Once drained, EOF is reported immediately.
        assert_eq!(ring.read_nonblocking(&mut buf2), PCM_READ_EOF);
    }

    #[test]
    fn ring_buffer_read_is_nonblocking_when_empty_or_contended() {
        let ring = SpotifyRingBuffer::with_capacity(8);
        let mut buf = [0.0f32; 4];

        let start = Instant::now();
        assert_eq!(ring.read_nonblocking(&mut buf), 0);
        assert!(start.elapsed() < Duration::from_millis(5));

        // Simulate producer holding the ring mutex: read_nonblocking must return 0 immediately.
        let _held = lock_unpoison(&ring.inner);
        let start_contended = Instant::now();
        assert_eq!(ring.read_nonblocking(&mut buf), 0);
        assert!(start_contended.elapsed() < Duration::from_millis(5));
    }

    #[test]
    fn ring_buffer_pause_preserves_buffered_samples_and_returns_zero() {
        let ring = SpotifyRingBuffer::with_capacity(8);
        assert!(ring.push_f64_samples(&[1.0, -1.0], 0));

        ring.set_paused(true);
        // Packets written while paused are preserved (not silently dropped).
        assert!(ring.push_f64_samples(&[0.25, 0.5], 0));

        let mut buf = [0.0f32; 4];
        assert_eq!(ring.read_nonblocking(&mut buf), 0);

        ring.set_paused(false);
        assert_eq!(ring.read_nonblocking(&mut buf), 4);
        assert_eq!(buf, [1.0, -1.0, 0.25, 0.5]);
    }

    #[test]
    fn ring_buffer_seek_gen_discards_stale_packets_and_handles_error() {
        let ring = SpotifyRingBuffer::with_capacity(8);
        assert!(ring.push_f64_samples(&[0.1, 0.2], 0));

        let next_gen = ring.advance_seek_gen();
        ring.flush();

        // Stale pre-seek packet (gen 0) is discarded.
        assert!(ring.push_f64_samples(&[0.3, 0.4], 0));
        let mut buf = [0.0f32; 4];
        assert_eq!(ring.read_nonblocking(&mut buf), 0);

        // Post-seek packet (next_gen) is accepted.
        assert!(ring.push_f64_samples(&[0.5, 0.6], next_gen));
        assert_eq!(ring.read_nonblocking(&mut buf), 2);
        assert!((buf[0] - 0.5).abs() < 1e-6);
        assert!((buf[1] - 0.6).abs() < 1e-6);

        ring.mark_error();
        assert_eq!(ring.read_nonblocking(&mut buf), PCM_READ_ERROR);
    }

    #[test]
    fn ring_buffer_sanitizes_non_finite_samples() {
        let ring = SpotifyRingBuffer::with_capacity(8);
        assert!(ring.push_f64_samples(&[f64::NAN, f64::INFINITY, -0.5, f64::NEG_INFINITY], 0));
        let mut buf = [1.0f32; 4];
        assert_eq!(ring.read_nonblocking(&mut buf), 4);
        assert_eq!(buf, [0.0, 0.0, -0.5, 0.0]);
    }
}
