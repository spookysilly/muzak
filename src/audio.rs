pub mod airplay_worker;
pub mod multi_coreaudio;
pub mod outputs;
pub mod route_monitor;
pub mod routing_arbiter;
mod router;
#[cfg(target_os = "macos")]
pub mod spatial_macos;
mod spotify_sink;
mod stream_source;
pub mod webkit_player;
mod ytdlp_worker;

pub use muzak_core::eq;
use muzak_core::ios_player;

use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::net::{IpAddr, Ipv4Addr};
use std::path::{Path, PathBuf};
#[cfg(test)]
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, PoisonError};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use reqwest::blocking::Client;
use reqwest::header::{CONTENT_RANGE, RANGE, USER_AGENT};
use rune::{
    AudioEvent, AudioOutput, AudioOutputSpec, AudioOutputState, AudioPushError, SampleFormat, Waker,
};
use symphonia::core::audio::SampleBuffer;
use symphonia::core::codecs::{
    CODEC_TYPE_AAC, CODEC_TYPE_ALAC, CODEC_TYPE_FLAC, CODEC_TYPE_MP3, CODEC_TYPE_NULL,
    CODEC_TYPE_OPUS, CODEC_TYPE_VORBIS, CodecParameters, CodecType, Decoder as SymphoniaDecoder,
    DecoderOptions,
};
use symphonia::core::errors::{Error as SymphoniaError, SeekErrorKind};
use symphonia::core::formats::{FormatOptions, FormatReader, SeekMode, SeekTo};
use symphonia::core::io::{MediaSource, MediaSourceStream};
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;
use symphonia::core::units::Time;

use crate::models::{
    AudioOutputsSnapshot, AudioQuality, AuthCredentials, MusicProvider, PlaybackSnapshot,
    PlaybackStatus, format_codec_label,
};
use crate::settings::YouTubePlaybackBackend;

use airplay_worker::AirPlayWorker;
use multi_coreaudio::MultiCoreAudioOutput;
use outputs::OutputDiscoveryService;
use router::{
    ActiveAudioOutput, LocalOutputMode, OutputRouterState, RoutingPlan, SyncDelayState,
};
#[cfg(target_os = "macos")]
use spatial_macos::SpatialMacAudioOutput;

use ios_player::{
    HeadPrewarmer, IOS_HEAD_MAX_BYTES, IOS_USER_AGENT, STREAM_READ_CHUNK_BYTES,
    STREAM_START_MIN_BYTES, ios_http_client, resolve_ios_fast_stream,
};
use stream_source::StreamBuffer;
pub use webkit_player::WebKitSyncedCookies;
use webkit_player::{
    WebKitBridgeEvent, WebKitEventType, WebKitPlaybackStatus, WebKitPlayerEvent, WebKitYtmPlayer,
};
use ytdlp_worker::{ResolvePriority, YtdlpAuthConfig, YtdlpWorker, resolve_stream_via_cli};

const DEFAULT_VOLUME: f32 = 0.85;
const HANDOFF_FADE_FRAMES: usize = 480;
const MAX_CACHED_STREAM_FILES: usize = 24;
const STALE_PART_AGE: Duration = Duration::from_secs(600);
const DOWNLOAD_CHUNK_BYTES: usize = 64 * 1024;
const RANGE_CHUNK_BYTES: u64 = 2 * 1024 * 1024;
const MIN_RANGE_CHUNK_BYTES: u64 = 256 * 1024;
const STAGE_B_403_MAX_RETRIES: usize = 2;
const STAGE_B_403_BACKOFF: Duration = Duration::from_millis(400);
const CANCEL_SLEEP_SLICE: Duration = Duration::from_millis(25);
const HEAD_PREFIX_LEN: usize = 64;
const UI_PROGRESS_WAKE_INTERVAL: Duration = Duration::from_millis(125);
const AUDIO_BUFFER_DURATION: Duration = Duration::from_millis(200);
const ROUTE_CHANGE_FALLBACK_WINDOW: Duration = Duration::from_secs(2);
const DEVICE_LOST_FALLBACK_WINDOW: Duration = Duration::from_secs(3);
const DEVICE_LOST_RETRY_BACKOFFS: [Duration; 5] = [
    Duration::from_millis(100),
    Duration::from_millis(250),
    Duration::from_millis(500),
    Duration::from_millis(500),
    Duration::from_millis(650),
];

#[derive(Clone, Debug)]
pub struct ResolvedStream {
    pub video_id: String,
    pub url: String,
    pub ext: String,
    pub acodec: String,
    pub format_id: Option<String>,
    pub bitrate_kbps: Option<u32>,
    pub duration_secs: Option<f64>,
    pub user_agent: Option<String>,
    pub http_headers: Vec<(String, String)>,
    pub filesize: Option<u64>,
    pub available_at: Option<u64>,
}

#[derive(Clone, Debug)]
pub struct AudioSmokeReport {
    pub video_id: String,
    pub ext: String,
    pub acodec: String,
    pub format_id: Option<String>,
    pub bitrate_kbps: Option<u32>,
    pub bytes_downloaded: usize,
    pub cache_path: PathBuf,
    pub sample_rate: u32,
    pub channels: u16,
    pub decoded_frames: u64,
    pub decoded_secs: f64,
    pub peak_abs_sample: f32,
    pub duration_secs: Option<f64>,
    pub time_to_first_frame_ms: u128,
    pub total_decode_ms: u128,
    pub was_cached: bool,
    pub used_prewarmed_head: bool,
    pub stage_a_used: bool,
    pub seamless_continuation: bool,
    pub handoff_performed: bool,
    pub seek_target_secs: Option<f64>,
    pub seek_actual_secs: Option<f64>,
    pub seek_decoded_frames: u64,
}

#[allow(dead_code)]
pub fn fetch_track_metadata_fast(video_id: &str) -> Result<crate::models::Track, String> {
    ios_player::fetch_ios_track_metadata(video_id)
}

#[allow(dead_code)]
pub fn resolve_ytdlp_binary() -> String {
    ytdlp_worker::resolve_ytdlp_binary()
}

#[allow(dead_code)]
pub fn resolve_stream_url(video_id: &str) -> Result<ResolvedStream, String> {
    resolve_stream_via_cli(video_id, AudioQuality::default(), None, None)
}

#[allow(dead_code)]
pub fn download_to_cache(video_id: &str) -> Result<(PathBuf, ResolvedStream), String> {
    download_to_cache_with_resolver(video_id, AudioQuality::default(), None, None)
}

#[allow(dead_code)]
pub fn verify_audio_decode(video_id: &str) -> Result<AudioSmokeReport, String> {
    verify_audio_decode_with_options(video_id, false)
}

pub fn verify_audio_decode_with_options(
    video_id: &str,
    prewarm_head_first: bool,
) -> Result<AudioSmokeReport, String> {
    let trimmed = video_id.trim();
    if trimmed.is_empty() {
        return Err("video_id cannot be empty".to_string());
    }

    let quality = AudioQuality::Best;
    let ytdlp_worker = YtdlpWorker::new();
    if let Some(creds) = crate::auth::load_credentials()
        && let Some(auth) = ytdlp_auth_from_credentials(&creds)
    {
        ytdlp_worker.set_auth(Some(auth));
    }
    let prewarmer = HeadPrewarmer::new(Arc::new(move |vid| {
        find_cached_stream(vid, quality).is_some()
    }));

    struct SmokeCleanupGuard {
        prewarmer: Arc<HeadPrewarmer>,
        ytdlp_worker: Arc<YtdlpWorker>,
        session: Option<Arc<ProgressiveSession>>,
    }

    impl Drop for SmokeCleanupGuard {
        fn drop(&mut self) {
            if let Some(ref session) = self.session {
                session.cancel();
            }
            self.prewarmer.shutdown();
            self.ytdlp_worker.shutdown();
        }
    }

    let mut cleanup = SmokeCleanupGuard {
        prewarmer: Arc::clone(&prewarmer),
        ytdlp_worker: Arc::clone(&ytdlp_worker),
        session: None,
    };

    if prewarm_head_first && find_cached_stream(trimmed, quality).is_none() {
        prewarmer.prewarm_blocking(trimmed)?;
        ytdlp_worker.prewarm();
        thread::sleep(Duration::from_millis(100));
    }

    let started = Instant::now();

    if let Some((cached_path, cached_ext)) = find_cached_stream(trimmed, quality) {
        touch_file_mtime(&cached_path);
        let mut decoder = AudioTrackDecoder::open_file(&cached_path, Some(&cached_ext))?;
        let mut sample_rate = 0u32;
        let mut channels = 0u16;
        let mut decoded_frames = 0u64;
        let mut decoded_secs = 0.0f64;
        let mut peak_abs_sample = 0.0f32;
        let mut time_to_first_frame_ms: Option<u128> = None;

        while let Some((sr, ch)) = decoder.next_pcm()? {
            if time_to_first_frame_ms.is_none() {
                time_to_first_frame_ms = Some(started.elapsed().as_millis());
            }
            sample_rate = sr;
            channels = ch;
            let samples = decoder.pcm();
            let frames = (samples.len() / usize::from(ch.max(1))) as u64;
            decoded_frames = decoded_frames.saturating_add(frames);
            if sr > 0 {
                decoded_secs += frames as f64 / f64::from(sr);
            }
            for &s in samples {
                let abs = s.abs();
                if abs > peak_abs_sample {
                    peak_abs_sample = abs;
                }
            }
        }

        if decoded_frames == 0 || sample_rate == 0 || channels == 0 {
            return Err(format!(
                "decoded zero audio frames for video_id={trimmed} ({})",
                cached_path.display()
            ));
        }

        let bytes_downloaded = fs::metadata(&cached_path)
            .map_err(|e| format!("failed to stat cached audio file {}: {e}", cached_path.display()))?
            .len() as usize;
        if bytes_downloaded == 0 {
            return Err(format!("cached audio file {} is empty", cached_path.display()));
        }

        let cached_meta = lock_unpoison(resolved_metadata_cache())
            .get(&(trimmed.to_string(), quality))
            .cloned();
        let acodec = cached_meta
            .as_ref()
            .map(|m| m.acodec.clone())
            .filter(|a| !a.is_empty() && a != "unknown")
            .unwrap_or_else(|| decoder.codec_label().to_string());
        let format_id = cached_meta.as_ref().and_then(|m| m.format_id.clone());
        let duration_secs = cached_meta
            .as_ref()
            .and_then(|m| m.duration_secs)
            .or_else(|| decoder.duration_secs())
            .or(Some(decoded_secs));
        let bitrate_kbps = cached_meta
            .as_ref()
            .and_then(|m| m.bitrate_kbps)
            .or_else(|| infer_bitrate_kbps(bytes_downloaded as u64, duration_secs));
        let total_decode_ms = started.elapsed().as_millis();
        let (seek_target_secs, seek_actual_secs, seek_decoded_frames) =
            run_smoke_seek_check(&cached_path, &cached_ext, duration_secs)?;

        drop(cleanup);
        return Ok(AudioSmokeReport {
            video_id: trimmed.to_string(),
            ext: cached_ext,
            acodec,
            format_id,
            bitrate_kbps,
            bytes_downloaded,
            cache_path: cached_path,
            sample_rate,
            channels,
            decoded_frames,
            decoded_secs,
            peak_abs_sample,
            duration_secs,
            time_to_first_frame_ms: time_to_first_frame_ms.unwrap_or(total_decode_ms),
            total_decode_ms,
            was_cached: true,
            used_prewarmed_head: false,
            stage_a_used: false,
            seamless_continuation: false,
            handoff_performed: false,
            seek_target_secs,
            seek_actual_secs,
            seek_decoded_frames,
        });
    }

    let session = ProgressiveSession::start(
        trimmed.to_string(),
        quality,
        Arc::clone(&ytdlp_worker),
        Arc::clone(&prewarmer),
    );
    cleanup.session = Some(Arc::clone(&session));

    let playable = session
        .wait_for_playable()?
        .ok_or_else(|| format!("progressive session cancelled for {trimmed}"))?;

    let used_prewarmed_head = playable.used_prewarmed_head;
    let stage_a_used = playable.stage_a_used;
    let mut active_buffer = Arc::clone(&playable.buffer);
    let mut ext = playable.ext.clone();
    let mut acodec = playable.acodec.clone();
    let mut format_id = playable.format_id.clone();
    let mut bitrate_kbps = playable.bitrate_kbps;
    let mut stream_duration = playable.duration_secs;
    let mut handoff_performed = false;

    let mut decoder = AudioTrackDecoder::open_progressive(&active_buffer, Some(&ext), trimmed)?;

    let mut sample_rate = 0u32;
    let mut channels = 0u16;
    let mut decoded_frames = 0u64;
    let mut decoded_secs = 0.0f64;
    let mut peak_abs_sample = 0.0f32;
    let mut time_to_first_frame_ms: Option<u128> = None;

    loop {
        if session.has_handoff()
            && let Some(handoff) = session.take_handoff()
        {
            let mut next_decoder = if let Some(ref committed_path) = handoff.committed_path {
                AudioTrackDecoder::open_file(committed_path, Some(&handoff.ext)).or_else(|_| {
                    AudioTrackDecoder::open_progressive(
                        &handoff.buffer,
                        Some(&handoff.ext),
                        trimmed,
                    )
                })?
            } else {
                AudioTrackDecoder::open_progressive(
                    &handoff.buffer,
                    Some(&handoff.ext),
                    trimmed,
                )?
            };
            if decoded_secs > 0.05
                && matches!(next_decoder.seek(decoded_secs)?, SeekOutcome::EndOfStream)
            {
                let _ = next_decoder.seek(0.0)?;
            }
            decoder = next_decoder;
            active_buffer = handoff.buffer;
            ext = handoff.ext;
            acodec = handoff.acodec;
            format_id = handoff.format_id.or(format_id);
            bitrate_kbps = handoff.bitrate_kbps.or(bitrate_kbps);
            stream_duration = handoff.duration_secs.or(stream_duration);
            handoff_performed = true;
        }

        match decoder.next_pcm() {
            Ok(Some((sr, ch))) => {
                if time_to_first_frame_ms.is_none() {
                    time_to_first_frame_ms = Some(started.elapsed().as_millis());
                }
                sample_rate = sr;
                channels = ch;
                let samples = decoder.pcm();
                let frames = (samples.len() / usize::from(ch.max(1))) as u64;
                decoded_frames = decoded_frames.saturating_add(frames);
                if sr > 0 {
                    decoded_secs += frames as f64 / f64::from(sr);
                }
                for &s in samples {
                    let abs = s.abs();
                    if abs > peak_abs_sample {
                        peak_abs_sample = abs;
                    }
                }
            }
            Ok(None) => {
                if session.has_handoff() {
                    continue;
                }
                break;
            }
            Err(_) if session.has_handoff() => {
                continue;
            }
            Err(err) => return Err(err),
        }
    }

    if decoded_frames == 0 || sample_rate == 0 || channels == 0 {
        return Err(format!("decoded zero audio frames for video_id={trimmed}"));
    }

    let (_finished_bytes, buffer_committed) = active_buffer.wait_until_finished()?;
    session.wait_stage_b_done();

    let cache_path = buffer_committed
        .or_else(|| session.committed_path())
        .or_else(|| find_cached_stream(trimmed, quality).map(|(p, _)| p))
        .ok_or_else(|| format!("progressive session finished without committing cache file for {trimmed}"))?;

    let bytes_downloaded = fs::metadata(&cache_path)
        .map_err(|e| format!("failed to stat committed audio file {}: {e}", cache_path.display()))?
        .len() as usize;
    if bytes_downloaded == 0 {
        return Err(format!(
            "committed audio file {} is empty",
            cache_path.display()
        ));
    }

    let total_decode_ms = started.elapsed().as_millis();
    let summary = session.final_summary();
    let ext = summary.ext.unwrap_or(ext);
    let acodec = summary
        .acodec
        .filter(|a| !a.is_empty() && a != "unknown")
        .or_else(|| (!acodec.is_empty() && acodec != "unknown").then_some(acodec))
        .unwrap_or_else(|| decoder.codec_label().to_string());
    let format_id = summary.format_id.or(format_id);
    let duration_secs = summary
        .duration_secs
        .or(stream_duration)
        .or_else(|| decoder.duration_secs())
        .or(Some(decoded_secs));
    let bitrate_kbps = summary
        .bitrate_kbps
        .or(bitrate_kbps)
        .or_else(|| infer_bitrate_kbps(bytes_downloaded as u64, duration_secs));
    let (seek_target_secs, seek_actual_secs, seek_decoded_frames) =
        run_smoke_seek_check(&cache_path, &ext, duration_secs)?;

    drop(cleanup);
    verify_no_leftover_cookie_files()?;
    Ok(AudioSmokeReport {
        video_id: trimmed.to_string(),
        ext,
        acodec,
        format_id,
        bitrate_kbps,
        bytes_downloaded,
        cache_path,
        sample_rate,
        channels,
        decoded_frames,
        decoded_secs,
        peak_abs_sample,
        duration_secs,
        time_to_first_frame_ms: time_to_first_frame_ms.unwrap_or(total_decode_ms),
        total_decode_ms,
        was_cached: false,
        used_prewarmed_head,
        stage_a_used,
        seamless_continuation: summary.seamless_continuation,
        handoff_performed,
        seek_target_secs,
        seek_actual_secs,
        seek_decoded_frames,
    })
}

fn run_smoke_seek_check(
    cache_path: &Path,
    ext: &str,
    duration_secs: Option<f64>,
) -> Result<(Option<f64>, Option<f64>, u64), String> {
    if let Some(dur) = duration_secs
        && dur <= 4.0
    {
        return Ok((None, None, 0));
    }

    let seek_target = duration_secs.map_or(10.0, |d| (d * 0.25).clamp(2.0, 15.0));

    let mut seek_dec = AudioTrackDecoder::open_file(cache_path, Some(ext))?;
    let seek_actual = match seek_dec.seek(seek_target)? {
        SeekOutcome::Seeked(actual) => actual,
        SeekOutcome::EndOfStream => {
            return Err(format!(
                "seek accuracy check hit EOF at target={seek_target:.2}s for {}",
                cache_path.display()
            ));
        }
    };
    if (seek_actual - seek_target).abs() > 1.0 {
        return Err(format!(
            "seek accuracy check landed out of tolerance: target={seek_target:.2}s, actual={seek_actual:.2}s for {}",
            cache_path.display()
        ));
    }

    let mut seek_decoded_frames = 0u64;
    let mut seek_peak = 0.0f32;
    for _ in 0..20 {
        let Some((_sr, ch)) = seek_dec.next_pcm()? else {
            break;
        };
        let samples = seek_dec.pcm();
        let frames = (samples.len() / usize::from(ch.max(1))) as u64;
        seek_decoded_frames = seek_decoded_frames.saturating_add(frames);
        for &s in samples {
            let abs = s.abs();
            if abs > seek_peak {
                seek_peak = abs;
            }
        }
    }

    if seek_decoded_frames == 0 {
        return Err(format!(
            "seek accuracy check decoded zero frames at target={seek_target:.2}s for {}",
            cache_path.display()
        ));
    }
    if seek_peak <= 0.0 {
        return Err(format!(
            "seek accuracy check decoded silence at target={seek_target:.2}s for {}",
            cache_path.display()
        ));
    }

    Ok((Some(seek_target), Some(seek_actual), seek_decoded_frames))
}

fn verify_no_leftover_cookie_files() -> Result<(), String> {
    let config_path = crate::auth::config_path();
    let Some(dir) = config_path.parent() else {
        return Ok(());
    };
    let prefix = format!(".ytdlp-cookies.{}.", std::process::id());
    let Ok(entries) = fs::read_dir(dir) else {
        return Ok(());
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with(&prefix))
        {
            return Err(format!(
                "leftover temp cookie file found after shutdown: {}",
                path.display()
            ));
        }
    }
    Ok(())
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
        let audio_quality = Arc::new(Mutex::new(AudioQuality::Best));
        let ytdlp_worker = YtdlpWorker::new();
        let prewarm_quality = Arc::clone(&audio_quality);
        let head_prewarmer = HeadPrewarmer::new(Arc::new(move |vid| {
            let quality = *lock_unpoison(&prewarm_quality);
            find_cached_stream(vid, quality).is_some()
        }));
        Self {
            shared: Arc::new(EngineShared {
                generation: AtomicU64::new(0),
                is_shutdown: AtomicBool::new(false),
                state: Mutex::new(EngineState::new()),
                control_cv: Condvar::new(),
                prefetch_in_flight: Mutex::new(HashSet::new()),
                audio_quality,
                ytdlp_worker,
                head_prewarmer,
                eq: eq::EqHandle::new(eq::EqSettings::default()),
                route_monitor: Mutex::new(None),
                routing_arbiter: routing_arbiter::RoutingArbiterController::new(),
                spotify_client: Mutex::new(None),
                output_router: Mutex::new(OutputRouterState::new(0)),
                output_discovery: Mutex::new(None),
                airplay_worker: Arc::new(AirPlayWorker::new()),
                sync_delay: Mutex::new(SyncDelayState::new()),
                youtube_backend: Mutex::new(YouTubePlaybackBackend::default()),
                allow_webkit: AtomicBool::new(false),
                youtube_cookie: Mutex::new(None),
                last_seeded_webkit_cookie: Mutex::new(None),
                pending_synced_cookies: Mutex::new(None),
                webkit_player: Mutex::new(None),
                #[cfg(test)]
                webkit_prebuffer_requests: Mutex::new(Vec::new()),
                #[cfg(test)]
                direct_head_prewarm_count: AtomicUsize::new(0),
            }),
        }
    }

    #[allow(dead_code)]
    pub fn set_allow_webkit(&self, allow: bool) {
        self.shared.allow_webkit.store(allow, Ordering::Release);
    }

    #[allow(dead_code)]
    pub fn set_youtube_backend(&self, backend: YouTubePlaybackBackend) {
        let mut guard = lock_unpoison(&self.shared.youtube_backend);
        *guard = backend;
    }

    #[allow(dead_code)]
    pub fn youtube_backend(&self) -> YouTubePlaybackBackend {
        *lock_unpoison(&self.shared.youtube_backend)
    }

    #[allow(dead_code)]
    pub fn is_webkit_preferred(&self) -> bool {
        self.shared.is_webkit_preferred()
    }

    #[cfg(test)]
    pub fn take_webkit_prebuffer_requests(&self) -> Vec<String> {
        std::mem::take(&mut *lock_unpoison(&self.shared.webkit_prebuffer_requests))
    }

    #[cfg(test)]
    pub fn direct_head_prewarm_count(&self) -> usize {
        self.shared.direct_head_prewarm_count.load(Ordering::Acquire)
    }

    #[allow(dead_code)]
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

    #[allow(dead_code)]
    pub fn set_audio_quality(&self, quality: AudioQuality) {
        let mut guard = lock_unpoison(&self.shared.audio_quality);
        *guard = quality;
    }

    #[allow(dead_code)]
    pub fn audio_quality(&self) -> AudioQuality {
        self.shared.audio_quality()
    }

    #[allow(dead_code)]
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
        let auth = creds.and_then(ytdlp_auth_from_credentials);
        self.shared.ytdlp_worker.set_auth(auth);
    }

    #[allow(dead_code)]
    pub fn set_youtube_auth_forced(&self, creds: &AuthCredentials) {
        {
            let mut guard = lock_unpoison(&self.shared.youtube_cookie);
            *guard = Some(creds.cookie.clone());
        }
        *lock_unpoison(&self.shared.pending_synced_cookies) = None;
        self.shared
            .ytdlp_worker
            .set_auth(ytdlp_auth_from_credentials(creds));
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

    #[allow(dead_code)]
    pub fn sync_youtube_auth_from_webkit(&self, creds: &AuthCredentials) {
        {
            let mut guard = lock_unpoison(&self.shared.youtube_cookie);
            *guard = Some(creds.cookie.clone());
        }
        {
            let mut last = lock_unpoison(&self.shared.last_seeded_webkit_cookie);
            *last = Some(creds.cookie.clone());
        }
        self.shared
            .ytdlp_worker
            .set_auth(ytdlp_auth_from_credentials(creds));
    }

    #[allow(dead_code)]
    pub fn clear_youtube_auth(&self) {
        *lock_unpoison(&self.shared.youtube_cookie) = None;
        *lock_unpoison(&self.shared.last_seeded_webkit_cookie) = None;
        *lock_unpoison(&self.shared.pending_synced_cookies) = None;
        self.shared.ytdlp_worker.set_auth(None);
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

    #[allow(dead_code)]
    pub fn take_synced_cookies(&self) -> Option<WebKitSyncedCookies> {
        lock_unpoison(&self.shared.pending_synced_cookies).take()
    }

    #[allow(dead_code)]
    pub fn set_spotify_client(&self, client: crate::spotify::SpotifyClient) {
        let mut guard = lock_unpoison(&self.shared.spotify_client);
        *guard = Some(client);
    }

    #[allow(dead_code)]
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
            let is_following_default = matches!(
                lock_unpoison(&shared_cb.output_router).routing_plan().local_mode,
                LocalOutputMode::FollowSystemDefault { .. }
            );
            if is_following_default {
                match route_monitor::evaluate_route_transition(
                    Some(&ev.previous),
                    &ev.current,
                    is_actively_playing,
                ) {
                    route_monitor::RouteTransitionAction::AutoPause {
                        previous_device, ..
                    } => {
                        shared_cb.pause_for_route_change(&previous_device);
                    }
                    route_monitor::RouteTransitionAction::Continue => {
                        if ev.previous.device_id != ev.current.device_id {
                            shared_cb.detach_active_output_preserving_position();
                        }
                    }
                    route_monitor::RouteTransitionAction::NoOp => {
                        if ev.previous.device_id != ev.current.device_id
                            || ev.previous.kind != ev.current.kind
                        {
                            shared_cb.clear_warm_output();
                            if ev.previous.kind
                                == route_monitor::OutputRouteKind::ExternalOrHeadphones
                                && ev.current.kind == route_monitor::OutputRouteKind::BuiltInSpeakers
                            {
                                shared_cb.routing_arbiter.leave_now();
                            } else {
                                shared_cb.routing_arbiter.mark_needs_arbitration();
                            }
                        }
                    }
                }
            }
        }));
        *guard = Some(monitor);
    }

    #[allow(dead_code)]
    pub fn take_route_pause_notice(&self) -> Option<String> {
        let mut state = lock_unpoison(&self.shared.state);
        state.pending_route_pause_notice.take()
    }

    #[allow(dead_code)]
    pub fn pause_for_route_change(&self, previous_device: &str) {
        self.shared.pause_for_route_change(previous_device);
    }

    #[allow(dead_code)]
    pub fn enable_output_discovery(&self) {
        if self.shared.is_shutdown.load(Ordering::Acquire) {
            return;
        }
        let mut guard = lock_unpoison(&self.shared.output_discovery);
        if guard.is_some() {
            return;
        }

        let shared_status = Arc::clone(&self.shared);
        self.shared
            .airplay_worker
            .set_status_callback(Arc::new(move |status| {
                if shared_status.is_shutdown.load(Ordering::Acquire) {
                    return;
                }
                lock_unpoison(&shared_status.output_router).update_speaker_status(status);
                shared_status.wake_ui();
            }));

        let shared_disc = Arc::clone(&self.shared);
        let service = OutputDiscoveryService::start(move |devices| {
            if shared_disc.is_shutdown.load(Ordering::Acquire) {
                return;
            }
            let (prev_plan, next_plan) = {
                let mut router = lock_unpoison(&shared_disc.output_router);
                let prev = router.routing_plan();
                let next = router.update_discovered(devices);
                (prev, next)
            };
            shared_disc.apply_routing_plan(&prev_plan, &next_plan);
            shared_disc.wake_ui();
        });
        *guard = Some(Arc::new(service));
    }

    #[allow(dead_code)]
    pub fn outputs_snapshot(&self) -> AudioOutputsSnapshot {
        let is_discovering = lock_unpoison(&self.shared.output_discovery)
            .as_ref()
            .is_some_and(|svc| svc.is_discovering());
        let mut router = lock_unpoison(&self.shared.output_router);
        router.set_discovering(is_discovering);
        router.snapshot()
    }

    #[allow(dead_code)]
    pub fn has_completed_initial_output_scan(&self) -> bool {
        lock_unpoison(&self.shared.output_discovery)
            .as_ref()
            .is_some_and(|svc| svc.has_completed_initial_scan())
    }

    #[allow(dead_code)]
    pub fn output_scan_generation(&self) -> u64 {
        lock_unpoison(&self.shared.output_discovery)
            .as_ref()
            .map_or(0, |svc| svc.scan_generation())
    }

    #[allow(dead_code)]
    pub fn refresh_outputs(&self) {
        if self.shared.is_shutdown.load(Ordering::Acquire) {
            return;
        }
        self.enable_output_discovery();
        let svc = lock_unpoison(&self.shared.output_discovery).clone();
        if let Some(svc) = svc {
            svc.refresh_now();
        }
    }

    #[allow(dead_code)]
    pub fn refresh_outputs_blocking(&self, timeout: Duration) -> AudioOutputsSnapshot {
        if self.shared.is_shutdown.load(Ordering::Acquire) {
            return self.outputs_snapshot();
        }
        self.enable_output_discovery();
        let svc = lock_unpoison(&self.shared.output_discovery).clone();
        if let Some(svc) = svc {
            let devices = svc.refresh_blocking(timeout);
            let (prev_plan, next_plan) = {
                let mut router = lock_unpoison(&self.shared.output_router);
                let prev = router.routing_plan();
                let next = router.update_discovered(devices);
                (prev, next)
            };
            self.shared.apply_routing_plan(&prev_plan, &next_plan);
            self.shared.wake_ui();
        }
        self.outputs_snapshot()
    }

    #[allow(dead_code)]
    pub fn set_outputs(
        &self,
        selectors: &[String],
        all_home: Option<bool>,
    ) -> Result<AudioOutputsSnapshot, String> {
        let (prev_plan, next_plan) = {
            let mut router = lock_unpoison(&self.shared.output_router);
            let prev = router.routing_plan();
            let next = router.set_outputs(selectors, all_home)?;
            (prev, next)
        };
        self.shared.apply_routing_plan(&prev_plan, &next_plan);
        self.shared.wake_ui();
        Ok(self.outputs_snapshot())
    }

    #[allow(dead_code)]
    pub fn toggle_output(&self, selector: &str) -> Result<AudioOutputsSnapshot, String> {
        let (prev_plan, next_plan) = {
            let mut router = lock_unpoison(&self.shared.output_router);
            let prev = router.routing_plan();
            let next = router.toggle_output(selector)?;
            (prev, next)
        };
        self.shared.apply_routing_plan(&prev_plan, &next_plan);
        self.shared.wake_ui();
        Ok(self.outputs_snapshot())
    }

    #[allow(dead_code)]
    pub fn set_all_home_outputs(&self, enabled: bool) -> AudioOutputsSnapshot {
        let (prev_plan, next_plan) = {
            let mut router = lock_unpoison(&self.shared.output_router);
            let prev = router.routing_plan();
            let next = router.set_all_home_outputs(enabled);
            (prev, next)
        };
        self.shared.apply_routing_plan(&prev_plan, &next_plan);
        self.shared.wake_ui();
        self.outputs_snapshot()
    }

    #[allow(dead_code)]
    pub fn set_output_volume(
        &self,
        selector: &str,
        volume: f32,
    ) -> Result<AudioOutputsSnapshot, String> {
        let (dev, clamped, _plan) = {
            let mut router = lock_unpoison(&self.shared.output_router);
            router.set_output_volume(selector, volume)?
        };
        if dev.kind.is_airplay() {
            self.shared.airplay_worker.set_speaker_volume(&dev.id, clamped);
        } else if let Some(ref uid) = dev.device_uid {
            let active_out = lock_unpoison(&self.shared.state).output.clone();
            if let Some(out) = active_out {
                out.set_local_device_volume(uid, clamped);
            }
        }
        self.shared.wake_ui();
        Ok(self.outputs_snapshot())
    }

    #[allow(dead_code)]
    pub fn set_sync_offset_ms(&self, offset_ms: i32) -> AudioOutputsSnapshot {
        let plan = {
            let mut router = lock_unpoison(&self.shared.output_router);
            router.set_sync_offset_ms(offset_ms)
        };
        lock_unpoison(&self.shared.sync_delay).set_delay_ms(plan.local_sync_delay_ms);
        self.shared.wake_ui();
        self.outputs_snapshot()
    }

    #[allow(dead_code)]
    pub fn probe_airplay_speaker_silent(
        &self,
        host: &str,
        port: u16,
        timeout: Duration,
    ) -> Result<airplay_worker::AirPlayProbeResult, String> {
        self.shared
            .airplay_worker
            .probe_speaker_silent(host, port, timeout)
    }

    #[allow(dead_code)]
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
        if !self.shared.is_webkit_preferred() {
            self.shared.ytdlp_worker.prewarm();
        }
    }

    #[allow(dead_code)]
    pub fn prewarm_head(&self, video_id: String, high_priority: bool) {
        if self.shared.is_shutdown.load(Ordering::Acquire) {
            return;
        }
        let trimmed = video_id.trim();
        if trimmed.is_empty() {
            return;
        }
        if self.shared.is_webkit_preferred() {
            if high_priority {
                self.shared.prebuffer_webkit_video(trimmed);
            }
            return;
        }
        #[cfg(test)]
        self.shared
            .direct_head_prewarm_count
            .fetch_add(1, Ordering::AcqRel);
        self.shared
            .head_prewarmer
            .enqueue(trimmed.to_string(), high_priority);
    }

    pub fn shutdown(&self) {
        self.shared.is_shutdown.store(true, Ordering::Release);
        let (old_output, old_warm) = {
            let mut state = lock_unpoison(&self.shared.state);
            state.is_shutdown = true;
            if let Some(session) = state.active_session.take() {
                session.cancel();
            }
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
        let old_discovery = lock_unpoison(&self.shared.output_discovery).take();
        if let Some(disc) = old_discovery {
            disc.shutdown();
        }
        self.shared.airplay_worker.shutdown();
        lock_unpoison(&self.shared.sync_delay).clear();

        self.shared.control_cv.notify_all();

        release_audio_output(old_output);
        release_warm_output(old_warm);

        self.shared.routing_arbiter.shutdown();
        self.shared.head_prewarmer.shutdown();
        self.shared.ytdlp_worker.shutdown();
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

    #[allow(dead_code)]
    pub fn play_track(&self, video_id: String, known_duration: Option<f64>) {
        self.play_track_for_provider(video_id, MusicProvider::YouTubeMusic, known_duration);
    }

    #[allow(dead_code)]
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

        let use_webkit =
            provider == MusicProvider::YouTubeMusic && self.shared.should_use_webkit_for_youtube();

        let (generation, old_output, old_warm, volume, is_muted, waker) = {
            let mut state = lock_unpoison(&self.shared.state);
            if state.is_shutdown {
                return;
            }
            if let Some(session) = state.active_session.take() {
                session.cancel();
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
            state.is_webkit_active = use_webkit;
            state.webkit_seek_settle_until = None;
            state.status = PlaybackStatus::Buffering;
            state.desired_playing = true;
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
            state.error = None;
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
        self.shared.flush_airplay_and_delay();
        self.shared.control_cv.notify_all();

        release_audio_output(old_output);
        release_warm_output(old_warm);

        if let Some(w) = waker {
            w();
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

    #[allow(dead_code)]
    pub fn prefetch_for_provider(&self, track_id: String, provider: MusicProvider) {
        match provider {
            MusicProvider::YouTubeMusic => self.prefetch(track_id),
            MusicProvider::Spotify => {}
        }
    }

    pub fn prefetch(&self, video_id: String) {
        if self.shared.is_shutdown.load(Ordering::Acquire) {
            return;
        }
        let trimmed = video_id.trim().to_string();
        if trimmed.is_empty() {
            return;
        }
        if self.shared.is_webkit_preferred() {
            self.shared.prebuffer_webkit_video(&trimmed);
            return;
        }
        let quality = self.shared.audio_quality();
        if find_cached_stream(&trimmed, quality).is_some() {
            return;
        }

        let key = (trimmed.clone(), quality);
        {
            let mut in_flight = lock_unpoison(&self.shared.prefetch_in_flight);
            if !in_flight.insert(key.clone()) {
                return;
            }
        }

        let shared = Arc::clone(&self.shared);
        let worker_video_id = trimmed.clone();
        let spawn_res = thread::Builder::new()
            .name("audio-prefetch".to_string())
            .spawn(move || {
                let _guard = PrefetchGuard {
                    shared: Arc::clone(&shared),
                    key: (worker_video_id.clone(), quality),
                };
                let cancel = || shared.is_shutdown.load(Ordering::Acquire);
                let _ = download_to_cache_with_resolver(
                    &worker_video_id,
                    quality,
                    Some((&shared.ytdlp_worker, ResolvePriority::Background)),
                    Some(&cancel),
                );
            });

        if spawn_res.is_err() {
            let mut in_flight = lock_unpoison(&self.shared.prefetch_in_flight);
            in_flight.remove(&key);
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
            if let Some(session) = state.active_session.take() {
                session.cancel();
            }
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
        self.shared.pause_airplay_and_delay();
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

        self.shared.flush_airplay_and_delay();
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
        let (is_muted, waker) = {
            let mut state = lock_unpoison(&self.shared.state);
            state.volume = clamped;
            if let Some(ref output) = state.output {
                output.set_volume(clamped);
            }
            (state.is_muted, state.waker.clone())
        };
        if let Some(player) = self.shared.webkit_player_handle() {
            player.set_volume(clamped);
        }
        self.shared
            .airplay_worker
            .set_master_volume_and_mute(clamped, is_muted);
        if let Some(w) = waker {
            w();
        }
    }

    pub fn set_muted(&self, muted: bool) {
        let (volume, waker) = {
            let mut state = lock_unpoison(&self.shared.state);
            state.is_muted = muted;
            if let Some(ref output) = state.output {
                output.set_muted(muted);
            }
            (state.volume, state.waker.clone())
        };
        if let Some(player) = self.shared.webkit_player_handle() {
            player.set_muted(muted);
        }
        self.shared
            .airplay_worker
            .set_master_volume_and_mute(volume, muted);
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

    #[allow(dead_code)]
    pub fn set_eq(&self, settings: eq::EqSettings) {
        let normalized = settings.normalized();
        self.shared.eq.set(settings);
        if let Some(player) = self.shared.webkit_player_handle() {
            player.set_eq(&normalized);
        }
    }

    #[allow(dead_code)]
    pub fn eq_settings(&self) -> eq::EqSettings {
        self.shared.eq.get()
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
    prefetch_in_flight: Mutex<HashSet<(String, AudioQuality)>>,
    audio_quality: Arc<Mutex<AudioQuality>>,
    ytdlp_worker: Arc<YtdlpWorker>,
    head_prewarmer: Arc<HeadPrewarmer>,
    eq: eq::EqHandle,
    route_monitor: Mutex<Option<Arc<route_monitor::AudioRouteMonitor>>>,
    routing_arbiter: routing_arbiter::RoutingArbiterController,
    spotify_client: Mutex<Option<crate::spotify::SpotifyClient>>,
    output_router: Mutex<OutputRouterState>,
    output_discovery: Mutex<Option<Arc<OutputDiscoveryService>>>,
    airplay_worker: Arc<AirPlayWorker>,
    sync_delay: Mutex<SyncDelayState>,
    youtube_backend: Mutex<YouTubePlaybackBackend>,
    allow_webkit: AtomicBool,
    youtube_cookie: Mutex<Option<String>>,
    last_seeded_webkit_cookie: Mutex<Option<String>>,
    pending_synced_cookies: Mutex<Option<WebKitSyncedCookies>>,
    webkit_player: Mutex<Option<Arc<WebKitYtmPlayer>>>,
    #[cfg(test)]
    webkit_prebuffer_requests: Mutex<Vec<String>>,
    #[cfg(test)]
    direct_head_prewarm_count: AtomicUsize,
}

impl EngineShared {
    pub(super) fn audio_quality(&self) -> AudioQuality {
        *lock_unpoison(&self.audio_quality)
    }

    fn has_active_airplay_targets(&self) -> bool {
        !self.current_routing_plan().airplay_targets.is_empty()
            || self.airplay_worker.has_active_targets()
    }

    fn webkit_player_handle(&self) -> Option<Arc<WebKitYtmPlayer>> {
        lock_unpoison(&self.webkit_player).clone()
    }

    fn is_webkit_preferred(&self) -> bool {
        cfg!(target_os = "macos")
            && *lock_unpoison(&self.youtube_backend) == YouTubePlaybackBackend::WebKit
            && !self.has_active_airplay_targets()
            && matches!(
                self.current_routing_plan().local_mode,
                LocalOutputMode::FollowSystemDefault { .. }
            )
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

    fn flush_airplay_and_delay(&self) {
        lock_unpoison(&self.sync_delay).clear();
        if self.airplay_worker.has_active_targets() {
            self.airplay_worker.flush();
        }
    }

    fn pause_airplay_and_delay(&self) {
        lock_unpoison(&self.sync_delay).clear();
        if self.airplay_worker.has_active_targets() {
            self.airplay_worker.pause();
        }
    }

    fn current_routing_plan(&self) -> RoutingPlan {
        lock_unpoison(&self.output_router).routing_plan()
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

    fn apply_routing_plan(self: &Arc<Self>, prev: &RoutingPlan, next: &RoutingPlan) {
        if prev.airplay_targets != next.airplay_targets {
            let (vol, muted) = {
                let state = lock_unpoison(&self.state);
                (state.volume, state.is_muted)
            };
            self.airplay_worker.set_master_volume_and_mute(vol, muted);
            self.airplay_worker.set_targets(next.airplay_targets.clone());
        }

        if prev.local_sync_delay_ms != next.local_sync_delay_ms {
            lock_unpoison(&self.sync_delay).set_delay_ms(next.local_sync_delay_ms);
        }

        if matches!(prev.local_mode, LocalOutputMode::FollowSystemDefault { .. })
            && !matches!(next.local_mode, LocalOutputMode::FollowSystemDefault { .. })
        {
            self.routing_arbiter.leave_now();
        }

        if !prev.same_local_backend_shape(next) {
            self.detach_active_output_preserving_position();
        } else if let LocalOutputMode::FollowSystemDefault {
            default_volume,
            ref default_uid,
        } = next.local_mode
        {
            let mut state = lock_unpoison(&self.state);
            if let Some(out) = state.output.as_mut() {
                out.update_follow_default_device(default_uid, default_volume);
            }
        }

        let needs_direct_handoff = !next.airplay_targets.is_empty()
            || !matches!(next.local_mode, LocalOutputMode::FollowSystemDefault { .. });
        if needs_direct_handoff && !self.is_shutdown.load(Ordering::Acquire) {
            let handoff = {
                let mut state = lock_unpoison(&self.state);
                if !state.is_shutdown
                    && state.is_webkit_active
                    && state.provider == MusicProvider::YouTubeMusic
                    && matches!(
                        state.status,
                        PlaybackStatus::Playing | PlaybackStatus::Buffering | PlaybackStatus::Paused
                    )
                    && let Some(track_id) = state.track_id.clone()
                {
                    let current_pos = state.compute_position_secs();
                    let desired_playing = state.desired_playing;
                    let generation = self.generation.fetch_add(1, Ordering::AcqRel) + 1;
                    state.is_webkit_active = false;
                    state.webkit_seek_settle_until = None;
                    state.base_secs = current_pos;
                    state.fallback_position_secs = current_pos;
                    state.heard_offset_frames = 0;
                    state.sample_rate = 0;
                    state.output_channels = 0;
                    state.codec = None;
                    state.bitrate_kbps = None;
                    state.error = None;
                    state.ended_track_id = None;
                    state.status = if desired_playing {
                        PlaybackStatus::Buffering
                    } else {
                        PlaybackStatus::Paused
                    };
                    if current_pos > 0.5 {
                        state.seek_seq = state.seek_seq.wrapping_add(1);
                        let seq = state.seek_seq;
                        state.pending_seek = Some((current_pos, seq));
                    } else {
                        state.pending_seek = None;
                    }
                    Some((generation, track_id))
                } else {
                    None
                }
            };

            if let Some((generation, track_id)) = handoff {
                if let Some(player) = self.webkit_player_handle() {
                    player.stop();
                }
                self.control_cv.notify_all();
                let shared = Arc::clone(self);
                let spawn_res = thread::Builder::new()
                    .name(format!("audio-play-{generation}"))
                    .spawn(move || {
                        playback_worker(shared, generation, track_id, MusicProvider::YouTubeMusic)
                    });
                if let Err(err) = spawn_res {
                    let waker = {
                        let mut state = lock_unpoison(&self.state);
                        if self.is_current(generation) {
                            state.status = PlaybackStatus::Error;
                            state.desired_playing = false;
                            state.error = Some(format!("failed to spawn playback thread: {err}"));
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
        }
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
        self.pause_airplay_and_delay();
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
        if !is_actively_playing {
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

struct PrefetchGuard {
    shared: Arc<EngineShared>,
    key: (String, AudioQuality),
}

impl Drop for PrefetchGuard {
    fn drop(&mut self) {
        let mut in_flight = lock_unpoison(&self.shared.prefetch_in_flight);
        in_flight.remove(&self.key);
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
    active_session: Option<Arc<ProgressiveSession>>,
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
            active_session: None,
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

struct PartFileGuard {
    path: PathBuf,
    is_committed: bool,
}

impl PartFileGuard {
    fn new(path: PathBuf) -> Self {
        Self {
            path,
            is_committed: false,
        }
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn disarm(&mut self) {
        self.is_committed = true;
    }
}

impl Drop for PartFileGuard {
    fn drop(&mut self) {
        if !self.is_committed {
            let _ = fs::remove_file(&self.path);
        }
    }
}

#[derive(Clone)]
struct PlayableTarget {
    buffer: Arc<StreamBuffer>,
    ext: String,
    acodec: String,
    format_id: Option<String>,
    bitrate_kbps: Option<u32>,
    duration_secs: Option<f64>,
    used_prewarmed_head: bool,
    stage_a_used: bool,
}

#[derive(Clone)]
struct HandoffTarget {
    buffer: Arc<StreamBuffer>,
    committed_path: Option<PathBuf>,
    ext: String,
    acodec: String,
    format_id: Option<String>,
    bitrate_kbps: Option<u32>,
    duration_secs: Option<f64>,
}

enum StageAResult {
    Complete,
    PartialHead {
        itag: u32,
        ext: String,
        content_length: Option<u64>,
        bytes_written: u64,
        is_full_track: bool,
        head_prefix: Vec<u8>,
        writer_file: File,
        part_guard: PartFileGuard,
        buffer: Arc<StreamBuffer>,
    },
    Failed(String),
}

struct ProgressiveFinalSummary {
    ext: Option<String>,
    acodec: Option<String>,
    format_id: Option<String>,
    bitrate_kbps: Option<u32>,
    duration_secs: Option<f64>,
    seamless_continuation: bool,
}

struct ProgressiveSessionState {
    playable: Option<PlayableTarget>,
    terminal_error: Option<String>,
    stage_a_result: Option<StageAResult>,
    handoff: Option<HandoffTarget>,
    stage_b_done: bool,
    seamless_continuation: bool,
    committed_path: Option<PathBuf>,
    final_ext: Option<String>,
    final_acodec: Option<String>,
    final_format_id: Option<String>,
    final_bitrate_kbps: Option<u32>,
    final_duration_secs: Option<f64>,
    buffers: Vec<Arc<StreamBuffer>>,
    _retained_part_guards: Vec<PartFileGuard>,
}

struct ProgressiveSession {
    video_id: String,
    quality: AudioQuality,
    is_cancelled: AtomicBool,
    has_handoff: AtomicBool,
    stage_a_complete: AtomicBool,
    state: Mutex<ProgressiveSessionState>,
    cv: Condvar,
}

impl ProgressiveSession {
    fn start(
        video_id: String,
        quality: AudioQuality,
        ytdlp_worker: Arc<YtdlpWorker>,
        head_prewarmer: Arc<HeadPrewarmer>,
    ) -> Arc<Self> {
        let session = Arc::new(Self {
            video_id,
            quality,
            is_cancelled: AtomicBool::new(false),
            has_handoff: AtomicBool::new(false),
            stage_a_complete: AtomicBool::new(false),
            state: Mutex::new(ProgressiveSessionState {
                playable: None,
                terminal_error: None,
                stage_a_result: None,
                handoff: None,
                stage_b_done: false,
                seamless_continuation: false,
                committed_path: None,
                final_ext: None,
                final_acodec: None,
                final_format_id: None,
                final_bitrate_kbps: None,
                final_duration_secs: None,
                buffers: Vec::new(),
                _retained_part_guards: Vec::new(),
            }),
            cv: Condvar::new(),
        });

        let session_a = Arc::clone(&session);
        let prewarmer_a = Arc::clone(&head_prewarmer);
        let spawn_a = thread::Builder::new()
            .name("audio-stage-a".to_string())
            .spawn(move || run_stage_a(session_a, prewarmer_a));
        if let Err(err) = spawn_a {
            session.publish_stage_a_result(StageAResult::Failed(format!(
                "failed to spawn Stage A thread: {err}"
            )));
        }

        let session_b = Arc::clone(&session);
        let worker_b = Arc::clone(&ytdlp_worker);
        let spawn_b = thread::Builder::new()
            .name("audio-stage-b".to_string())
            .spawn(move || run_stage_b(session_b, worker_b));
        if let Err(err) = spawn_b {
            let msg = format!("failed to spawn Stage B thread: {err}");
            let mut state = lock_unpoison(&session.state);
            if state.playable.is_none() && state.terminal_error.is_none() {
                state.terminal_error = Some(msg);
            }
            state.stage_b_done = true;
            session.cv.notify_all();
        }

        session
    }

    fn is_cancelled(&self) -> bool {
        self.is_cancelled.load(Ordering::Acquire)
    }

    fn cancel(&self) {
        self.is_cancelled.store(true, Ordering::Release);
        let buffers = {
            let state = lock_unpoison(&self.state);
            state.buffers.clone()
        };
        for buf in buffers {
            buf.cancel();
        }
        self.cv.notify_all();
    }

    fn register_buffer(&self, buffer: &Arc<StreamBuffer>) {
        {
            let mut state = lock_unpoison(&self.state);
            state.buffers.push(Arc::clone(buffer));
        }
        if self.is_cancelled() {
            buffer.cancel();
        }
    }

    fn publish_playable(&self, target: PlayableTarget) {
        let mut state = lock_unpoison(&self.state);
        if state.playable.is_none() {
            state.playable = Some(target);
            self.cv.notify_all();
        }
    }

    fn publish_handoff(&self, target: HandoffTarget) {
        let mut state = lock_unpoison(&self.state);
        state.handoff = Some(target);
        self.has_handoff.store(true, Ordering::Release);
        self.cv.notify_all();
    }

    fn has_handoff(&self) -> bool {
        self.has_handoff.load(Ordering::Acquire)
    }

    fn take_handoff(&self) -> Option<HandoffTarget> {
        let mut state = lock_unpoison(&self.state);
        let handoff = state.handoff.take();
        self.has_handoff.store(false, Ordering::Release);
        handoff
    }

    fn is_stage_a_complete(&self) -> bool {
        self.stage_a_complete.load(Ordering::Acquire)
    }

    fn publish_stage_a_result(&self, result: StageAResult) {
        if matches!(result, StageAResult::Complete) {
            self.stage_a_complete.store(true, Ordering::Release);
        }
        let mut state = lock_unpoison(&self.state);
        state.stage_a_result = Some(result);
        self.cv.notify_all();
    }

    fn take_stage_a_result(&self) -> Option<StageAResult> {
        let mut state = lock_unpoison(&self.state);
        loop {
            if let Some(res) = state.stage_a_result.take() {
                return Some(res);
            }
            if self.is_cancelled() {
                return None;
            }
            state = self.cv.wait(state).unwrap_or_else(PoisonError::into_inner);
        }
    }

    fn wait_for_playable(&self) -> Result<Option<PlayableTarget>, String> {
        let target = {
            let mut state = lock_unpoison(&self.state);
            loop {
                if self.is_cancelled() {
                    return Ok(None);
                }
                if let Some(ref playable) = state.playable {
                    break playable.clone();
                }
                if let Some(ref err) = state.terminal_error {
                    return Err(err.clone());
                }
                if state.stage_b_done {
                    return Err(format!(
                        "audio download ended before playable data arrived for {}",
                        self.video_id
                    ));
                }
                state = self.cv.wait(state).unwrap_or_else(PoisonError::into_inner);
            }
        };

        if let Err(err) = target.buffer.wait_until_ready(STREAM_START_MIN_BYTES) {
            if self.is_cancelled() || target.buffer.is_cancelled() {
                return Ok(None);
            }
            return Err(err);
        }

        if self.is_cancelled() {
            return Ok(None);
        }
        Ok(Some(target))
    }

    fn set_terminal_error(&self, err: String) {
        let mut state = lock_unpoison(&self.state);
        if state.terminal_error.is_none() {
            state.terminal_error = Some(err);
        }
        self.cv.notify_all();
    }

    fn mark_stage_b_done(&self) {
        let mut state = lock_unpoison(&self.state);
        state.stage_b_done = true;
        self.cv.notify_all();
    }

    fn wait_stage_b_done(&self) {
        let mut state = lock_unpoison(&self.state);
        while !state.stage_b_done && !self.is_cancelled() {
            state = self.cv.wait(state).unwrap_or_else(PoisonError::into_inner);
        }
    }

    fn retain_part_guard(&self, guard: PartFileGuard) {
        let mut state = lock_unpoison(&self.state);
        state._retained_part_guards.push(guard);
    }

    fn committed_path(&self) -> Option<PathBuf> {
        lock_unpoison(&self.state).committed_path.clone()
    }

    fn final_summary(&self) -> ProgressiveFinalSummary {
        let state = lock_unpoison(&self.state);
        ProgressiveFinalSummary {
            ext: state.final_ext.clone(),
            acodec: state.final_acodec.clone(),
            format_id: state.final_format_id.clone(),
            bitrate_kbps: state.final_bitrate_kbps,
            duration_secs: state.final_duration_secs,
            seamless_continuation: state.seamless_continuation,
        }
    }
}

fn run_stage_a(session: Arc<ProgressiveSession>, head_prewarmer: Arc<HeadPrewarmer>) {
    let _active_playback = head_prewarmer.begin_active_playback();
    let cancel = || session.is_cancelled();

    if cancel() {
        session.publish_stage_a_result(StageAResult::Failed("cancelled".to_string()));
        return;
    }

    let cache_dir = stream_cache_dir();
    if let Err(err) = fs::create_dir_all(&cache_dir) {
        session.publish_stage_a_result(StageAResult::Failed(format!(
            "failed to create cache dir {}: {err}",
            cache_dir.display()
        )));
        return;
    }

    let (ios_stream, prewarmed_bytes, used_prewarmed_head) =
        if let Some(prewarmed) = head_prewarmer.get_or_wait_in_flight(&session.video_id, &cancel) {
            (prewarmed.stream, Some(prewarmed.bytes), true)
        } else {
            if cancel() {
                session.publish_stage_a_result(StageAResult::Failed("cancelled".to_string()));
                return;
            }
            match resolve_ios_fast_stream(&session.video_id) {
                Ok(stream) => (stream, None, false),
                Err(err) => {
                    session.publish_stage_a_result(StageAResult::Failed(err));
                    return;
                }
            }
        };

    if cancel() {
        session.publish_stage_a_result(StageAResult::Failed("cancelled".to_string()));
        return;
    }

    let safe_ext = sanitize_ext(&ios_stream.ext);
    let ios_format_id = (ios_stream.itag > 0).then(|| ios_stream.itag.to_string());
    let part_path_a = unique_part_path(&cache_dir, &session.video_id, session.quality, &safe_ext);
    let mut part_guard = PartFileGuard::new(part_path_a.clone());
    let mut writer_file = match File::create(&part_path_a) {
        Ok(file) => file,
        Err(err) => {
            session.publish_stage_a_result(StageAResult::Failed(format!(
                "failed to create Stage A part file {}: {err}",
                part_path_a.display()
            )));
            return;
        }
    };

    let mut content_length = ios_stream.content_length.filter(|&n| n > 0);
    let stage_a_buffer = StreamBuffer::new(part_path_a, content_length);
    session.register_buffer(&stage_a_buffer);

    let mut bytes_written: u64 = 0;
    let mut head_prefix = Vec::with_capacity(HEAD_PREFIX_LEN);
    let mut has_published_playable = false;

    if let Some(bytes) = prewarmed_bytes
        && !bytes.is_empty()
    {
        if let Err(err) = writer_file.write_all(&bytes) {
            drop(writer_file);
            drop(part_guard);
            let msg = format!("failed writing prewarmed head: {err}");
            stage_a_buffer.mark_error(msg.clone());
            session.publish_stage_a_result(StageAResult::Failed(msg));
            return;
        }
        let take_n = bytes.len().min(HEAD_PREFIX_LEN);
        head_prefix.extend_from_slice(&bytes[..take_n]);
        bytes_written = bytes.len() as u64;
        stage_a_buffer.advance(bytes_written);

        let min_ready = content_length.map_or(STREAM_START_MIN_BYTES, |total| {
            STREAM_START_MIN_BYTES.min(total)
        });
        if bytes_written >= min_ready {
            session.publish_playable(PlayableTarget {
                buffer: Arc::clone(&stage_a_buffer),
                ext: safe_ext.clone(),
                acodec: ios_stream.acodec.clone(),
                format_id: ios_format_id.clone(),
                bitrate_kbps: ios_stream.bitrate_kbps,
                duration_secs: ios_stream.duration_secs,
                used_prewarmed_head,
                stage_a_used: true,
            });
            has_published_playable = true;
        }
    }

    let mut target_cap = content_length.map_or(IOS_HEAD_MAX_BYTES, |total| {
        total.min(IOS_HEAD_MAX_BYTES)
    });

    if bytes_written < target_cap && !cancel() {
        let user_agent = if ios_stream.user_agent.is_empty() {
            IOS_USER_AGENT
        } else {
            ios_stream.user_agent.as_str()
        };

        let mut write_failed = false;
        let fetch_result: Result<(), String> = (|| {
            let client = ios_http_client()?;
            let range_end = target_cap.saturating_sub(1);
            let mut resp = client
                .get(&ios_stream.url)
                .header(USER_AGENT, user_agent)
                .header(RANGE, format!("bytes={bytes_written}-{range_end}"))
                .send()
                .map_err(|e| format!("Stage A HTTP GET failed for {}: {e}", session.video_id))?;

            let status = resp.status();
            if status.as_u16() == 416 && bytes_written > 0 {
                content_length = Some(bytes_written);
                stage_a_buffer.set_total_len(bytes_written);
                return Ok(());
            }
            if !status.is_success() {
                return Err(format!(
                    "Stage A HTTP GET returned HTTP {status} for {}",
                    session.video_id
                ));
            }

            if let Some(cr_total) = parse_content_range_total(resp.headers()) {
                content_length = Some(cr_total);
                stage_a_buffer.set_total_len(cr_total);
                target_cap = cr_total.min(IOS_HEAD_MAX_BYTES);
            } else if status.as_u16() == 200
                && let Some(cl) = resp.content_length().filter(|&n| n > 0)
            {
                content_length = Some(cl);
                stage_a_buffer.set_total_len(cl);
                target_cap = cl.min(IOS_HEAD_MAX_BYTES);
            }

            let mut chunk = vec![0u8; STREAM_READ_CHUNK_BYTES];
            let mut stream_offset = if status.as_u16() == 200 {
                0
            } else {
                bytes_written
            };

            loop {
                if cancel() {
                    return Err("cancelled".to_string());
                }
                if bytes_written >= target_cap {
                    break;
                }

                let read_n = resp
                    .read(&mut chunk)
                    .map_err(|e| format!("Stage A body read failed: {e}"))?;
                if read_n == 0 {
                    if status.as_u16() == 200
                        && content_length.is_none()
                        && bytes_written > 0
                        && stream_offset >= bytes_written
                    {
                        content_length = Some(bytes_written);
                        stage_a_buffer.set_total_len(bytes_written);
                    }
                    break;
                }

                let usable = if stream_offset < bytes_written {
                    let skip = (bytes_written - stream_offset) as usize;
                    stream_offset = stream_offset.saturating_add(read_n as u64);
                    if skip >= read_n {
                        continue;
                    }
                    &chunk[skip..read_n]
                } else {
                    stream_offset = stream_offset.saturating_add(read_n as u64);
                    &chunk[..read_n]
                };

                let remaining = usize::try_from(target_cap - bytes_written).unwrap_or(usize::MAX);
                let write_slice = &usable[..usable.len().min(remaining)];
                if write_slice.is_empty() {
                    break;
                }

                if let Err(e) = writer_file.write_all(write_slice) {
                    write_failed = true;
                    return Err(format!("Stage A part write failed: {e}"));
                }
                if head_prefix.len() < HEAD_PREFIX_LEN {
                    let need = HEAD_PREFIX_LEN - head_prefix.len();
                    head_prefix.extend_from_slice(&write_slice[..write_slice.len().min(need)]);
                }

                bytes_written = bytes_written.saturating_add(write_slice.len() as u64);
                stage_a_buffer.advance(bytes_written);

                if !has_published_playable && bytes_written >= STREAM_START_MIN_BYTES {
                    session.publish_playable(PlayableTarget {
                        buffer: Arc::clone(&stage_a_buffer),
                        ext: safe_ext.clone(),
                        acodec: ios_stream.acodec.clone(),
                        format_id: ios_format_id.clone(),
                        bitrate_kbps: ios_stream.bitrate_kbps,
                        duration_secs: ios_stream.duration_secs,
                        used_prewarmed_head,
                        stage_a_used: true,
                    });
                    has_published_playable = true;
                }
            }

            Ok(())
        })();

        if let Err(err) = fetch_result {
            if cancel() {
                drop(writer_file);
                drop(part_guard);
                session.publish_stage_a_result(StageAResult::Failed("cancelled".to_string()));
                return;
            }
            if write_failed || !(has_published_playable && bytes_written >= STREAM_START_MIN_BYTES)
            {
                drop(writer_file);
                drop(part_guard);
                stage_a_buffer.mark_error(err.clone());
                session.publish_stage_a_result(StageAResult::Failed(err));
                return;
            }
        }
    }

    if cancel() {
        drop(writer_file);
        drop(part_guard);
        session.publish_stage_a_result(StageAResult::Failed("cancelled".to_string()));
        return;
    }

    if bytes_written == 0 {
        drop(writer_file);
        drop(part_guard);
        let msg = format!("Stage A downloaded zero bytes for {}", session.video_id);
        stage_a_buffer.mark_error(msg.clone());
        session.publish_stage_a_result(StageAResult::Failed(msg));
        return;
    }

    if let Err(err) = writer_file.flush() {
        drop(writer_file);
        drop(part_guard);
        let msg = format!("Stage A flush failed: {err}");
        stage_a_buffer.mark_error(msg.clone());
        session.publish_stage_a_result(StageAResult::Failed(msg));
        return;
    }

    let is_complete = content_length.is_some_and(|total| total > 0 && bytes_written >= total);
    if is_complete && session.quality == AudioQuality::Standard {
        drop(writer_file);
        let safe_id = sanitize_path_component(&session.video_id);
        let final_path = cached_stream_path(&cache_dir, &safe_id, session.quality, &safe_ext);
        stage_a_buffer.set_committed_path(Some(final_path.clone()));
        if let Err(err) = commit_part_to_final(part_guard.path(), &final_path) {
            stage_a_buffer.set_committed_path(None);
            drop(part_guard);
            stage_a_buffer.mark_error(err.clone());
            session.publish_stage_a_result(StageAResult::Failed(err));
            return;
        }
        part_guard.disarm();
        stage_a_buffer.mark_finished(bytes_written, Some(final_path.clone()));

        let meta = ResolvedStream {
            video_id: ios_stream.video_id.clone(),
            url: ios_stream.url.clone(),
            ext: safe_ext.clone(),
            acodec: ios_stream.acodec.clone(),
            format_id: ios_format_id.clone(),
            bitrate_kbps: ios_stream.bitrate_kbps,
            duration_secs: ios_stream.duration_secs,
            user_agent: Some(ios_stream.user_agent.clone()),
            http_headers: Vec::new(),
            filesize: Some(bytes_written),
            available_at: None,
        };
        lock_unpoison(resolved_metadata_cache())
            .insert((session.video_id.clone(), session.quality), meta);
        prune_cache_dir(&cache_dir, MAX_CACHED_STREAM_FILES, &final_path);

        if !has_published_playable {
            session.publish_playable(PlayableTarget {
                buffer: Arc::clone(&stage_a_buffer),
                ext: safe_ext.clone(),
                acodec: ios_stream.acodec.clone(),
                format_id: ios_format_id.clone(),
                bitrate_kbps: ios_stream.bitrate_kbps,
                duration_secs: ios_stream.duration_secs,
                used_prewarmed_head,
                stage_a_used: true,
            });
        }
        {
            let mut state = lock_unpoison(&session.state);
            state.committed_path = Some(final_path);
            state.final_ext = Some(safe_ext);
            state.final_acodec = Some(ios_stream.acodec);
            state.final_format_id = ios_format_id;
            state.final_bitrate_kbps = ios_stream.bitrate_kbps;
            state.final_duration_secs = ios_stream.duration_secs;
            state.seamless_continuation = true;
        }
        session.publish_stage_a_result(StageAResult::Complete);
        return;
    }

    if !has_published_playable && is_complete {
        session.publish_playable(PlayableTarget {
            buffer: Arc::clone(&stage_a_buffer),
            ext: safe_ext.clone(),
            acodec: ios_stream.acodec.clone(),
            format_id: ios_format_id.clone(),
            bitrate_kbps: ios_stream.bitrate_kbps,
            duration_secs: ios_stream.duration_secs,
            used_prewarmed_head,
            stage_a_used: true,
        });
        has_published_playable = true;
    }

    if !has_published_playable {
        drop(writer_file);
        drop(part_guard);
        let msg = format!(
            "Stage A stopped at {bytes_written} bytes before playable threshold for {}",
            session.video_id
        );
        stage_a_buffer.mark_error(msg.clone());
        session.publish_stage_a_result(StageAResult::Failed(msg));
        return;
    }

    session.publish_stage_a_result(StageAResult::PartialHead {
        itag: ios_stream.itag,
        ext: safe_ext,
        content_length,
        bytes_written,
        is_full_track: is_complete,
        head_prefix,
        writer_file,
        part_guard,
        buffer: stage_a_buffer,
    });
}

fn run_stage_b(session: Arc<ProgressiveSession>, ytdlp_worker: Arc<YtdlpWorker>) {
    let cancel = || session.is_cancelled();

    if cancel() {
        session.mark_stage_b_done();
        return;
    }

    let resolve_cancel = || cancel() || session.is_stage_a_complete();
    let resolved = ytdlp_worker.resolve(
        &session.video_id,
        session.quality,
        ResolvePriority::Interactive,
        Some(&resolve_cancel),
    );
    let stream_b = match resolved {
        Ok(stream) => stream,
        Err(err) => {
            if !cancel()
                && let Some(stage_a) = session.take_stage_a_result()
            {
                match stage_a {
                    StageAResult::Complete => {}
                    StageAResult::PartialHead {
                        bytes_written,
                        is_full_track,
                        writer_file,
                        part_guard,
                        buffer,
                        ..
                    } => {
                        drop(writer_file);
                        if is_full_track {
                            session.retain_part_guard(part_guard);
                            buffer.mark_finished(bytes_written, None);
                        } else {
                            drop(part_guard);
                            buffer.mark_error(err);
                        }
                    }
                    StageAResult::Failed(err_a) => {
                        session.set_terminal_error(format!(
                            "stream resolution failed for {} (Stage A: {err_a}; Stage B: {err})",
                            session.video_id
                        ));
                    }
                }
            }
            session.mark_stage_b_done();
            return;
        }
    };

    let Some(stage_a) = session.take_stage_a_result() else {
        session.mark_stage_b_done();
        return;
    };

    if matches!(stage_a, StageAResult::Complete) {
        session.mark_stage_b_done();
        return;
    }

    if cancel() {
        session.mark_stage_b_done();
        return;
    }

    let cache_dir = stream_cache_dir();
    if let Err(err) = fs::create_dir_all(&cache_dir) {
        let msg = format!("failed to create cache dir {}: {err}", cache_dir.display());
        match stage_a {
            StageAResult::Complete => {}
            StageAResult::PartialHead {
                bytes_written,
                is_full_track,
                writer_file,
                part_guard,
                buffer,
                ..
            } => {
                drop(writer_file);
                if is_full_track {
                    session.retain_part_guard(part_guard);
                    buffer.mark_finished(bytes_written, None);
                } else {
                    drop(part_guard);
                    buffer.mark_error(msg);
                }
            }
            StageAResult::Failed(_) => session.set_terminal_error(msg),
        }
        session.mark_stage_b_done();
        return;
    }

    let safe_id = sanitize_path_component(&session.video_id);
    let safe_ext_b = sanitize_ext(&stream_b.ext);
    let cache_key = (session.video_id.clone(), session.quality);

    match stage_a {
        StageAResult::Complete => {
            session.mark_stage_b_done();
        }
        StageAResult::PartialHead {
            itag,
            ext: ext_a,
            content_length,
            bytes_written,
            is_full_track,
            head_prefix,
            mut writer_file,
            mut part_guard,
            buffer: stage_a_buffer,
        } => {
            if wait_for_available_at(stream_b.available_at, &cancel).is_err() {
                drop(writer_file);
                drop(part_guard);
                session.mark_stage_b_done();
                return;
            }

            let is_compatible = check_stage_b_compatibility(
                &stream_b,
                itag,
                &ext_a,
                content_length,
                &head_prefix,
                &cancel,
            );

            if cancel() {
                drop(writer_file);
                drop(part_guard);
                session.mark_stage_b_done();
                return;
            }

            if is_compatible {
                if let Some(sz) = stream_b.filesize
                    && stage_a_buffer.total_len().is_none()
                {
                    stage_a_buffer.set_total_len(sz);
                }

                let expected_total = content_length.or(stream_b.filesize);
                let result = stream_range_into_buffer(
                    &stream_b,
                    &mut writer_file,
                    bytes_written,
                    expected_total,
                    &stage_a_buffer,
                    &cancel,
                    |_, _| {},
                );

                match result {
                    Ok(final_bytes) => {
                        if let Err(err) = writer_file.flush() {
                            drop(writer_file);
                            if is_full_track {
                                session.retain_part_guard(part_guard);
                                stage_a_buffer.mark_finished(bytes_written, None);
                            } else {
                                drop(part_guard);
                                stage_a_buffer
                                    .mark_error(format!("error flushing cache file: {err}"));
                            }
                            session.mark_stage_b_done();
                            return;
                        }
                        drop(writer_file);
                        let final_path =
                            cached_stream_path(&cache_dir, &safe_id, session.quality, &ext_a);
                        stage_a_buffer.set_committed_path(Some(final_path.clone()));
                        if let Err(err) = commit_part_to_final(part_guard.path(), &final_path) {
                            stage_a_buffer.set_committed_path(None);
                            if is_full_track {
                                session.retain_part_guard(part_guard);
                                stage_a_buffer.mark_finished(bytes_written, None);
                            } else {
                                drop(part_guard);
                                stage_a_buffer.mark_error(err);
                            }
                            session.mark_stage_b_done();
                            return;
                        }
                        part_guard.disarm();
                        stage_a_buffer.mark_finished(final_bytes, Some(final_path.clone()));

                        lock_unpoison(resolved_metadata_cache())
                            .insert(cache_key, stream_b.clone());
                        prune_cache_dir(&cache_dir, MAX_CACHED_STREAM_FILES, &final_path);

                        {
                            let mut state = lock_unpoison(&session.state);
                            state.seamless_continuation = true;
                            state.committed_path = Some(final_path);
                            state.final_ext = Some(ext_a);
                            state.final_acodec = Some(stream_b.acodec.clone());
                            state.final_format_id = stream_b.format_id.clone();
                            state.final_bitrate_kbps = stream_b.bitrate_kbps;
                            state.final_duration_secs = stream_b.duration_secs;
                        }
                    }
                    Err(err) => {
                        drop(writer_file);
                        if cancel() {
                            drop(part_guard);
                        } else if is_full_track {
                            session.retain_part_guard(part_guard);
                            stage_a_buffer.mark_finished(bytes_written, None);
                        } else {
                            drop(part_guard);
                            stage_a_buffer.mark_error(err);
                        }
                    }
                }
                session.mark_stage_b_done();
            } else {
                // Stage B format upgrades/differs from Stage A (e.g., 128k AAC -> 256k Opus/AAC).
                // Download and commit the full Stage B file before publishing handoff so the
                // playback decoder opens the complete seekable file with full WebM Cues/moov.
                drop(writer_file);

                let part_path_b =
                    unique_part_path(&cache_dir, &session.video_id, session.quality, &safe_ext_b);
                let mut part_guard_b = PartFileGuard::new(part_path_b.clone());
                let mut file_b = match File::create(&part_path_b) {
                    Ok(file) => file,
                    Err(err) => {
                        let msg = format!(
                            "failed to create Stage B fallback part file {}: {err}",
                            part_path_b.display()
                        );
                        if is_full_track {
                            session.retain_part_guard(part_guard);
                            stage_a_buffer.mark_finished(bytes_written, None);
                        } else {
                            stage_a_buffer.mark_error(msg);
                            drop(part_guard);
                        }
                        session.mark_stage_b_done();
                        return;
                    }
                };

                let stage_b_buffer = StreamBuffer::new(part_path_b, stream_b.filesize);
                session.register_buffer(&stage_b_buffer);

                let result = stream_range_into_buffer(
                    &stream_b,
                    &mut file_b,
                    0,
                    stream_b.filesize,
                    &stage_b_buffer,
                    &cancel,
                    |_, _| {},
                );

                match result {
                    Ok(final_bytes) => {
                        if let Err(err) = file_b.flush() {
                            drop(file_b);
                            drop(part_guard_b);
                            let msg = format!("error flushing Stage B fallback file: {err}");
                            stage_b_buffer.mark_error(msg.clone());
                            if is_full_track {
                                session.retain_part_guard(part_guard);
                                stage_a_buffer.mark_finished(bytes_written, None);
                            } else {
                                stage_a_buffer.mark_error(msg);
                                drop(part_guard);
                            }
                            session.mark_stage_b_done();
                            return;
                        }
                        drop(file_b);
                        let final_path =
                            cached_stream_path(&cache_dir, &safe_id, session.quality, &safe_ext_b);
                        stage_b_buffer.set_committed_path(Some(final_path.clone()));
                        if let Err(err) = commit_part_to_final(part_guard_b.path(), &final_path) {
                            stage_b_buffer.set_committed_path(None);
                            drop(part_guard_b);
                            stage_b_buffer.mark_error(err.clone());
                            if is_full_track {
                                session.retain_part_guard(part_guard);
                                stage_a_buffer.mark_finished(bytes_written, None);
                            } else {
                                stage_a_buffer.mark_error(err);
                                drop(part_guard);
                            }
                            session.mark_stage_b_done();
                            return;
                        }
                        part_guard_b.disarm();
                        stage_b_buffer.mark_finished(final_bytes, Some(final_path.clone()));

                        lock_unpoison(resolved_metadata_cache())
                            .insert(cache_key, stream_b.clone());
                        prune_cache_dir(&cache_dir, MAX_CACHED_STREAM_FILES, &final_path);

                        {
                            let mut state = lock_unpoison(&session.state);
                            state.seamless_continuation = false;
                            state.committed_path = Some(final_path.clone());
                            state.final_ext = Some(safe_ext_b.clone());
                            state.final_acodec = Some(stream_b.acodec.clone());
                            state.final_format_id = stream_b.format_id.clone();
                            state.final_bitrate_kbps = stream_b.bitrate_kbps;
                            state.final_duration_secs = stream_b.duration_secs;
                        }
                        session.retain_part_guard(part_guard);
                        session.publish_handoff(HandoffTarget {
                            buffer: Arc::clone(&stage_b_buffer),
                            committed_path: Some(final_path),
                            ext: safe_ext_b,
                            acodec: stream_b.acodec,
                            format_id: stream_b.format_id,
                            bitrate_kbps: stream_b.bitrate_kbps,
                            duration_secs: stream_b.duration_secs,
                        });
                        stage_a_buffer.mark_finished(bytes_written, None);
                    }
                    Err(err) => {
                        drop(file_b);
                        drop(part_guard_b);
                        if cancel() {
                            drop(part_guard);
                        } else {
                            stage_b_buffer.mark_error(err.clone());
                            if is_full_track {
                                session.retain_part_guard(part_guard);
                                stage_a_buffer.mark_finished(bytes_written, None);
                            } else {
                                stage_a_buffer.mark_error(err);
                                drop(part_guard);
                            }
                        }
                    }
                }
                session.mark_stage_b_done();
            }
        }
        StageAResult::Failed(_) => {
            if wait_for_available_at(stream_b.available_at, &cancel).is_err() {
                session.mark_stage_b_done();
                return;
            }

            let part_path_b =
                unique_part_path(&cache_dir, &session.video_id, session.quality, &safe_ext_b);
            let mut part_guard_b = PartFileGuard::new(part_path_b.clone());
            let mut file_b = match File::create(&part_path_b) {
                Ok(file) => file,
                Err(err) => {
                    session.set_terminal_error(format!(
                        "failed to create Stage B part file {}: {err}",
                        part_path_b.display()
                    ));
                    session.mark_stage_b_done();
                    return;
                }
            };

            let stage_b_buffer = StreamBuffer::new(part_path_b, stream_b.filesize);
            session.register_buffer(&stage_b_buffer);

            let mut has_published_playable = false;
            let session_ref = &session;
            let stage_b_ref = &stage_b_buffer;
            let ext_b_ref = &safe_ext_b;
            let acodec_b_ref = &stream_b.acodec;
            let format_id_b_ref = &stream_b.format_id;
            let bitrate_b = stream_b.bitrate_kbps;
            let duration_b = stream_b.duration_secs;

            let result = stream_range_into_buffer(
                &stream_b,
                &mut file_b,
                0,
                stream_b.filesize,
                &stage_b_buffer,
                &cancel,
                |downloaded, expected| {
                    if !has_published_playable {
                        let min_ready = expected
                            .map_or(STREAM_START_MIN_BYTES, |t| STREAM_START_MIN_BYTES.min(t));
                        if downloaded >= min_ready {
                            session_ref.publish_playable(PlayableTarget {
                                buffer: Arc::clone(stage_b_ref),
                                ext: ext_b_ref.clone(),
                                acodec: acodec_b_ref.clone(),
                                format_id: format_id_b_ref.clone(),
                                bitrate_kbps: bitrate_b,
                                duration_secs: duration_b,
                                used_prewarmed_head: false,
                                stage_a_used: false,
                            });
                            has_published_playable = true;
                        }
                    }
                },
            );

            match result {
                Ok(final_bytes) => {
                    if let Err(err) = file_b.flush() {
                        drop(file_b);
                        drop(part_guard_b);
                        let msg = format!("error flushing Stage B file: {err}");
                        stage_b_buffer.mark_error(msg.clone());
                        if !has_published_playable {
                            session.set_terminal_error(msg);
                        }
                        session.mark_stage_b_done();
                        return;
                    }
                    drop(file_b);
                    let final_path =
                        cached_stream_path(&cache_dir, &safe_id, session.quality, &safe_ext_b);
                    stage_b_buffer.set_committed_path(Some(final_path.clone()));
                    if let Err(err) = commit_part_to_final(part_guard_b.path(), &final_path) {
                        stage_b_buffer.set_committed_path(None);
                        drop(part_guard_b);
                        stage_b_buffer.mark_error(err.clone());
                        if !has_published_playable {
                            session.set_terminal_error(err);
                        }
                        session.mark_stage_b_done();
                        return;
                    }
                    part_guard_b.disarm();
                    stage_b_buffer.mark_finished(final_bytes, Some(final_path.clone()));

                    lock_unpoison(resolved_metadata_cache()).insert(cache_key, stream_b.clone());
                    prune_cache_dir(&cache_dir, MAX_CACHED_STREAM_FILES, &final_path);

                    {
                        let mut state = lock_unpoison(&session.state);
                        state.seamless_continuation = false;
                        state.committed_path = Some(final_path);
                        state.final_ext = Some(safe_ext_b.clone());
                        state.final_acodec = Some(stream_b.acodec.clone());
                        state.final_format_id = stream_b.format_id.clone();
                        state.final_bitrate_kbps = stream_b.bitrate_kbps;
                        state.final_duration_secs = stream_b.duration_secs;
                    }
                    if !has_published_playable {
                        session.publish_playable(PlayableTarget {
                            buffer: Arc::clone(&stage_b_buffer),
                            ext: safe_ext_b,
                            acodec: stream_b.acodec,
                            format_id: stream_b.format_id,
                            bitrate_kbps: stream_b.bitrate_kbps,
                            duration_secs: stream_b.duration_secs,
                            used_prewarmed_head: false,
                            stage_a_used: false,
                        });
                    }
                }
                Err(err) => {
                    drop(file_b);
                    drop(part_guard_b);
                    if !cancel() {
                        stage_b_buffer.mark_error(err.clone());
                        if !has_published_playable {
                            session.set_terminal_error(err);
                        }
                    }
                }
            }
            session.mark_stage_b_done();
        }
    }
}

fn check_stage_b_compatibility(
    stream_b: &ResolvedStream,
    itag_a: u32,
    ext_a: &str,
    content_length_a: Option<u64>,
    head_prefix_a: &[u8],
    cancel: &dyn Fn() -> bool,
) -> bool {
    let ext_b = sanitize_ext(&stream_b.ext);
    if ext_b != sanitize_ext(ext_a) {
        return false;
    }

    if let Some(ref fid) = stream_b.format_id {
        let itag_str = itag_a.to_string();
        if fid.trim() != itag_str {
            return false;
        }
    }

    if let (Some(len_a), Some(len_b)) = (content_length_a, stream_b.filesize) {
        return len_a == len_b;
    }

    if head_prefix_a.is_empty() {
        return false;
    }

    match fetch_head_prefix_probe(stream_b, head_prefix_a.len(), cancel) {
        Ok(probe) => probe.len() >= head_prefix_a.len() && &probe[..head_prefix_a.len()] == head_prefix_a,
        Err(_) => false,
    }
}

fn fetch_head_prefix_probe(
    stream: &ResolvedStream,
    prefix_len: usize,
    cancel: &dyn Fn() -> bool,
) -> Result<Vec<u8>, String> {
    let client = http_client()?;
    let range_end = prefix_len.saturating_sub(1);
    let mut retries_403 = 0usize;

    loop {
        if cancel() {
            return Err("cancelled".to_string());
        }

        let req = build_stream_request(client, stream, format!("bytes=0-{range_end}"));
        let mut resp = req
            .send()
            .map_err(|e| format!("head prefix probe failed: {e}"))?;
        let status = resp.status();

        if status.as_u16() == 403 && retries_403 < STAGE_B_403_MAX_RETRIES {
            retries_403 += 1;
            sleep_cancellable(STAGE_B_403_BACKOFF, cancel)?;
            continue;
        }
        if !status.is_success() {
            return Err(format!("head prefix probe returned HTTP {status}"));
        }

        let mut out = Vec::with_capacity(prefix_len);
        let mut buf = [0u8; HEAD_PREFIX_LEN];
        while out.len() < prefix_len {
            if cancel() {
                return Err("cancelled".to_string());
            }
            let need = (prefix_len - out.len()).min(buf.len());
            let read_n = resp
                .read(&mut buf[..need])
                .map_err(|e| format!("head prefix probe read failed: {e}"))?;
            if read_n == 0 {
                break;
            }
            out.extend_from_slice(&buf[..read_n]);
        }
        return Ok(out);
    }
}

fn wait_for_available_at(available_at: Option<u64>, cancel: &dyn Fn() -> bool) -> Result<(), String> {
    let Some(avail) = available_at else {
        return Ok(());
    };
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);
    let wait_secs = (avail as f64 - now + 0.3).clamp(0.0, 10.0);
    if wait_secs > 0.025 {
        sleep_cancellable(Duration::from_secs_f64(wait_secs), cancel)?;
    }
    Ok(())
}

fn sleep_cancellable(duration: Duration, cancel: &dyn Fn() -> bool) -> Result<(), String> {
    let deadline = Instant::now() + duration;
    while Instant::now() < deadline {
        if cancel() {
            return Err("cancelled".to_string());
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        thread::sleep(remaining.min(CANCEL_SLEEP_SLICE));
    }
    if cancel() {
        return Err("cancelled".to_string());
    }
    Ok(())
}

fn build_stream_request(
    client: &Client,
    stream: &ResolvedStream,
    range_header: String,
) -> reqwest::blocking::RequestBuilder {
    let mut req = client.get(&stream.url);
    let mut has_ua = false;
    for (name, val) in &stream.http_headers {
        if name.eq_ignore_ascii_case("range") {
            continue;
        }
        if name.eq_ignore_ascii_case("user-agent") {
            has_ua = true;
        }
        req = req.header(name.as_str(), val.as_str());
    }
    if !has_ua
        && let Some(ref ua) = stream.user_agent
        && !ua.is_empty()
    {
        req = req.header(USER_AGENT, ua.as_str());
    }
    req.header(RANGE, range_header)
}

fn stream_range_into_buffer<F>(
    stream: &ResolvedStream,
    file: &mut File,
    start_offset: u64,
    initial_expected_total: Option<u64>,
    buffer: &StreamBuffer,
    cancel: &dyn Fn() -> bool,
    mut on_progress: F,
) -> Result<u64, String>
where
    F: FnMut(u64, Option<u64>),
{
    let video_id = stream.video_id.as_str();
    let client = http_client()?;
    let mut buf = vec![0u8; DOWNLOAD_CHUNK_BYTES];
    let mut total_bytes = start_offset;
    let mut expected_total = initial_expected_total.filter(|&n| n > 0);
    let mut range_chunk = RANGE_CHUNK_BYTES;
    let mut retries_403 = 0usize;
    let mut hit_416 = false;

    loop {
        if cancel() {
            return Err("cancelled".to_string());
        }
        if let Some(total) = expected_total
            && total_bytes >= total
        {
            break;
        }

        let range_end = match expected_total {
            Some(total) if total > 0 => (total_bytes + range_chunk - 1).min(total - 1),
            _ => total_bytes + range_chunk - 1,
        };

        let req = build_stream_request(client, stream, format!("bytes={total_bytes}-{range_end}"));
        let mut resp = req
            .send()
            .map_err(|e| format!("failed to download stream for {video_id}: {e}"))?;
        let status = resp.status();

        if status.as_u16() == 403 {
            if retries_403 < STAGE_B_403_MAX_RETRIES {
                retries_403 += 1;
                if total_bytes == 0 && range_chunk > MIN_RANGE_CHUNK_BYTES {
                    range_chunk = MIN_RANGE_CHUNK_BYTES;
                }
                sleep_cancellable(STAGE_B_403_BACKOFF, cancel)?;
                continue;
            }
            return Err(format!(
                "stream download returned HTTP {status} for {video_id}"
            ));
        }

        if status.as_u16() == 416 && total_bytes > 0 {
            hit_416 = true;
            break;
        }
        if !status.is_success() {
            return Err(format!(
                "stream download returned HTTP {status} for {video_id}"
            ));
        }

        retries_403 = 0;

        if let Some(cr_total) = parse_content_range_total(resp.headers()) {
            expected_total = Some(cr_total);
            buffer.set_total_len(cr_total);
        } else if status.as_u16() == 200
            && let Some(cl) = resp.content_length().filter(|&n| n > 0)
        {
            expected_total = Some(cl);
            buffer.set_total_len(cl);
        }

        let mut stream_offset = if status.as_u16() == 200 {
            0
        } else {
            total_bytes
        };
        let mut chunk_bytes = 0u64;

        loop {
            if cancel() {
                return Err("cancelled".to_string());
            }
            let read_n = resp
                .read(&mut buf)
                .map_err(|e| format!("error reading audio stream body: {e}"))?;
            if read_n == 0 {
                break;
            }

            let write_slice = if stream_offset < total_bytes {
                let skip = (total_bytes - stream_offset) as usize;
                stream_offset = stream_offset.saturating_add(read_n as u64);
                if skip >= read_n {
                    continue;
                }
                &buf[skip..read_n]
            } else {
                stream_offset = stream_offset.saturating_add(read_n as u64);
                &buf[..read_n]
            };

            file.write_all(write_slice)
                .map_err(|e| format!("error writing cache file: {e}"))?;
            chunk_bytes = chunk_bytes.saturating_add(write_slice.len() as u64);
            total_bytes = total_bytes.saturating_add(write_slice.len() as u64);
            buffer.advance(total_bytes);
            on_progress(total_bytes, expected_total);
        }

        if status.as_u16() != 206 || chunk_bytes == 0 {
            break;
        }
        if let Some(total) = expected_total
            && total_bytes >= total
        {
            break;
        }
    }

    if total_bytes == 0 {
        return Err(format!("downloaded empty audio stream for {video_id}"));
    }
    if !hit_416
        && let Some(expected) = expected_total
        && total_bytes < expected
    {
        return Err(format!(
            "truncated audio stream for {video_id}: got {total_bytes} of {expected} bytes"
        ));
    }
    Ok(total_bytes)
}

fn parse_content_range_total(headers: &reqwest::header::HeaderMap) -> Option<u64> {
    headers
        .get(CONTENT_RANGE)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.rsplit_once('/').map(|(_, total)| total))
        .and_then(|total_str| total_str.trim().parse::<u64>().ok())
        .filter(|&n| n > 0)
}

fn unique_part_path(
    cache_dir: &Path,
    video_id: &str,
    quality: AudioQuality,
    safe_ext: &str,
) -> PathBuf {
    static PART_SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = PART_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let safe_id = sanitize_path_component(video_id);
    let tier = quality.cache_tier();
    cache_dir.join(format!("{safe_id}.{tier}.{safe_ext}.{pid}.{seq}.part"))
}

fn cached_stream_path(
    cache_dir: &Path,
    safe_id: &str,
    quality: AudioQuality,
    safe_ext: &str,
) -> PathBuf {
    let tier = quality.cache_tier();
    cache_dir.join(format!("{safe_id}.{tier}.{safe_ext}"))
}

fn ytdlp_auth_from_credentials(creds: &AuthCredentials) -> Option<YtdlpAuthConfig> {
    let cookie = creds.cookie.trim();
    if cookie.is_empty() {
        return None;
    }
    Some(YtdlpAuthConfig {
        cookie: cookie.to_string(),
        auth_user: creds
            .auth_user
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned),
    })
}

fn infer_bitrate_kbps(bytes: u64, duration_secs: Option<f64>) -> Option<u32> {
    let dur = duration_secs.filter(|d| d.is_finite() && *d > 0.0)?;
    if bytes == 0 {
        return None;
    }
    let kbps = ((bytes as f64) * 8.0 / dur / 1000.0).round();
    if !kbps.is_finite() || kbps < 1.0 || kbps > f64::from(u32::MAX) {
        return None;
    }
    Some(kbps as u32)
}

fn infer_bitrate_kbps_from_path(path: &Path, duration_secs: Option<f64>) -> Option<u32> {
    let len = fs::metadata(path).ok()?.len();
    infer_bitrate_kbps(len, duration_secs)
}

fn apply_handoff_fade_in(
    pcm: &mut [f32],
    channels: usize,
    remaining: &mut usize,
    total: usize,
) {
    if *remaining == 0 || total == 0 || channels == 0 {
        return;
    }
    let frames = pcm.len() / channels;
    let to_fade = frames.min(*remaining);
    let done_before = total.saturating_sub(*remaining);
    let denom = total as f32;
    for (frame_idx, frame) in pcm.chunks_exact_mut(channels).take(to_fade).enumerate() {
        let gain = (done_before + frame_idx) as f32 / denom;
        for sample in frame {
            *sample *= gain;
        }
    }
    *remaining = remaining.saturating_sub(to_fade);
}

fn commit_part_to_final(part_path: &Path, final_path: &Path) -> Result<(), String> {
    if let Err(rename_err) = fs::rename(part_path, final_path) {
        if fs::metadata(final_path).is_ok_and(|m| m.len() > 0) {
            let _ = fs::remove_file(part_path);
        } else {
            let _ = fs::remove_file(part_path);
            return Err(format!(
                "failed to commit cached audio file {}: {rename_err}",
                final_path.display()
            ));
        }
    }
    Ok(())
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
        MusicProvider::YouTubeMusic => run_playback_session(&shared, generation, &track_id),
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
            if let Some(session) = state.active_session.take() {
                session.cancel();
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

struct ActiveSessionCleanupGuard<'a> {
    shared: &'a EngineShared,
    session: Option<Arc<ProgressiveSession>>,
}

impl Drop for ActiveSessionCleanupGuard<'_> {
    fn drop(&mut self) {
        if let Some(ref session) = self.session {
            let mut state = lock_unpoison(&self.shared.state);
            if state
                .active_session
                .as_ref()
                .is_some_and(|active| Arc::ptr_eq(active, session))
            {
                state.active_session = None;
            }
        }
    }
}

fn run_playback_session(
    shared: &Arc<EngineShared>,
    generation: u64,
    video_id: &str,
) -> Result<(), String> {
    if !shared.is_current(generation) {
        return Ok(());
    }

    let quality = shared.audio_quality();
    let mut session_cleanup = ActiveSessionCleanupGuard {
        shared,
        session: None,
    };
    let mut session: Option<Arc<ProgressiveSession>> = None;
    let mut progressive_source: Option<(Arc<StreamBuffer>, String)> = None;
    let mut stream_duration: Option<f64> = None;
    let mut initial_codec: Option<String> = None;
    let mut initial_bitrate_kbps: Option<u32> = None;

    let cached_decoder =
        if let Some((cached_path, cached_ext)) = find_cached_stream(video_id, quality) {
            touch_file_mtime(&cached_path);
            match AudioTrackDecoder::open_file(&cached_path, Some(&cached_ext)) {
                Ok(dec) => {
                    let cached_meta = lock_unpoison(resolved_metadata_cache())
                        .get(&(video_id.to_string(), quality))
                        .cloned();
                    stream_duration = cached_meta.as_ref().and_then(|s| s.duration_secs);
                    let effective_duration = dec.duration_secs().or(stream_duration);
                    initial_codec = cached_meta
                        .as_ref()
                        .and_then(|s| format_codec_label(&s.acodec))
                        .or_else(|| format_codec_label(dec.codec_label()));
                    initial_bitrate_kbps = cached_meta
                        .as_ref()
                        .and_then(|s| s.bitrate_kbps)
                        .or_else(|| infer_bitrate_kbps_from_path(&cached_path, effective_duration));
                    Some(dec)
                }
                Err(_) => {
                    let _ = fs::remove_file(&cached_path);
                    None
                }
            }
        } else {
            None
        };

    let mut decoder = if let Some(dec) = cached_decoder {
        dec
    } else {
        let prog = ProgressiveSession::start(
            video_id.to_string(),
            quality,
            Arc::clone(&shared.ytdlp_worker),
            Arc::clone(&shared.head_prewarmer),
        );
        {
            let mut state = lock_unpoison(&shared.state);
            if !shared.is_current(generation) {
                drop(state);
                prog.cancel();
                return Ok(());
            }
            state.active_session = Some(Arc::clone(&prog));
        }
        session_cleanup.session = Some(Arc::clone(&prog));

        let playable = match prog.wait_for_playable() {
            Ok(Some(target)) => target,
            Ok(None) => return Ok(()),
            Err(_) if !shared.is_current(generation) || prog.is_cancelled() => return Ok(()),
            Err(err) => {
                prog.cancel();
                return Err(err);
            }
        };

        if !shared.is_current(generation) || prog.is_cancelled() {
            prog.cancel();
            return Ok(());
        }

        let dec = match AudioTrackDecoder::open_progressive(
            &playable.buffer,
            Some(&playable.ext),
            video_id,
        ) {
            Ok(d) => d,
            Err(_) if !shared.is_current(generation) || prog.is_cancelled() => return Ok(()),
            Err(err) => {
                prog.cancel();
                return Err(err);
            }
        };

        stream_duration = playable.duration_secs;
        initial_codec = format_codec_label(&playable.acodec)
            .or_else(|| format_codec_label(dec.codec_label()));
        initial_bitrate_kbps = playable.bitrate_kbps;
        progressive_source = Some((Arc::clone(&playable.buffer), playable.ext.clone()));
        session = Some(prog);
        dec
    };

    if !shared.is_current(generation) {
        return Ok(());
    }

    let resolved_duration = decoder.duration_secs().or(stream_duration);
    let should_wake_meta = {
        let mut state = lock_unpoison(&shared.state);
        if !shared.is_current(generation) {
            return Ok(());
        }
        if let Some(dur) = resolved_duration
            && dur.is_finite()
            && dur > 0.0
        {
            state.duration_secs = dur;
        }
        let updated = initial_codec.is_some() || initial_bitrate_kbps.is_some();
        if let Some(codec) = initial_codec {
            state.codec = Some(codec);
        }
        if let Some(kbps) = initial_bitrate_kbps {
            state.bitrate_kbps = Some(kbps);
        }
        updated
    };
    if should_wake_meta {
        shared.wake_ui();
    }

    let mut output: Option<ActiveAudioOutput> = None;
    let mut local_output_epoch: u64 = 0;
    let mut output_rate = 0u32;
    let mut output_channels = 0u16;
    let mut initial_base_secs = 0.0f64;
    let mut resume_seek_secs: Option<f64> = None;
    let mut has_decoded_audio = false;
    let mut last_ui_wake = Instant::now();
    let mut eq_processor: Option<eq::EqProcessor> = None;
    let mut eq_version: u64 = 0;
    let mut handoff_fade_remaining: usize = 0;
    let mut handoff_fade_total: usize = 0;

    'session: loop {
        let is_session_cancelled = session.as_ref().is_some_and(|s| s.is_cancelled());
        if !shared.is_current(generation) || is_session_cancelled {
            break 'session;
        }

        if output.is_some() && shared.is_output_stale(generation, local_output_epoch) {
            if !handle_detached_output(shared, generation, &mut output, &mut resume_seek_secs) {
                break 'session;
            }
            continue 'session;
        }

        if let Some(ref prog) = session
            && prog.has_handoff()
            && let Some(handoff) = prog.take_handoff()
        {
            let next_decoder_res = if let Some(ref committed_path) = handoff.committed_path {
                AudioTrackDecoder::open_file(committed_path, Some(&handoff.ext)).or_else(|_| {
                    AudioTrackDecoder::open_progressive(
                        &handoff.buffer,
                        Some(&handoff.ext),
                        video_id,
                    )
                })
            } else {
                AudioTrackDecoder::open_progressive(&handoff.buffer, Some(&handoff.ext), video_id)
            };
            let mut next_decoder = match next_decoder_res {
                Ok(d) => d,
                Err(_) if !shared.is_current(generation) || prog.is_cancelled() => break 'session,
                Err(err) => return Err(err),
            };
            let next_progressive = (Arc::clone(&handoff.buffer), handoff.ext.clone());

            let handoff_duration = next_decoder.duration_secs().or(handoff.duration_secs);
            let handoff_codec = format_codec_label(&handoff.acodec)
                .or_else(|| format_codec_label(next_decoder.codec_label()));
            {
                let mut state = lock_unpoison(&shared.state);
                if shared.is_current(generation) {
                    if let Some(dur) = handoff_duration
                        && dur.is_finite()
                        && dur > 0.0
                    {
                        state.duration_secs = dur;
                    }
                    let effective_duration = handoff_duration
                        .filter(|d| d.is_finite() && *d > 0.0)
                        .or_else(|| (state.duration_secs > 0.0).then_some(state.duration_secs));
                    let handoff_bitrate = handoff.bitrate_kbps.or_else(|| {
                        handoff
                            .committed_path
                            .as_deref()
                            .and_then(|path| infer_bitrate_kbps_from_path(path, effective_duration))
                    });
                    if handoff_codec.is_some() {
                        state.codec = handoff_codec;
                    }
                    state.bitrate_kbps = handoff_bitrate;
                }
            }
            shared.wake_ui();

            if peek_pending_seek(shared).is_some() {
                decoder = next_decoder;
                progressive_source = Some(next_progressive);
                handoff_fade_total = HANDOFF_FADE_FRAMES;
                handoff_fade_remaining = HANDOFF_FADE_FRAMES;
                continue 'session;
            }

            let resume_pos = {
                let state = lock_unpoison(&shared.state);
                if !shared.is_current(generation) {
                    break 'session;
                }
                state.compute_position_secs()
            };

            let positioned_secs = if resume_pos > 0.05 {
                match next_decoder.seek(resume_pos) {
                    Ok(SeekOutcome::Seeked(actual_secs)) => actual_secs,
                    Ok(SeekOutcome::EndOfStream) => {
                        release_audio_output(output.take());
                        resume_seek_secs = None;
                        mark_track_ended(shared, generation, video_id);
                        decoder = next_decoder;
                        progressive_source = Some(next_progressive);
                        if !wait_after_ended(shared, generation) {
                            break 'session;
                        }
                        continue 'session;
                    }
                    Err(_) if !shared.is_current(generation) || prog.is_cancelled() => {
                        break 'session;
                    }
                    Err(err) => return Err(err),
                }
            } else {
                0.0
            };

            if !shared.is_current(generation) || prog.is_cancelled() {
                break 'session;
            }

            if peek_pending_seek(shared).is_some() {
                decoder = next_decoder;
                progressive_source = Some(next_progressive);
                handoff_fade_total = HANDOFF_FADE_FRAMES;
                handoff_fade_remaining = HANDOFF_FADE_FRAMES;
                continue 'session;
            }

            if let Some(ref out) = output {
                out.flush();
            }
            shared.flush_airplay_and_delay();
            if let Some(ref mut eq) = eq_processor {
                eq.reset_state();
            }

            initial_base_secs = positioned_secs;
            resume_seek_secs = None;
            handoff_fade_total = HANDOFF_FADE_FRAMES;
            handoff_fade_remaining = HANDOFF_FADE_FRAMES;
            let output_detached = {
                let mut state = lock_unpoison(&shared.state);
                if !shared.is_current(generation) {
                    break 'session;
                }
                state.base_secs = positioned_secs;
                state.fallback_position_secs = positioned_secs;
                if output.is_some() && state.output_epoch == local_output_epoch {
                    state.heard_offset_frames =
                        output.as_ref().map_or(0, ActiveAudioOutput::heard_frames);
                    false
                } else {
                    state.heard_offset_frames = 0;
                    output.is_some()
                }
            };
            last_ui_wake = Instant::now();
            decoder = next_decoder;
            progressive_source = Some(next_progressive);
            if output_detached {
                if !handle_detached_output(shared, generation, &mut output, &mut resume_seek_secs) {
                    break 'session;
                }
                continue 'session;
            }
        }

        if let Some((target_secs, seek_seq)) = peek_pending_seek(shared) {
            let seek_res = apply_seek(
                shared,
                generation,
                &mut decoder,
                progressive_source.as_ref(),
                video_id,
                output.as_ref().map(|out| (out, local_output_epoch)),
                target_secs,
                seek_seq,
                session.as_deref(),
            );
            match seek_res {
                Ok(SeekApplyResult::Ready(base_secs)) => {
                    initial_base_secs = base_secs;
                    resume_seek_secs = None;
                    last_ui_wake = Instant::now();
                    if let Some(ref mut eq) = eq_processor {
                        eq.reset_state();
                    }
                    if output.is_some() && shared.is_output_stale(generation, local_output_epoch) {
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
                }
                Ok(SeekApplyResult::EndOfStream) => {
                    release_audio_output(output.take());
                    resume_seek_secs = None;
                    mark_track_ended(shared, generation, video_id);
                    if !wait_after_ended(shared, generation) {
                        break 'session;
                    }
                    continue 'session;
                }
                Ok(SeekApplyResult::HandoffNeeded) => continue 'session,
                Ok(SeekApplyResult::Cancelled) => break 'session,
                Err(_)
                    if !shared.is_current(generation)
                        || session.as_ref().is_some_and(|s| s.is_cancelled()) =>
                {
                    break 'session;
                }
                Err(err) => return Err(err),
            }
        }

        if shared.is_paused(generation) {
            if !park_while_paused(shared, generation, &mut output, &mut resume_seek_secs, false) {
                break 'session;
            }
            continue 'session;
        }

        if let Some(resume_pos) = resume_seek_secs.take() {
            match seek_decoder_with_progressive_reopen(
                &mut decoder,
                progressive_source.as_ref(),
                video_id,
                resume_pos,
            ) {
                Ok(SeekOutcome::Seeked(actual_secs)) => {
                    if let Some(ref mut eq) = eq_processor {
                        eq.reset_state();
                    }
                    initial_base_secs = actual_secs;
                    {
                        let mut state = lock_unpoison(&shared.state);
                        if !shared.is_current(generation) {
                            break 'session;
                        }
                        state.base_secs = actual_secs;
                        state.fallback_position_secs = actual_secs;
                        state.heard_offset_frames = 0;
                    }
                    last_ui_wake = Instant::now();
                }
                Ok(SeekOutcome::EndOfStream) => {
                    if session.as_ref().is_some_and(|s| s.has_handoff()) {
                        resume_seek_secs = Some(resume_pos);
                        continue 'session;
                    }
                    release_audio_output(output.take());
                    mark_track_ended(shared, generation, video_id);
                    if !wait_after_ended(shared, generation) {
                        break 'session;
                    }
                    continue 'session;
                }
                Err(_)
                    if !shared.is_current(generation)
                        || session.as_ref().is_some_and(|s| s.is_cancelled()) =>
                {
                    break 'session;
                }
                Err(_) if session.as_ref().is_some_and(|s| s.has_handoff()) => {
                    resume_seek_secs = Some(resume_pos);
                    continue 'session;
                }
                Err(err) => return Err(err),
            }
        }

        let next_frame = match decoder.next_pcm() {
            Ok(frame) => frame,
            Err(_)
                if !shared.is_current(generation)
                    || session.as_ref().is_some_and(|s| s.is_cancelled()) =>
            {
                break 'session;
            }
            Err(_) if session.as_ref().is_some_and(|s| s.has_handoff()) => {
                continue 'session;
            }
            Err(err) => return Err(err),
        };

        let Some((sample_rate, channels)) = next_frame else {
            if session.as_ref().is_some_and(|s| s.has_handoff()) {
                continue 'session;
            }
            if output.is_some() && shared.is_output_stale(generation, local_output_epoch) {
                if !handle_detached_output(shared, generation, &mut output, &mut resume_seek_secs) {
                    break 'session;
                }
                continue 'session;
            }
            let Some(out) = output.clone() else {
                if has_decoded_audio {
                    mark_track_ended(shared, generation, video_id);
                    if !wait_after_ended(shared, generation) {
                        break 'session;
                    }
                    continue 'session;
                }
                return Err(format!("decoded zero audio frames for {video_id}"));
            };
            if !shared.is_current(generation) {
                break 'session;
            }
            match drain_sync_delay_tail(
                shared,
                generation,
                &out,
                local_output_epoch,
                output_rate,
                output_channels,
                &mut last_ui_wake,
            )? {
                PushResult::Pushed => {}
                PushResult::SeekRequested => continue 'session,
                PushResult::Paused => {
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
                    match recover_from_device_lost(
                        shared,
                        generation,
                        &mut decoder,
                        progressive_source.as_ref(),
                        video_id,
                        session.as_deref(),
                        &mut eq_processor,
                        &mut output,
                        (output_rate, output_channels),
                    )? {
                        DeviceLostRecoveryOutcome::Reopened {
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
                        DeviceLostRecoveryOutcome::OutputDetached(pos) => {
                            resume_seek_secs = Some(pos);
                            continue 'session;
                        }
                        DeviceLostRecoveryOutcome::SeekRequested => {
                            resume_seek_secs = None;
                            continue 'session;
                        }
                        DeviceLostRecoveryOutcome::Paused(pos) => {
                            resume_seek_secs = Some(pos);
                            shared.wait_while_paused(generation);
                            continue 'session;
                        }
                        DeviceLostRecoveryOutcome::Ended => {
                            release_audio_output(output.take());
                            mark_track_ended(shared, generation, video_id);
                            if !wait_after_ended(shared, generation) {
                                break 'session;
                            }
                            continue 'session;
                        }
                        DeviceLostRecoveryOutcome::Cancelled => break 'session,
                    }
                }
                PushResult::Cancelled => break 'session,
            }
            out.finish();

            match wait_for_drain(shared, generation, &out, local_output_epoch, &mut last_ui_wake)? {
                DrainResult::Ended => {
                    release_audio_output(output.take());
                    mark_track_ended(shared, generation, video_id);
                    if !wait_after_ended(shared, generation) {
                        break 'session;
                    }
                    continue 'session;
                }
                DrainResult::SeekRequested => continue 'session,
                DrainResult::Paused => {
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
                    match recover_from_device_lost(
                        shared,
                        generation,
                        &mut decoder,
                        progressive_source.as_ref(),
                        video_id,
                        session.as_deref(),
                        &mut eq_processor,
                        &mut output,
                        (output_rate, output_channels),
                    )? {
                        DeviceLostRecoveryOutcome::Reopened {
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
                        DeviceLostRecoveryOutcome::OutputDetached(pos) => {
                            resume_seek_secs = Some(pos);
                            continue 'session;
                        }
                        DeviceLostRecoveryOutcome::SeekRequested => {
                            resume_seek_secs = None;
                            continue 'session;
                        }
                        DeviceLostRecoveryOutcome::Paused(pos) => {
                            resume_seek_secs = Some(pos);
                            shared.wait_while_paused(generation);
                            continue 'session;
                        }
                        DeviceLostRecoveryOutcome::Ended => {
                            release_audio_output(output.take());
                            mark_track_ended(shared, generation, video_id);
                            if !wait_after_ended(shared, generation) {
                                break 'session;
                            }
                            continue 'session;
                        }
                        DeviceLostRecoveryOutcome::Cancelled => break 'session,
                    }
                }
                DrainResult::Cancelled => break 'session,
            }
        };

        has_decoded_audio = true;

        if !shared.is_current(generation) {
            break 'session;
        }

        if shared.is_paused(generation) {
            if !park_while_paused(shared, generation, &mut output, &mut resume_seek_secs, true) {
                break 'session;
            }
            continue 'session;
        }

        if output.is_some() && shared.is_output_stale(generation, local_output_epoch) {
            if !handle_detached_output(shared, generation, &mut output, &mut resume_seek_secs) {
                break 'session;
            }
            continue 'session;
        }

        let needs_open = output.is_none()
            || output_rate != sample_rate
            || output_channels != channels;
        if needs_open {
            if let Some(old) = output.take() {
                let current_pos = {
                    let mut state = lock_unpoison(&shared.state);
                    if !shared.is_current(generation) {
                        drop(state);
                        release_audio_output(Some(old));
                        break 'session;
                    }
                    let pos = state.compute_position_secs();
                    state.base_secs = pos;
                    state.fallback_position_secs = pos;
                    state.heard_offset_frames = 0;
                    let _ = state.detach_output();
                    pos
                };
                initial_base_secs = current_pos;
                release_audio_output(Some(old));
            }

            match open_and_attach_output(
                shared,
                generation,
                sample_rate,
                channels,
                initial_base_secs,
            ) {
                Ok(OpenOutputResult::Opened(out, epoch)) => {
                    output = Some(out);
                    local_output_epoch = epoch;
                    output_rate = sample_rate;
                    output_channels = channels;
                    last_ui_wake = Instant::now();
                }
                Ok(OpenOutputResult::Paused) => {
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
                    match recover_from_device_lost(
                        shared,
                        generation,
                        &mut decoder,
                        progressive_source.as_ref(),
                        video_id,
                        session.as_deref(),
                        &mut eq_processor,
                        &mut output,
                        (sample_rate, channels),
                    )? {
                        DeviceLostRecoveryOutcome::Reopened {
                            output: reopened,
                            epoch,
                            base_secs,
                        } => {
                            output = Some(reopened);
                            local_output_epoch = epoch;
                            output_rate = sample_rate;
                            output_channels = channels;
                            initial_base_secs = base_secs;
                            last_ui_wake = Instant::now();
                            continue 'session;
                        }
                        DeviceLostRecoveryOutcome::OutputDetached(pos) => {
                            resume_seek_secs = Some(pos);
                            continue 'session;
                        }
                        DeviceLostRecoveryOutcome::SeekRequested => {
                            resume_seek_secs = None;
                            continue 'session;
                        }
                        DeviceLostRecoveryOutcome::Paused(pos) => {
                            resume_seek_secs = Some(pos);
                            shared.wait_while_paused(generation);
                            continue 'session;
                        }
                        DeviceLostRecoveryOutcome::Ended => {
                            release_audio_output(output.take());
                            mark_track_ended(shared, generation, video_id);
                            if !wait_after_ended(shared, generation) {
                                break 'session;
                            }
                            continue 'session;
                        }
                        DeviceLostRecoveryOutcome::Cancelled => break 'session,
                    }
                }
            }
        }

        let Some(ref out) = output else {
            break 'session;
        };

        let eq_channels = usize::from(channels.max(1));
        apply_handoff_fade_in(
            decoder.pcm_mut(),
            eq_channels,
            &mut handoff_fade_remaining,
            handoff_fade_total,
        );
        match eq_processor.as_mut() {
            Some(eq) => {
                eq.reconfigure(sample_rate as f32, eq_channels);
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
                    sample_rate as f32,
                    eq_channels,
                    &settings,
                ));
            }
        }
        if let Some(ref mut eq) = eq_processor {
            eq.process_interleaved(decoder.pcm_mut());
        }

        match push_pcm_with_backpressure(
            shared,
            generation,
            out,
            local_output_epoch,
            decoder.pcm(),
            sample_rate,
            channels,
            &mut last_ui_wake,
        )? {
            PushResult::Pushed => {}
            PushResult::SeekRequested => continue 'session,
            PushResult::Paused => {
                if !park_while_paused(shared, generation, &mut output, &mut resume_seek_secs, true)
                {
                    break 'session;
                }
                continue 'session;
            }
            PushResult::OutputDetached => {
                if !handle_detached_output(shared, generation, &mut output, &mut resume_seek_secs) {
                    break 'session;
                }
                continue 'session;
            }
            PushResult::DeviceLost => {
                match recover_from_device_lost(
                    shared,
                    generation,
                    &mut decoder,
                    progressive_source.as_ref(),
                    video_id,
                    session.as_deref(),
                    &mut eq_processor,
                    &mut output,
                    (sample_rate, channels),
                )? {
                    DeviceLostRecoveryOutcome::Reopened {
                        output: reopened,
                        epoch,
                        base_secs,
                    } => {
                        output = Some(reopened);
                        local_output_epoch = epoch;
                        output_rate = sample_rate;
                        output_channels = channels;
                        initial_base_secs = base_secs;
                        last_ui_wake = Instant::now();
                        continue 'session;
                    }
                    DeviceLostRecoveryOutcome::OutputDetached(pos) => {
                        resume_seek_secs = Some(pos);
                        continue 'session;
                    }
                    DeviceLostRecoveryOutcome::SeekRequested => {
                        resume_seek_secs = None;
                        continue 'session;
                    }
                    DeviceLostRecoveryOutcome::Paused(pos) => {
                        resume_seek_secs = Some(pos);
                        shared.wait_while_paused(generation);
                        continue 'session;
                    }
                    DeviceLostRecoveryOutcome::Ended => {
                        release_audio_output(output.take());
                        mark_track_ended(shared, generation, video_id);
                        if !wait_after_ended(shared, generation) {
                            break 'session;
                        }
                        continue 'session;
                    }
                    DeviceLostRecoveryOutcome::Cancelled => break 'session,
                }
            }
            PushResult::Cancelled => break 'session,
        }
    }

    finish_session_output(
        shared,
        generation,
        output,
        local_output_epoch,
        output_rate,
        output_channels,
    );
    Ok(())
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

fn seek_decoder_with_progressive_reopen(
    decoder: &mut AudioTrackDecoder,
    progressive_source: Option<&(Arc<StreamBuffer>, String)>,
    video_id: &str,
    target_secs: f64,
) -> Result<SeekOutcome, String> {
    let target = target_secs.max(0.0);
    let initial = decoder.seek(target);
    let Some((buffer, ext)) = progressive_source else {
        return initial;
    };
    if buffer.is_cancelled() {
        return initial;
    }

    let needs_reopen = match &initial {
        Ok(SeekOutcome::Seeked(actual)) => *actual > target + 0.25,
        Ok(SeekOutcome::EndOfStream) => true,
        Err(_) => true,
    };
    if !needs_reopen {
        return initial;
    }

    let reopened = if buffer.is_finished()
        && let Some(committed) = buffer.committed_path()
    {
        AudioTrackDecoder::open_file(&committed, Some(ext))
            .or_else(|_| AudioTrackDecoder::open_progressive(buffer, Some(ext), video_id))
    } else {
        AudioTrackDecoder::open_progressive(buffer, Some(ext), video_id)
    };

    let mut fresh_decoder = match reopened {
        Ok(dec) => dec,
        Err(_) => return initial,
    };

    let outcome = if target <= 0.001 {
        Ok(SeekOutcome::Seeked(0.0))
    } else {
        fresh_decoder.seek(target)
    };

    match outcome {
        Ok(SeekOutcome::Seeked(actual)) => {
            *decoder = fresh_decoder;
            Ok(SeekOutcome::Seeked(actual))
        }
        Ok(SeekOutcome::EndOfStream) => {
            *decoder = fresh_decoder;
            Ok(SeekOutcome::EndOfStream)
        }
        Err(err) => {
            if buffer.is_cancelled() {
                Err(err)
            } else {
                initial
            }
        }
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
    shared.flush_airplay_and_delay();

    if had_output && resume_seek_secs.is_none() {
        *resume_seek_secs = Some(resume_pos);
    }

    shared.wait_while_paused(generation);
    shared.is_current(generation)
}

enum DeviceLostRecoveryOutcome {
    Reopened {
        output: ActiveAudioOutput,
        epoch: u64,
        base_secs: f64,
    },
    OutputDetached(f64),
    SeekRequested,
    Paused(f64),
    Ended,
    Cancelled,
}

#[allow(clippy::too_many_arguments)]
fn recover_from_device_lost(
    shared: &EngineShared,
    generation: u64,
    decoder: &mut AudioTrackDecoder,
    progressive_source: Option<&(Arc<StreamBuffer>, String)>,
    video_id: &str,
    session: Option<&ProgressiveSession>,
    eq_processor: &mut Option<eq::EqProcessor>,
    output: &mut Option<ActiveAudioOutput>,
    format: (u32, u16),
) -> Result<DeviceLostRecoveryOutcome, String> {
    let (sample_rate, channels) = format;
    let (resume_secs, desired_playing, old_state_output, old_warm) = {
        let mut state = lock_unpoison(&shared.state);
        if !shared.is_current(generation) {
            drop(state);
            release_audio_output(output.take());
            return Ok(DeviceLostRecoveryOutcome::Cancelled);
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
    shared.flush_airplay_and_delay();

    if !shared.is_current(generation) || session.is_some_and(ProgressiveSession::is_cancelled) {
        return Ok(DeviceLostRecoveryOutcome::Cancelled);
    }

    if !desired_playing {
        shared.routing_arbiter.mark_needs_arbitration();
        return Ok(DeviceLostRecoveryOutcome::Paused(resume_secs));
    }

    if let Some(prev_device) = shared.check_speaker_fallback(DEVICE_LOST_FALLBACK_WINDOW) {
        shared.pause_for_route_change(&prev_device);
        return Ok(DeviceLostRecoveryOutcome::Paused(resume_secs));
    }

    for delay in DEVICE_LOST_RETRY_BACKOFFS {
        let deadline = Instant::now() + delay;
        loop {
            if !shared.is_current(generation)
                || session.is_some_and(ProgressiveSession::is_cancelled)
            {
                return Ok(DeviceLostRecoveryOutcome::Cancelled);
            }
            if shared.is_paused(generation) {
                return Ok(DeviceLostRecoveryOutcome::Paused(resume_secs));
            }
            if peek_pending_seek(shared).is_some() {
                return Ok(DeviceLostRecoveryOutcome::SeekRequested);
            }
            if let Some(prev_device) = shared.check_speaker_fallback(DEVICE_LOST_FALLBACK_WINDOW) {
                shared.pause_for_route_change(&prev_device);
                return Ok(DeviceLostRecoveryOutcome::Paused(resume_secs));
            }

            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let remaining = deadline.saturating_duration_since(now);
            shared.wait_control(remaining.min(CANCEL_SLEEP_SLICE));
        }

        if !shared.is_current(generation) || session.is_some_and(ProgressiveSession::is_cancelled) {
            return Ok(DeviceLostRecoveryOutcome::Cancelled);
        }
        if shared.is_paused(generation) {
            return Ok(DeviceLostRecoveryOutcome::Paused(resume_secs));
        }
        if peek_pending_seek(shared).is_some() {
            return Ok(DeviceLostRecoveryOutcome::SeekRequested);
        }
        if let Some(prev_device) = shared.check_speaker_fallback(DEVICE_LOST_FALLBACK_WINDOW) {
            shared.pause_for_route_change(&prev_device);
            return Ok(DeviceLostRecoveryOutcome::Paused(resume_secs));
        }

        match open_and_attach_output(shared, generation, sample_rate, channels, resume_secs) {
            Ok(OpenOutputResult::Opened(new_out, new_epoch)) => {
                match seek_decoder_with_progressive_reopen(
                    decoder,
                    progressive_source,
                    video_id,
                    resume_secs,
                ) {
                    Ok(SeekOutcome::Seeked(actual_secs)) => {
                        if let Some(eq) = eq_processor.as_mut() {
                            eq.reset_state();
                        }
                        let (is_cancelled, is_stale, is_paused_now, next_resume_secs) = {
                            let mut state = lock_unpoison(&shared.state);
                            if !shared.is_current(generation) {
                                (true, false, false, 0.0)
                            } else if state.output_epoch != new_epoch {
                                let is_paused_now = !state.desired_playing
                                    || state.status == PlaybackStatus::Paused;
                                (false, true, is_paused_now, state.compute_position_secs())
                            } else {
                                new_out.flush();
                                state.base_secs = actual_secs;
                                state.fallback_position_secs = actual_secs;
                                state.heard_offset_frames = new_out.heard_frames();
                                (false, false, false, actual_secs)
                            }
                        };
                        if is_cancelled {
                            release_audio_output(Some(new_out));
                            return Ok(DeviceLostRecoveryOutcome::Cancelled);
                        }
                        if is_stale {
                            release_audio_output(Some(new_out));
                            if is_paused_now {
                                return Ok(DeviceLostRecoveryOutcome::Paused(next_resume_secs));
                            }
                            return Ok(DeviceLostRecoveryOutcome::OutputDetached(next_resume_secs));
                        }
                        shared.flush_airplay_and_delay();
                        return Ok(DeviceLostRecoveryOutcome::Reopened {
                            output: new_out,
                            epoch: new_epoch,
                            base_secs: actual_secs,
                        });
                    }
                    Ok(SeekOutcome::EndOfStream) => {
                        if session.is_some_and(ProgressiveSession::has_handoff) {
                            let (is_cancelled, is_stale, is_paused_now, next_resume_secs) = {
                                let state = lock_unpoison(&shared.state);
                                if !shared.is_current(generation) {
                                    (true, false, false, 0.0)
                                } else if state.output_epoch != new_epoch {
                                    let is_paused_now = !state.desired_playing
                                        || state.status == PlaybackStatus::Paused;
                                    (false, true, is_paused_now, state.compute_position_secs())
                                } else {
                                    (false, false, false, resume_secs)
                                }
                            };
                            if is_cancelled {
                                release_audio_output(Some(new_out));
                                return Ok(DeviceLostRecoveryOutcome::Cancelled);
                            }
                            if is_stale {
                                release_audio_output(Some(new_out));
                                if is_paused_now {
                                    return Ok(DeviceLostRecoveryOutcome::Paused(next_resume_secs));
                                }
                                return Ok(DeviceLostRecoveryOutcome::OutputDetached(
                                    next_resume_secs,
                                ));
                            }
                            return Ok(DeviceLostRecoveryOutcome::Reopened {
                                output: new_out,
                                epoch: new_epoch,
                                base_secs: resume_secs,
                            });
                        }
                        let old_state = {
                            let mut state = lock_unpoison(&shared.state);
                            if shared.is_current(generation) && state.output_epoch == new_epoch {
                                state.detach_output()
                            } else {
                                None
                            }
                        };
                        release_audio_output(old_state);
                        release_audio_output(Some(new_out));
                        return Ok(DeviceLostRecoveryOutcome::Ended);
                    }
                    Err(_)
                        if !shared.is_current(generation)
                            || session.is_some_and(ProgressiveSession::is_cancelled) =>
                    {
                        let old_state = {
                            let mut state = lock_unpoison(&shared.state);
                            if shared.is_current(generation) && state.output_epoch == new_epoch {
                                state.detach_output()
                            } else {
                                None
                            }
                        };
                        release_audio_output(old_state);
                        release_audio_output(Some(new_out));
                        return Ok(DeviceLostRecoveryOutcome::Cancelled);
                    }
                    Err(_) if session.is_some_and(ProgressiveSession::has_handoff) => {
                        let (is_cancelled, is_stale, is_paused_now, next_resume_secs) = {
                            let state = lock_unpoison(&shared.state);
                            if !shared.is_current(generation) {
                                (true, false, false, 0.0)
                            } else if state.output_epoch != new_epoch {
                                let is_paused_now = !state.desired_playing
                                    || state.status == PlaybackStatus::Paused;
                                (false, true, is_paused_now, state.compute_position_secs())
                            } else {
                                (false, false, false, resume_secs)
                            }
                        };
                        if is_cancelled {
                            release_audio_output(Some(new_out));
                            return Ok(DeviceLostRecoveryOutcome::Cancelled);
                        }
                        if is_stale {
                            release_audio_output(Some(new_out));
                            if is_paused_now {
                                return Ok(DeviceLostRecoveryOutcome::Paused(next_resume_secs));
                            }
                            return Ok(DeviceLostRecoveryOutcome::OutputDetached(next_resume_secs));
                        }
                        return Ok(DeviceLostRecoveryOutcome::Reopened {
                            output: new_out,
                            epoch: new_epoch,
                            base_secs: resume_secs,
                        });
                    }
                    Err(err) => {
                        let old_state = {
                            let mut state = lock_unpoison(&shared.state);
                            if shared.is_current(generation) && state.output_epoch == new_epoch {
                                state.detach_output()
                            } else {
                                None
                            }
                        };
                        release_audio_output(old_state);
                        release_audio_output(Some(new_out));
                        return Err(err);
                    }
                }
            }
            Ok(OpenOutputResult::Paused) => {
                return Ok(DeviceLostRecoveryOutcome::Paused(resume_secs));
            }
            Ok(OpenOutputResult::Cancelled) => {
                return Ok(DeviceLostRecoveryOutcome::Cancelled);
            }
            Err(_) => continue,
        }
    }

    if !shared.is_current(generation) || session.is_some_and(ProgressiveSession::is_cancelled) {
        return Ok(DeviceLostRecoveryOutcome::Cancelled);
    }
    if shared.is_paused(generation) {
        return Ok(DeviceLostRecoveryOutcome::Paused(resume_secs));
    }
    if let Some(prev_device) = shared.check_speaker_fallback(DEVICE_LOST_FALLBACK_WINDOW) {
        shared.pause_for_route_change(&prev_device);
        return Ok(DeviceLostRecoveryOutcome::Paused(resume_secs));
    }

    shared.pause_with_notice(Some("Paused · Audio output unavailable".to_string()));
    Ok(DeviceLostRecoveryOutcome::Paused(resume_secs))
}

enum SeekApplyResult {
    Ready(f64),
    EndOfStream,
    HandoffNeeded,
    Cancelled,
}

fn peek_pending_seek(shared: &EngineShared) -> Option<(f64, u64)> {
    let state = lock_unpoison(&shared.state);
    state.pending_seek
}

fn take_pending_seek(shared: &EngineShared) -> Option<(f64, u64)> {
    let mut state = lock_unpoison(&shared.state);
    state.pending_seek.take()
}

#[allow(clippy::too_many_arguments)]
fn apply_seek(
    shared: &EngineShared,
    generation: u64,
    decoder: &mut AudioTrackDecoder,
    progressive_source: Option<&(Arc<StreamBuffer>, String)>,
    video_id: &str,
    output: Option<(&ActiveAudioOutput, u64)>,
    target_secs: f64,
    seek_seq: u64,
    session: Option<&ProgressiveSession>,
) -> Result<SeekApplyResult, String> {
    if !shared.is_current(generation) {
        return Ok(SeekApplyResult::Cancelled);
    }

    if let Some((out, _)) = output {
        out.flush();
    }
    shared.flush_airplay_and_delay();

    let actual_base_secs = match seek_decoder_with_progressive_reopen(
        decoder,
        progressive_source,
        video_id,
        target_secs,
    ) {
        Ok(SeekOutcome::Seeked(secs)) => secs,
        Ok(SeekOutcome::EndOfStream) => {
            if session.is_some_and(ProgressiveSession::has_handoff) {
                return Ok(SeekApplyResult::HandoffNeeded);
            }
            let mut state = lock_unpoison(&shared.state);
            if state.pending_seek.map(|(_, s)| s) == Some(seek_seq) {
                state.pending_seek = None;
            }
            return Ok(SeekApplyResult::EndOfStream);
        }
        Err(err) => {
            if session.is_some_and(ProgressiveSession::has_handoff) {
                return Ok(SeekApplyResult::HandoffNeeded);
            }
            return Err(err);
        }
    };

    let waker = {
        let mut state = lock_unpoison(&shared.state);
        if !shared.is_current(generation) {
            return Ok(SeekApplyResult::Cancelled);
        }
        state.base_secs = actual_base_secs;
        state.fallback_position_secs = actual_base_secs;
        if state.pending_seek.map(|(_, s)| s) == Some(seek_seq) {
            state.pending_seek = None;
        }
        if let Some((out, local_epoch)) = output
            && state.output_epoch == local_epoch
        {
            state.heard_offset_frames = out.heard_frames();
            if state.desired_playing {
                out.play();
                state.status = PlaybackStatus::Playing;
            } else {
                out.pause();
                state.status = PlaybackStatus::Paused;
            }
        } else {
            state.heard_offset_frames = 0;
        }
        state.waker.clone()
    };

    if let Some(w) = waker {
        w();
    }
    Ok(SeekApplyResult::Ready(actual_base_secs))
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

        let mut plan = shared.current_routing_plan();
        let mut default_is_airplay = route_monitor::is_default_output_airplay();
        if matches!(plan.local_mode, LocalOutputMode::FollowSystemDefault { .. })
            && !default_is_airplay
        {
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
                plan = shared.current_routing_plan();
                default_is_airplay = route_monitor::is_default_output_airplay();
                if !matches!(plan.local_mode, LocalOutputMode::FollowSystemDefault { .. })
                    || default_is_airplay
                {
                    shared.routing_arbiter.leave_now();
                }
            }
        } else {
            shared.routing_arbiter.leave_now();
        }

        let use_spatial_mac_for_default = plan.uses_spatial_mac() && !default_is_airplay;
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
            let can_use_warm =
                matches!(plan.local_mode, LocalOutputMode::FollowSystemDefault { .. })
                    && !use_spatial_mac_for_default;
            if let Some(warm) = state.warm_output.take() {
                if can_use_warm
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

        if !plan.airplay_targets.is_empty() {
            shared
                .airplay_worker
                .set_master_volume_and_mute(volume, is_muted);
            shared
                .airplay_worker
                .set_targets(plan.airplay_targets.clone());
        }
        lock_unpoison(&shared.sync_delay).clear();
        lock_unpoison(&shared.sync_delay).set_delay_ms(plan.local_sync_delay_ms);

        #[cfg(target_os = "macos")]
        let use_spatial_mac = plan.uses_spatial_mac();

        let output = match plan.local_mode {
            LocalOutputMode::FollowSystemDefault {
                default_volume,
                default_uid,
            } => {
                #[cfg(target_os = "macos")]
                let spatial_output = if use_spatial_mac_for_default {
                    SpatialMacAudioOutput::open(
                        sample_rate,
                        channels,
                        None,
                        (volume * default_volume).clamp(0.0, 1.0),
                        is_muted,
                    )
                    .ok()
                    .map(|spatial| {
                        ActiveAudioOutput::from_spatial_mac(
                            spatial,
                            volume,
                            default_volume,
                            default_uid.clone(),
                        )
                    })
                } else {
                    None
                };
                #[cfg(not(target_os = "macos"))]
                let spatial_output: Option<ActiveAudioOutput> = None;

                if let Some(out) = spatial_output {
                    out
                } else {
                    let rune_out = if let Some(warm_out) = reusable {
                        warm_out.flush();
                        let _ = warm_out.take_events();
                        warm_out
                    } else {
                        let mut spec =
                            AudioOutputSpec::new(SampleFormat::F32, sample_rate, channels)
                                .buffer_duration(AUDIO_BUFFER_DURATION)
                                .volume((volume * default_volume).clamp(0.0, 1.0))
                                .muted(is_muted)
                                .app_name(crate::app_env::window_title())
                                .stream_name("Audio Playback");
                        if let Some(w) = waker.clone() {
                            spec = spec.waker(w);
                        }
                        AudioOutput::open(spec)
                            .map_err(|e| format!("failed to open audio output: {e}"))?
                    };
                    ActiveAudioOutput::from_rune(
                        rune_out,
                        false,
                        default_is_airplay,
                        volume,
                        default_volume,
                        default_uid,
                    )
                }
            }
            LocalOutputMode::SpecificOrAggregate(targets) => {
                #[cfg(target_os = "macos")]
                let spatial_output = if use_spatial_mac && targets.len() == 1 {
                    SpatialMacAudioOutput::open(
                        sample_rate,
                        channels,
                        Some(&targets[0].device_uid),
                        (volume * targets[0].volume).clamp(0.0, 1.0),
                        is_muted,
                    )
                    .ok()
                    .map(|spatial| {
                        ActiveAudioOutput::from_spatial_mac(
                            spatial,
                            volume,
                            targets[0].volume,
                            Some(targets[0].device_uid.clone()),
                        )
                    })
                } else {
                    None
                };
                #[cfg(not(target_os = "macos"))]
                let spatial_output: Option<ActiveAudioOutput> = None;

                if let Some(out) = spatial_output {
                    out
                } else {
                    match MultiCoreAudioOutput::open(
                        &targets,
                        sample_rate,
                        channels,
                        volume,
                        is_muted,
                    ) {
                        Ok(multi) => ActiveAudioOutput::from_multi_local(multi),
                        Err(err) => {
                            lock_unpoison(&shared.output_router).set_last_error(Some(format!(
                                "Multi-output CoreAudio fallback: {err}"
                            )));
                            let mut spec =
                                AudioOutputSpec::new(SampleFormat::F32, sample_rate, channels)
                                    .buffer_duration(AUDIO_BUFFER_DURATION)
                                    .volume(volume)
                                    .muted(is_muted)
                                    .app_name(crate::app_env::window_title())
                                    .stream_name("Audio Playback");
                            if let Some(w) = waker.clone() {
                                spec = spec.waker(w);
                            }
                            let fallback = AudioOutput::open(spec)
                                .map_err(|e| format!("failed to open audio output: {e}"))?;
                            ActiveAudioOutput::from_rune(
                                fallback,
                                false,
                                default_is_airplay,
                                volume,
                                1.0,
                                None,
                            )
                        }
                    }
                }
            }
            LocalOutputMode::SilentAirPlayOnly => {
                let mut spec = AudioOutputSpec::new(SampleFormat::F32, sample_rate, channels)
                    .buffer_duration(AUDIO_BUFFER_DURATION)
                    .volume(0.0)
                    .muted(true)
                    .app_name(crate::app_env::window_title())
                    .stream_name("AirPlay Pacer");
                if let Some(w) = waker.clone() {
                    spec = spec.waker(w);
                }
                let silent = AudioOutput::open_silent(spec)
                    .map_err(|e| format!("failed to open silent AirPlay pacer: {e}"))?;
                ActiveAudioOutput::from_rune(silent, true, false, volume, 0.0, None)
            }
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
    sample_rate: u32,
    channels: u16,
    last_ui_wake: &mut Instant,
) -> Result<PushResult, String> {
    let ch = usize::from(channels.max(1));
    let has_airplay = shared.airplay_worker.has_active_targets();
    let delayed_buf: Option<Vec<f32>> = if has_airplay && !output.is_silent_pacer() {
        let delay_ms = shared.current_routing_plan().local_sync_delay_ms;
        if delay_ms > 0 {
            Some(lock_unpoison(&shared.sync_delay).process(sample_rate, channels, delay_ms, pcm))
        } else {
            None
        }
    } else {
        None
    };
    let local_pcm = delayed_buf.as_deref().unwrap_or(pcm);
    let mut offset = 0usize;

    while offset < local_pcm.len() {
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

        match output.push_f32(&local_pcm[offset..]) {
            Ok(frames) if frames > 0 => {
                let slice_end = (offset + frames * ch).min(pcm.len());
                if has_airplay && slice_end > offset {
                    shared
                        .airplay_worker
                        .push_pcm_f32(&pcm[offset..slice_end], sample_rate, channels);
                }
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

const SYNC_DELAY_TAIL_CHUNK_FRAMES: usize = 2048;

fn drain_sync_delay_tail(
    shared: &EngineShared,
    generation: u64,
    output: &ActiveAudioOutput,
    local_output_epoch: u64,
    sample_rate: u32,
    channels: u16,
    last_ui_wake: &mut Instant,
) -> Result<PushResult, String> {
    if output.is_silent_pacer() || sample_rate == 0 || channels == 0 {
        return Ok(PushResult::Pushed);
    }

    let (mut remaining_frames, delay_ms) = {
        let delay = lock_unpoison(&shared.sync_delay);
        let buffered = delay.buffered_frames();
        if buffered == 0 {
            return Ok(PushResult::Pushed);
        }
        (buffered.max(delay.target_delay_frames()), delay.delay_ms())
    };
    if delay_ms == 0 {
        return Ok(PushResult::Pushed);
    }

    let ch = usize::from(channels);
    let silence_chunk = vec![0.0f32; SYNC_DELAY_TAIL_CHUNK_FRAMES * ch];

    while remaining_frames > 0 {
        let chunk_frames = remaining_frames.min(SYNC_DELAY_TAIL_CHUNK_FRAMES);
        let chunk_samples = chunk_frames * ch;
        let delayed_pcm = lock_unpoison(&shared.sync_delay).process(
            sample_rate,
            channels,
            delay_ms,
            &silence_chunk[..chunk_samples],
        );

        let mut offset = 0usize;
        while offset < delayed_pcm.len() {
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

            match output.push_f32(&delayed_pcm[offset..]) {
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

        remaining_frames -= chunk_frames;
    }

    lock_unpoison(&shared.sync_delay).clear();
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

fn http_client() -> Result<&'static Client, String> {
    static CLIENT: OnceLock<Result<Client, String>> = OnceLock::new();
    CLIENT
        .get_or_init(|| {
            Client::builder()
                .local_address(IpAddr::V4(Ipv4Addr::UNSPECIFIED))
                .connect_timeout(Duration::from_secs(15))
                .timeout(Duration::from_secs(300))
                .build()
                .map_err(|e| format!("failed to initialize HTTP client: {e}"))
        })
        .as_ref()
        .map_err(Clone::clone)
}

fn resolved_metadata_cache() -> &'static Mutex<HashMap<(String, AudioQuality), ResolvedStream>> {
    static CACHE: OnceLock<Mutex<HashMap<(String, AudioQuality), ResolvedStream>>> =
        OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn stream_cache_dir() -> PathBuf {
    if let Some(home) = std::env::var_os("HOME") {
        PathBuf::from(home)
            .join(".cache")
            .join("youtube-rune")
            .join("streams")
    } else {
        std::env::temp_dir().join("youtube-rune").join("streams")
    }
}

fn sanitize_path_component(input: &str) -> String {
    input
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

pub(crate) fn sanitize_ext(ext: &str) -> String {
    let cleaned: String = ext
        .trim()
        .trim_start_matches('.')
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_lowercase())
        .collect();
    if cleaned.is_empty() {
        "m4a".to_string()
    } else {
        cleaned
    }
}

fn infer_acodec_from_ext(ext: &str) -> &'static str {
    match ext {
        "m4a" | "mp4" | "aac" => "aac",
        "webm" | "opus" => "opus",
        "mp3" => "mp3",
        "flac" => "flac",
        "ogg" | "oga" => "vorbis",
        "wav" => "pcm",
        _ => "unknown",
    }
}

fn find_cached_stream(video_id: &str, quality: AudioQuality) -> Option<(PathBuf, String)> {
    let cache_dir = stream_cache_dir();
    let safe_id = sanitize_path_component(video_id.trim());
    if safe_id.is_empty() {
        return None;
    }

    let tier = quality.cache_tier();
    let prefix = format!("{safe_id}.{tier}.");
    let entries = fs::read_dir(&cache_dir).ok()?;
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(file_name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !file_name.starts_with(&prefix) || file_name.ends_with(".part") {
            continue;
        }
        let ext = file_name[prefix.len()..].to_string();
        if ext.is_empty() || ext.contains('.') {
            continue;
        }
        if fs::metadata(&path).is_ok_and(|m| m.len() > 0) {
            return Some((path, ext));
        }
    }
    None
}

fn touch_file_mtime(path: &Path) {
    if let Ok(file) = OpenOptions::new().write(true).open(path) {
        let _ = file.set_modified(SystemTime::now());
    }
}

fn download_to_cache_with_resolver(
    video_id: &str,
    quality: AudioQuality,
    worker: Option<(&Arc<YtdlpWorker>, ResolvePriority)>,
    cancel: Option<&dyn Fn() -> bool>,
) -> Result<(PathBuf, ResolvedStream), String> {
    let trimmed = video_id.trim();
    if trimmed.is_empty() {
        return Err("video_id cannot be empty".to_string());
    }

    let cache_key = (trimmed.to_string(), quality);
    if let Some((cached_path, ext)) = find_cached_stream(trimmed, quality) {
        touch_file_mtime(&cached_path);
        let stream = {
            let cache = lock_unpoison(resolved_metadata_cache());
            cache.get(&cache_key).cloned()
        }
        .unwrap_or_else(|| ResolvedStream {
            video_id: trimmed.to_string(),
            url: String::new(),
            acodec: infer_acodec_from_ext(&ext).to_string(),
            format_id: None,
            bitrate_kbps: None,
            ext,
            duration_secs: None,
            user_agent: None,
            http_headers: Vec::new(),
            filesize: None,
            available_at: None,
        });
        return Ok((cached_path, stream));
    }

    let stream = match worker {
        Some((w, priority)) => w.resolve(trimmed, quality, priority, cancel)?,
        None => resolve_stream_via_cli(trimmed, quality, None, cancel)?,
    };
    if cancel.is_some_and(|c| c()) {
        return Err("cancelled".to_string());
    }

    let never_cancel = || false;
    let cancel_fn: &dyn Fn() -> bool = cancel.unwrap_or(&never_cancel);
    wait_for_available_at(stream.available_at, cancel_fn)?;

    let cache_dir = stream_cache_dir();
    fs::create_dir_all(&cache_dir)
        .map_err(|e| format!("failed to create cache dir {}: {e}", cache_dir.display()))?;

    let safe_id = sanitize_path_component(trimmed);
    let safe_ext = sanitize_ext(&stream.ext);
    let final_path = cached_stream_path(&cache_dir, &safe_id, quality, &safe_ext);

    if fs::metadata(&final_path).is_ok_and(|m| m.len() > 0) {
        touch_file_mtime(&final_path);
        lock_unpoison(resolved_metadata_cache()).insert(cache_key, stream.clone());
        return Ok((final_path, stream));
    }

    let part_path = unique_part_path(&cache_dir, trimmed, quality, &safe_ext);
    let mut part_guard = PartFileGuard::new(part_path.clone());
    let mut file = File::create(&part_path)
        .map_err(|e| format!("failed to create part file {}: {e}", part_path.display()))?;
    let buffer = StreamBuffer::new(part_path, stream.filesize);

    stream_range_into_buffer(
        &stream,
        &mut file,
        0,
        stream.filesize,
        &buffer,
        cancel_fn,
        |_, _| {},
    )?;

    file.flush()
        .map_err(|e| format!("error flushing cache file: {e}"))?;
    drop(file);

    commit_part_to_final(part_guard.path(), &final_path)?;
    part_guard.disarm();

    lock_unpoison(resolved_metadata_cache()).insert(cache_key, stream.clone());
    prune_cache_dir(&cache_dir, MAX_CACHED_STREAM_FILES, &final_path);
    Ok((final_path, stream))
}

fn prune_cache_dir(cache_dir: &Path, max_files: usize, keep_path: &Path) {
    let Ok(entries) = fs::read_dir(cache_dir) else {
        return;
    };

    let now = SystemTime::now();
    let mut completed: Vec<(SystemTime, PathBuf)> = Vec::new();
    let mut has_kept = false;

    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let mtime = entry
            .metadata()
            .ok()
            .and_then(|m| m.modified().ok())
            .unwrap_or(UNIX_EPOCH);

        let is_part = path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.ends_with(".part"));
        if is_part {
            if now.duration_since(mtime).is_ok_and(|age| age > STALE_PART_AGE) {
                let _ = fs::remove_file(&path);
            }
            continue;
        }

        if path == keep_path {
            has_kept = true;
            continue;
        }

        completed.push((mtime, path));
    }

    let allowed_others = if has_kept {
        max_files.saturating_sub(1)
    } else {
        max_files
    };
    if completed.len() <= allowed_others {
        return;
    }

    completed.sort_by_key(|(mtime, _)| *mtime);
    let to_remove = completed.len() - allowed_others;
    for (_, path) in completed.into_iter().take(to_remove) {
        let _ = fs::remove_file(path);
    }
}

enum SeekOutcome {
    Seeked(f64),
    EndOfStream,
}

enum PacketCodec {
    Symphonia {
        decoder: Box<dyn SymphoniaDecoder>,
        sample_buf: Option<SampleBuffer<f32>>,
    },
    Opus(Box<OpusStreamDecoder>),
}

struct AudioTrackDecoder {
    format: Box<dyn FormatReader>,
    track_id: u32,
    codec_params: CodecParameters,
    codec: PacketCodec,
    sample_rate: u32,
    channels: u16,
    is_ogg: bool,
    opus_from_start: bool,
    emitted_opus_frames: u64,
    trim_until_ts: Option<u64>,
    pcm_scratch: Vec<f32>,
}

impl AudioTrackDecoder {
    fn open_file(path: &Path, ext_hint: Option<&str>) -> Result<Self, String> {
        let file = File::open(path)
            .map_err(|e| format!("failed to open audio file {}: {e}", path.display()))?;
        let ext = ext_hint
            .filter(|e| !e.trim().is_empty())
            .or_else(|| path.extension().and_then(|e| e.to_str()));
        let label = path.display().to_string();
        Self::open_source(Box::new(file), ext, &label)
    }

    // Probing with is_seekable=false stops Symphonia's ISO-MP4 and MKV demuxers at the first
    // media atom instead of scanning to EOF; flipping seekable=true afterward enables full seeks.
    fn open_progressive(
        buffer: &Arc<StreamBuffer>,
        ext_hint: Option<&str>,
        label: &str,
    ) -> Result<Self, String> {
        let reader = buffer.open_reader()?;
        let seekable = reader.seekable_handle();
        match Self::open_source(Box::new(reader), ext_hint, label) {
            Ok(decoder) => {
                seekable.store(true, Ordering::Release);
                Ok(decoder)
            }
            Err(first_err)
                if !buffer.is_cancelled() && first_err.contains("missing moov") =>
            {
                let fallback_reader = buffer.open_reader()?;
                fallback_reader
                    .seekable_handle()
                    .store(true, Ordering::Release);
                Self::open_source(Box::new(fallback_reader), ext_hint, label)
            }
            Err(err) => Err(err),
        }
    }

    fn open_source(
        mut source: Box<dyn MediaSource>,
        ext_hint: Option<&str>,
        label: &str,
    ) -> Result<Self, String> {
        let mut magic = [0u8; 4];
        let is_ogg = source.read_exact(&mut magic).is_ok() && &magic == b"OggS";
        source
            .seek(SeekFrom::Start(0))
            .map_err(|e| format!("failed to rewind audio source {label}: {e}"))?;

        let mut hint = Hint::new();
        if let Some(ext) = ext_hint {
            let cleaned = ext.trim().trim_start_matches('.');
            if !cleaned.is_empty() {
                hint.with_extension(cleaned);
            }
        }

        let mss = MediaSourceStream::new(source, Default::default());
        let format_opts = FormatOptions {
            enable_gapless: true,
            ..Default::default()
        };
        let probed = symphonia::default::get_probe()
            .format(&hint, mss, &format_opts, &MetadataOptions::default())
            .map_err(|e| format!("failed to probe audio container {label}: {e}"))?;

        let format = probed.format;
        let track = format
            .tracks()
            .iter()
            .find(|t| {
                t.codec_params.codec != CODEC_TYPE_NULL
                    && (t.codec_params.codec == CODEC_TYPE_OPUS
                        || t.codec_params.sample_rate.is_some()
                        || t.codec_params.channels.is_some())
            })
            .or_else(|| {
                format
                    .default_track()
                    .filter(|t| t.codec_params.codec != CODEC_TYPE_NULL)
            })
            .or_else(|| {
                format
                    .tracks()
                    .iter()
                    .find(|t| t.codec_params.codec != CODEC_TYPE_NULL)
            })
            .ok_or_else(|| "no supported audio track found".to_string())?;

        let track_id = track.id;
        let codec_params = track.codec_params.clone();

        let (codec, sample_rate, channels) = if codec_params.codec == CODEC_TYPE_OPUS {
            let opus = OpusStreamDecoder::new(&codec_params, true)?;
            let ch = opus.channels as u16;
            (PacketCodec::Opus(Box::new(opus)), 48_000, ch)
        } else {
            let decoder = symphonia::default::get_codecs()
                .make(&codec_params, &DecoderOptions::default())
                .map_err(|e| format!("failed to initialize audio decoder: {e}"))?;
            let sr = codec_params.sample_rate.unwrap_or(0);
            let ch = codec_params.channels.map_or(0u16, |c| c.count() as u16);
            (
                PacketCodec::Symphonia {
                    decoder,
                    sample_buf: None,
                },
                sr,
                ch,
            )
        };

        Ok(Self {
            format,
            track_id,
            codec_params,
            codec,
            sample_rate,
            channels,
            is_ogg,
            opus_from_start: true,
            emitted_opus_frames: 0,
            trim_until_ts: None,
            pcm_scratch: Vec::new(),
        })
    }

    fn pcm(&self) -> &[f32] {
        &self.pcm_scratch
    }

    fn pcm_mut(&mut self) -> &mut [f32] {
        &mut self.pcm_scratch
    }

    fn duration_secs(&self) -> Option<f64> {
        probe_duration_secs(&self.codec_params)
    }

    fn codec_label(&self) -> &'static str {
        codec_type_label(self.codec_params.codec)
    }

    fn reset_codec(&mut self, apply_opus_pre_skip: bool) {
        match &mut self.codec {
            PacketCodec::Symphonia { decoder, .. } => decoder.reset(),
            PacketCodec::Opus(opus) => opus.reset(apply_opus_pre_skip),
        }
    }

    fn seek(&mut self, target_secs: f64) -> Result<SeekOutcome, String> {
        let clamped = target_secs.max(0.0);
        let whole_secs = clamped.trunc() as u64;
        let frac = (clamped - (whole_secs as f64)).clamp(0.0, 0.999_999_999);
        let make_seek = || SeekTo::Time {
            time: Time::new(whole_secs, frac),
            track_id: Some(self.track_id),
        };

        let seeked = match self.format.seek(SeekMode::Accurate, make_seek()) {
            Ok(s) => s,
            Err(SymphoniaError::Unsupported(_)) => match self.format.seek(SeekMode::Coarse, make_seek())
            {
                Ok(s) => s,
                Err(SymphoniaError::SeekError(SeekErrorKind::OutOfRange)) => {
                    return Ok(SeekOutcome::EndOfStream);
                }
                Err(SymphoniaError::IoError(e)) if e.kind() == io::ErrorKind::UnexpectedEof => {
                    return Ok(SeekOutcome::EndOfStream);
                }
                Err(e) => return Err(format!("audio seek failed: {e}")),
            },
            Err(SymphoniaError::SeekError(SeekErrorKind::OutOfRange)) => {
                return Ok(SeekOutcome::EndOfStream);
            }
            Err(SymphoniaError::IoError(e)) if e.kind() == io::ErrorKind::UnexpectedEof => {
                return Ok(SeekOutcome::EndOfStream);
            }
            Err(e) => return Err(format!("audio seek failed: {e}")),
        };

        let apply_pre_skip = clamped <= 0.001;
        self.reset_codec(apply_pre_skip);
        self.opus_from_start = apply_pre_skip;
        self.emitted_opus_frames = 0;

        if let Some(tb) = self.codec_params.time_base {
            if seeked.required_ts > seeked.actual_ts {
                self.trim_until_ts = Some(seeked.required_ts);
                let secs = time_to_secs(tb.calc_time(seeked.required_ts));
                Ok(SeekOutcome::Seeked(secs))
            } else {
                self.trim_until_ts = None;
                let secs = time_to_secs(tb.calc_time(seeked.actual_ts));
                Ok(SeekOutcome::Seeked(secs))
            }
        } else {
            self.trim_until_ts = None;
            Ok(SeekOutcome::Seeked(clamped))
        }
    }

    fn next_pcm(&mut self) -> Result<Option<(u32, u16)>, String> {
        loop {
            let packet = match self.format.next_packet() {
                Ok(pkt) => pkt,
                Err(SymphoniaError::IoError(e)) if e.kind() == io::ErrorKind::UnexpectedEof => {
                    return Ok(None);
                }
                Err(SymphoniaError::ResetRequired) => {
                    self.reset_codec(false);
                    continue;
                }
                Err(e) => return Err(format!("audio demux error: {e}")),
            };

            if packet.track_id() != self.track_id {
                continue;
            }

            let packet_ts = packet.ts();
            self.pcm_scratch.clear();

            match &mut self.codec {
                PacketCodec::Opus(opus) => {
                    let ch = opus.channels;
                    let decoded = opus.decode(&packet.data)?;
                    if decoded.is_empty() {
                        continue;
                    }
                    self.sample_rate = 48_000;
                    self.channels = ch as u16;
                    self.pcm_scratch.extend_from_slice(decoded);

                    if self.is_ogg
                        && self.opus_from_start
                        && let Some(end_granule) = self.codec_params.n_frames
                    {
                        let keep_total = end_granule.saturating_sub(opus.pre_skip as u64);
                        if keep_total > 0 {
                            let ch = opus.channels;
                            let frames = (self.pcm_scratch.len() / ch) as u64;
                            let next_total = self.emitted_opus_frames.saturating_add(frames);
                            if self.emitted_opus_frames >= keep_total {
                                self.pcm_scratch.clear();
                                return Ok(None);
                            }
                            if next_total > keep_total {
                                let allowed = (keep_total - self.emitted_opus_frames) as usize;
                                self.pcm_scratch.truncate(allowed * ch);
                            }
                            self.emitted_opus_frames =
                                self.emitted_opus_frames.saturating_add(frames);
                        }
                    }
                }
                PacketCodec::Symphonia {
                    decoder,
                    sample_buf,
                } => match decoder.decode(&packet) {
                    Ok(audio) => {
                        if audio.frames() == 0 {
                            continue;
                        }
                        let spec = *audio.spec();
                        self.sample_rate = spec.rate;
                        self.channels = spec.channels.count() as u16;
                        let needed_samples = audio.capacity() * spec.channels.count();
                        let buf = sample_buf.get_or_insert_with(|| {
                            SampleBuffer::new(audio.capacity() as u64, spec)
                        });
                        if buf.capacity() < needed_samples {
                            *buf = SampleBuffer::new(audio.capacity() as u64, spec);
                        }
                        buf.copy_interleaved_ref(audio);
                        self.pcm_scratch.extend(
                            buf.samples()
                                .iter()
                                .map(|&s| if s.is_finite() { s } else { 0.0 }),
                        );
                    }
                    Err(SymphoniaError::DecodeError(_)) => continue,
                    Err(SymphoniaError::ResetRequired) => {
                        decoder.reset();
                        continue;
                    }
                    Err(SymphoniaError::IoError(e))
                        if e.kind() == io::ErrorKind::UnexpectedEof =>
                    {
                        return Ok(None);
                    }
                    Err(e) => return Err(format!("audio decode error: {e}")),
                },
            }

            if self.pcm_scratch.is_empty() || self.sample_rate == 0 || self.channels == 0 {
                continue;
            }

            if let Some(target_ts) = self.trim_until_ts {
                if let Some(tb) = self.codec_params.time_base {
                    if packet_ts >= target_ts {
                        self.trim_until_ts = None;
                    } else {
                        let pkt_secs = time_to_secs(tb.calc_time(packet_ts));
                        let target_secs = time_to_secs(tb.calc_time(target_ts));
                        let ch = usize::from(self.channels);
                        let decoded_frames = self.pcm_scratch.len() / ch;
                        let skip_frames = ((target_secs - pkt_secs).max(0.0)
                            * f64::from(self.sample_rate))
                        .round() as usize;
                        if skip_frames >= decoded_frames {
                            self.pcm_scratch.clear();
                            continue;
                        }
                        if skip_frames > 0 {
                            self.pcm_scratch.drain(..skip_frames * ch);
                        }
                        self.trim_until_ts = None;
                    }
                } else {
                    self.trim_until_ts = None;
                }
            }

            if self.pcm_scratch.is_empty() {
                continue;
            }

            let out_channels = if self.channels > 8 {
                downmix_to_stereo(&mut self.pcm_scratch, usize::from(self.channels));
                2
            } else {
                self.channels
            };

            return Ok(Some((self.sample_rate, out_channels)));
        }
    }
}

struct OpusStreamDecoder {
    decoder: opuscule::Decoder,
    layout: opuscule::Channels,
    channels: usize,
    pre_skip: usize,
    skip_remaining: usize,
    gain: f32,
    buffer: Vec<f32>,
    out: Vec<f32>,
}

impl OpusStreamDecoder {
    fn new(params: &CodecParameters, apply_pre_skip: bool) -> Result<Self, String> {
        let head = params.extra_data.as_deref().unwrap_or_default();
        let (channels, pre_skip, gain_db) = if head.len() >= 19 && &head[..8] == b"OpusHead" {
            let channels = usize::from(head[9]);
            if head[18] != 0 || !(1..=2).contains(&channels) {
                return Err(format!(
                    "Opus channel count {channels} (mapping family {}) is not supported",
                    head[18]
                ));
            }
            let pre_skip = usize::from(u16::from_le_bytes([head[10], head[11]]));
            let gain_db = f32::from(i16::from_le_bytes([head[16], head[17]])) / 256.0;
            (channels, pre_skip, gain_db)
        } else {
            let channels = params
                .channels
                .map(|c| c.count())
                .unwrap_or(2)
                .clamp(1, 2);
            (channels, 0, 0.0)
        };

        let layout = if channels == 1 {
            opuscule::Channels::Mono
        } else {
            opuscule::Channels::Stereo
        };
        let decoder = opuscule::Decoder::new(opuscule::SampleRate::Hz48000, layout);
        // 120 ms at 48 kHz is the maximum RFC 6716 Opus packet duration.
        let buffer = vec![0.0f32; 5_760 * channels];

        Ok(Self {
            decoder,
            layout,
            channels,
            pre_skip,
            skip_remaining: if apply_pre_skip { pre_skip } else { 0 },
            gain: 10.0f32.powf(gain_db / 20.0),
            buffer,
            out: Vec::new(),
        })
    }

    fn reset(&mut self, apply_pre_skip: bool) {
        self.decoder = opuscule::Decoder::new(opuscule::SampleRate::Hz48000, self.layout);
        self.skip_remaining = if apply_pre_skip { self.pre_skip } else { 0 };
        self.out.clear();
    }

    fn decode(&mut self, packet: &[u8]) -> Result<&[f32], String> {
        self.out.clear();
        let frames = match self.decoder.decode(Some(packet), &mut self.buffer, false) {
            Ok(frames) => frames,
            Err(opuscule::Error::InvalidPacket) => return Ok(&self.out),
            Err(e) => return Err(format!("Opus decode error: {e}")),
        };
        let dropped = self.skip_remaining.min(frames);
        self.skip_remaining -= dropped;
        let gain = self.gain;
        let active = &self.buffer[dropped * self.channels..frames * self.channels];
        self.out.extend(active.iter().map(|&s| {
            let scaled = s * gain;
            if scaled.is_finite() {
                scaled.clamp(-1.0, 1.0)
            } else {
                0.0
            }
        }));
        Ok(&self.out)
    }
}

fn downmix_to_stereo(samples: &mut Vec<f32>, channels: usize) {
    let frames = samples.len() / channels;
    let mut stereo = Vec::with_capacity(frames * 2);
    for frame in samples.chunks_exact(channels).take(frames) {
        stereo.push(frame[0]);
        stereo.push(frame[1]);
    }
    *samples = stereo;
}

fn time_to_secs(time: Time) -> f64 {
    time.seconds as f64 + time.frac
}

fn probe_duration_secs(params: &CodecParameters) -> Option<f64> {
    let n_frames = params.n_frames?;
    if n_frames == 0 {
        return None;
    }
    if let Some(tb) = params.time_base {
        let secs = time_to_secs(tb.calc_time(n_frames));
        if secs.is_finite() && secs > 0.0 {
            return Some(secs);
        }
    }
    if let Some(sr) = params.sample_rate
        && sr > 0
    {
        let secs = n_frames as f64 / f64::from(sr);
        if secs.is_finite() && secs > 0.0 {
            return Some(secs);
        }
    }
    None
}

fn codec_type_label(codec: CodecType) -> &'static str {
    match codec {
        CODEC_TYPE_AAC => "aac",
        CODEC_TYPE_OPUS => "opus",
        CODEC_TYPE_MP3 => "mp3",
        CODEC_TYPE_FLAC => "flac",
        CODEC_TYPE_VORBIS => "vorbis",
        CODEC_TYPE_ALAC => "alac",
        _ => "pcm",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn webkit_backend_preference_respects_setting_and_platform() {
        let engine = AudioEngine::new();

        engine.set_youtube_backend(YouTubePlaybackBackend::Direct);
        assert!(!engine.shared.is_webkit_preferred());
        assert!(!engine.shared.should_use_webkit_for_youtube());

        engine.set_youtube_backend(YouTubePlaybackBackend::WebKit);
        assert_eq!(engine.shared.is_webkit_preferred(), cfg!(target_os = "macos"));
        assert!(!engine.shared.should_use_webkit_for_youtube());

        engine.set_allow_webkit(true);
        assert_eq!(
            engine.shared.should_use_webkit_for_youtube(),
            cfg!(target_os = "macos")
        );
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
    fn webkit_prewarm_head_and_prefetch_avoid_ytdlp_and_respect_priority() {
        let engine = AudioEngine::new();
        engine.set_youtube_backend(YouTubePlaybackBackend::WebKit);
        assert!(engine.is_webkit_preferred());
        assert!(!engine.shared.should_use_webkit_for_youtube());

        // Low-priority prewarm (e.g. visible tracks on page load) must not thrash
        // the single WebKit standby deck or enqueue into the Direct head prewarmer.
        engine.prewarm_head("dQw4w9WgXcQ".to_string(), false);
        assert!(engine.take_webkit_prebuffer_requests().is_empty());
        assert_eq!(engine.direct_head_prewarm_count(), 0);

        // High-priority prewarm (debounced hover) triggers WebKit standby prebuffer
        // without touching the Direct head prewarmer.
        engine.prewarm_head("  hoverVid01A  ".to_string(), true);
        assert_eq!(
            engine.take_webkit_prebuffer_requests(),
            vec!["hoverVid01A".to_string()]
        );
        assert_eq!(engine.direct_head_prewarm_count(), 0);

        // Empty/whitespace IDs are ignored.
        engine.prewarm_head("   ".to_string(), true);
        assert!(engine.take_webkit_prebuffer_requests().is_empty());

        // Prefetch (next-in-queue) routes directly to WebKit standby prebuffer
        // and never inserts into Direct prefetch_in_flight / yt-dlp.
        engine.prefetch("  nextVid0002 ".to_string());
        assert_eq!(
            engine.take_webkit_prebuffer_requests(),
            vec!["nextVid0002".to_string()]
        );
        assert!(lock_unpoison(&engine.shared.prefetch_in_flight).is_empty());
        assert_eq!(engine.direct_head_prewarm_count(), 0);

        // Provider-dispatched prefetch for YouTubeMusic also routes to WebKit.
        engine.prefetch_for_provider("nextVid0003".to_string(), MusicProvider::YouTubeMusic);
        assert_eq!(
            engine.take_webkit_prebuffer_requests(),
            vec!["nextVid0003".to_string()]
        );
        assert!(lock_unpoison(&engine.shared.prefetch_in_flight).is_empty());

        // Shutdown suppresses subsequent prebuffer requests.
        engine.shutdown();
        engine.prewarm_head("afterShut01".to_string(), true);
        engine.prefetch("afterShut02".to_string());
        assert!(engine.take_webkit_prebuffer_requests().is_empty());
    }
}
