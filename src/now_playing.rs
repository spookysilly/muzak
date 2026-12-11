use std::path::PathBuf;
#[cfg(any(target_os = "macos", test))]
use std::path::Path;
#[cfg(any(target_os = "macos", test))]
use std::time::{Duration, Instant};

#[cfg(target_os = "macos")]
use souvlaki::{
    MediaControlEvent, MediaControls, MediaMetadata, MediaPlayback, MediaPosition, PlatformConfig,
    SeekDirection,
};

#[cfg(any(target_os = "macos", test))]
const PLAYING_POSITION_DRIFT_SECS: f64 = 1.5;
#[cfg(any(target_os = "macos", test))]
const PAUSED_POSITION_DRIFT_SECS: f64 = 0.75;

#[derive(Clone, Debug, PartialEq)]
pub struct NowPlayingMetadata {
    pub track_id: String,
    pub title: String,
    pub artist: String,
    pub album: Option<String>,
    pub duration_secs: Option<f64>,
    pub cover_file_path: Option<PathBuf>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NowPlayingPlayback {
    Stopped,
    Paused,
    Playing,
}

#[derive(Clone, Debug, PartialEq)]
pub struct NowPlayingSnapshot {
    pub metadata: Option<NowPlayingMetadata>,
    pub playback: NowPlayingPlayback,
    pub position_secs: f64,
}

#[cfg(target_os = "macos")]
pub struct NowPlayingController {
    controls: MediaControls,
    diff: NowPlayingDiffState,
    is_cleared: bool,
}

#[cfg(target_os = "macos")]
impl NowPlayingController {
    pub fn start(handle: rune::AppHandle<crate::state::AppState>) -> Option<Self> {
        let config = PlatformConfig {
            dbus_name: "youtube_rune",
            display_name: crate::app_env::window_title(),
            hwnd: None,
        };
        let mut controls = match MediaControls::new(config) {
            Ok(controls) => controls,
            Err(err) => {
                eprintln!("NowPlaying: failed to initialize MediaControls: {err}");
                return None;
            }
        };

        if let Err(err) = controls.attach(move |event| match event {
            MediaControlEvent::Play => {
                handle.update(|s, tx| {
                    tx.instant();
                    s.play();
                });
            }
            MediaControlEvent::Pause => {
                handle.update(|s, tx| {
                    tx.instant();
                    s.pause();
                });
            }
            MediaControlEvent::Toggle => {
                handle.update(|s, tx| {
                    tx.instant();
                    s.toggle_play_pause();
                });
            }
            MediaControlEvent::Next => {
                handle.update(|s, tx| {
                    tx.instant();
                    s.next_track();
                });
            }
            MediaControlEvent::Previous => {
                handle.update(|s, tx| {
                    tx.instant();
                    s.prev_track();
                });
            }
            MediaControlEvent::Stop => {
                handle.update(|s, tx| {
                    tx.instant();
                    s.stop();
                });
            }
            MediaControlEvent::SetPosition(MediaPosition(dur)) => {
                let secs = dur.as_secs_f64();
                handle.update(move |s, tx| {
                    tx.instant();
                    s.seek_to(secs);
                });
            }
            MediaControlEvent::SeekBy(dir, dur) => {
                let secs = dur.as_secs_f64();
                let delta = match dir {
                    SeekDirection::Forward => secs,
                    SeekDirection::Backward => -secs,
                };
                handle.update(move |s, tx| {
                    tx.instant();
                    s.seek_relative(delta);
                });
            }
            MediaControlEvent::Seek(dir) => {
                let delta = match dir {
                    SeekDirection::Forward => 10.0,
                    SeekDirection::Backward => -10.0,
                };
                handle.update(move |s, tx| {
                    tx.instant();
                    s.seek_relative(delta);
                });
            }
            MediaControlEvent::OpenUri(uri) => {
                handle.update(move |s, tx| {
                    tx.instant();
                    s.open_media_uri(&uri, tx);
                });
            }
            _ => {}
        }) {
            eprintln!("NowPlaying: failed to attach media command handlers: {err}");
            return None;
        }

        Some(Self {
            controls,
            diff: NowPlayingDiffState::default(),
            is_cleared: false,
        })
    }

    pub fn update(&mut self, snapshot: &NowPlayingSnapshot) {
        self.update_inner(snapshot, false);
    }

    pub fn update_forced(&mut self, snapshot: &NowPlayingSnapshot) {
        self.update_inner(snapshot, true);
    }

    fn update_inner(&mut self, snapshot: &NowPlayingSnapshot, force_playback: bool) {
        if self.is_cleared {
            return;
        }

        let plan = self
            .diff
            .plan_update(snapshot, Instant::now(), force_playback);

        // souvlaki's macOS set_metadata replaces nowPlayingInfo and clears elapsed time,
        // so set_metadata must always run before set_playback.
        if let Some(meta) = plan.set_metadata {
            let metadata = MediaMetadata {
                title: meta.title.as_deref(),
                album: meta.album.as_deref(),
                artist: meta.artist.as_deref(),
                cover_url: meta.cover_url.as_deref(),
                duration: meta.duration,
            };
            if let Err(err) = self.controls.set_metadata(metadata) {
                eprintln!("NowPlaying: failed to set metadata: {err}");
            }
        }

        if let Some(playback) = plan.set_playback {
            let status = match playback {
                PlannedPlayback::Stopped => MediaPlayback::Stopped,
                PlannedPlayback::Paused { position } => MediaPlayback::Paused {
                    progress: Some(MediaPosition(position)),
                },
                PlannedPlayback::Playing { position } => MediaPlayback::Playing {
                    progress: Some(MediaPosition(position)),
                },
            };
            if let Err(err) = self.controls.set_playback(status) {
                eprintln!("NowPlaying: failed to set playback state: {err}");
            }
        }
    }

    pub fn clear(&mut self) {
        if self.is_cleared {
            return;
        }
        let _ = self.controls.set_metadata(MediaMetadata::default());
        let _ = self.controls.set_playback(MediaPlayback::Stopped);
        let _ = self.controls.detach();
        self.diff = NowPlayingDiffState::default();
        self.is_cleared = true;
    }
}

#[cfg(target_os = "macos")]
impl Drop for NowPlayingController {
    fn drop(&mut self) {
        self.clear();
    }
}

#[cfg(not(target_os = "macos"))]
pub struct NowPlayingController;

#[cfg(not(target_os = "macos"))]
impl NowPlayingController {
    pub fn start(_handle: rune::AppHandle<crate::state::AppState>) -> Option<Self> {
        None
    }

    pub fn update(&mut self, _snapshot: &NowPlayingSnapshot) {}

    pub fn update_forced(&mut self, _snapshot: &NowPlayingSnapshot) {}

    pub fn clear(&mut self) {}
}

#[cfg(not(target_os = "macos"))]
impl Drop for NowPlayingController {
    fn drop(&mut self) {
        self.clear();
    }
}

#[cfg(any(target_os = "macos", test))]
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct PlannedMetadata {
    title: Option<String>,
    artist: Option<String>,
    album: Option<String>,
    cover_url: Option<String>,
    duration: Option<Duration>,
}

#[cfg(any(target_os = "macos", test))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PlannedPlayback {
    Stopped,
    Paused { position: Duration },
    Playing { position: Duration },
}

#[cfg(any(target_os = "macos", test))]
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct NowPlayingUpdatePlan {
    set_metadata: Option<PlannedMetadata>,
    set_playback: Option<PlannedPlayback>,
}

#[cfg(any(target_os = "macos", test))]
#[derive(Clone, Debug)]
struct MetadataKey {
    track_id: String,
    meta: PlannedMetadata,
    duration_tenths: Option<u64>,
}

/// Compares the quantized duration rather than `meta.duration`, so sub-tenth
/// duration jitter does not resend metadata.
#[cfg(any(target_os = "macos", test))]
impl PartialEq for MetadataKey {
    fn eq(&self, other: &Self) -> bool {
        self.track_id == other.track_id
            && self.duration_tenths == other.duration_tenths
            && self.meta.title == other.meta.title
            && self.meta.artist == other.meta.artist
            && self.meta.album == other.meta.album
            && self.meta.cover_url == other.meta.cover_url
    }
}

#[cfg(any(target_os = "macos", test))]
#[derive(Clone, Copy, Debug)]
struct PlaybackAnchor {
    playback: NowPlayingPlayback,
    position_secs: f64,
    at: Instant,
}

#[cfg(any(target_os = "macos", test))]
#[derive(Debug, Default)]
struct NowPlayingDiffState {
    last_metadata: Option<MetadataKey>,
    anchor: Option<PlaybackAnchor>,
}

#[cfg(any(target_os = "macos", test))]
impl NowPlayingDiffState {
    fn plan_update(
        &mut self,
        snapshot: &NowPlayingSnapshot,
        now: Instant,
        force_playback: bool,
    ) -> NowPlayingUpdatePlan {
        let Some(meta) = snapshot.metadata.as_ref() else {
            return self.plan_clear();
        };
        if snapshot.playback == NowPlayingPlayback::Stopped {
            return self.plan_clear();
        }

        let duration = normalize_duration(meta.duration_secs);
        let position_secs = normalize_position_secs(snapshot.position_secs, duration);
        let position = position_to_duration(position_secs);
        let key = MetadataKey {
            track_id: meta.track_id.clone(),
            meta: PlannedMetadata {
                title: (!meta.title.is_empty()).then(|| meta.title.clone()),
                artist: (!meta.artist.is_empty()).then(|| meta.artist.clone()),
                album: meta
                    .album
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned),
                cover_url: meta.cover_file_path.as_deref().and_then(path_to_file_url),
                duration,
            },
            duration_tenths: quantized_duration_tenths(duration),
        };

        let metadata_changed = self.last_metadata.as_ref() != Some(&key);
        let playback_changed = self
            .anchor
            .is_none_or(|anchor| anchor.playback != snapshot.playback);

        let position_jumped = match self.anchor {
            Some(anchor) if anchor.playback == snapshot.playback => match snapshot.playback {
                NowPlayingPlayback::Playing => {
                    let expected =
                        anchor.position_secs + now.saturating_duration_since(anchor.at).as_secs_f64();
                    (position_secs - expected).abs() >= PLAYING_POSITION_DRIFT_SECS
                }
                NowPlayingPlayback::Paused => {
                    (position_secs - anchor.position_secs).abs() >= PAUSED_POSITION_DRIFT_SECS
                }
                NowPlayingPlayback::Stopped => false,
            },
            _ => false,
        };

        let planned_playback = match snapshot.playback {
            NowPlayingPlayback::Playing => PlannedPlayback::Playing { position },
            NowPlayingPlayback::Paused => PlannedPlayback::Paused { position },
            NowPlayingPlayback::Stopped => PlannedPlayback::Stopped,
        };

        let anchor = PlaybackAnchor {
            playback: snapshot.playback,
            position_secs,
            at: now,
        };

        if metadata_changed {
            let set_metadata = Some(key.meta.clone());
            self.last_metadata = Some(key);
            self.anchor = Some(anchor);
            NowPlayingUpdatePlan {
                set_metadata,
                set_playback: Some(planned_playback),
            }
        } else if force_playback || playback_changed || position_jumped {
            self.anchor = Some(anchor);
            NowPlayingUpdatePlan {
                set_metadata: None,
                set_playback: Some(planned_playback),
            }
        } else {
            NowPlayingUpdatePlan::default()
        }
    }

    fn plan_clear(&mut self) -> NowPlayingUpdatePlan {
        if self.last_metadata.is_none() && self.anchor.is_none() {
            return NowPlayingUpdatePlan::default();
        }
        self.last_metadata = None;
        self.anchor = None;
        NowPlayingUpdatePlan {
            set_metadata: Some(PlannedMetadata::default()),
            set_playback: Some(PlannedPlayback::Stopped),
        }
    }
}

#[cfg(any(target_os = "macos", test))]
fn path_to_file_url(path: &Path) -> Option<String> {
    if !path.is_absolute() {
        return None;
    }

    #[cfg(unix)]
    let bytes = {
        use std::os::unix::ffi::OsStrExt;
        path.as_os_str().as_bytes()
    };
    #[cfg(not(unix))]
    let bytes = path.to_str()?.as_bytes();

    if bytes.is_empty() {
        return None;
    }

    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut url = String::with_capacity("file://".len() + bytes.len());
    url.push_str("file://");
    for &b in bytes {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~' | b'/') {
            url.push(char::from(b));
        } else {
            url.push('%');
            url.push(char::from(HEX[(b >> 4) as usize]));
            url.push(char::from(HEX[(b & 0x0F) as usize]));
        }
    }
    Some(url)
}

#[cfg(any(target_os = "macos", test))]
fn normalize_duration(duration_secs: Option<f64>) -> Option<Duration> {
    let secs = duration_secs?;
    if !secs.is_finite() || secs <= 0.0 {
        return None;
    }
    Duration::try_from_secs_f64(secs).ok()
}

#[cfg(any(target_os = "macos", test))]
fn quantized_duration_tenths(duration: Option<Duration>) -> Option<u64> {
    duration.map(|d| (d.as_millis().saturating_add(50) / 100) as u64)
}

#[cfg(any(target_os = "macos", test))]
fn normalize_position_secs(position_secs: f64, duration: Option<Duration>) -> f64 {
    if !position_secs.is_finite() || position_secs <= 0.0 {
        return 0.0;
    }
    match duration {
        Some(dur) => position_secs.min(dur.as_secs_f64()),
        None => position_secs,
    }
}

#[cfg(any(target_os = "macos", test))]
fn position_to_duration(secs: f64) -> Duration {
    Duration::try_from_secs_f64(secs.max(0.0)).unwrap_or(Duration::ZERO)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_metadata(track_id: &str) -> NowPlayingMetadata {
        NowPlayingMetadata {
            track_id: track_id.to_string(),
            title: "Veridis Quo".to_string(),
            artist: "Daft Punk".to_string(),
            album: Some("Discovery".to_string()),
            duration_secs: Some(345.0),
            cover_file_path: None,
        }
    }

    fn playing_snapshot(meta: NowPlayingMetadata, position_secs: f64) -> NowPlayingSnapshot {
        NowPlayingSnapshot {
            metadata: Some(meta),
            playback: NowPlayingPlayback::Playing,
            position_secs,
        }
    }

    #[test]
    fn path_to_file_url_encodes_normal_special_and_utf8_paths() {
        assert_eq!(
            path_to_file_url(Path::new("/Users/alex/.cache/youtube-rune/art/0123abcd.bin"))
                .as_deref(),
            Some("file:///Users/alex/.cache/youtube-rune/art/0123abcd.bin")
        );
        assert_eq!(
            path_to_file_url(Path::new("/Users/alex/My Music/cover #1?v=2%20.png")).as_deref(),
            Some("file:///Users/alex/My%20Music/cover%20%231%3Fv%3D2%2520.png")
        );
        assert_eq!(
            path_to_file_url(Path::new("/Users/alex/café/日本語.bin")).as_deref(),
            Some("file:///Users/alex/caf%C3%A9/%E6%97%A5%E6%9C%AC%E8%AA%9E.bin")
        );
        assert_eq!(path_to_file_url(Path::new("")), None);
        assert_eq!(path_to_file_url(Path::new("relative/cover.bin")), None);
    }

    #[test]
    fn first_update_emits_metadata_and_playback() {
        let mut diff = NowPlayingDiffState::default();
        let t0 = Instant::now();
        let snap = playing_snapshot(sample_metadata("vid1"), 12.5);

        let plan = diff.plan_update(&snap, t0, false);
        assert_eq!(
            plan.set_metadata,
            Some(PlannedMetadata {
                title: Some("Veridis Quo".to_string()),
                artist: Some("Daft Punk".to_string()),
                album: Some("Discovery".to_string()),
                cover_url: None,
                duration: Some(Duration::from_secs(345)),
            })
        );
        assert_eq!(
            plan.set_playback,
            Some(PlannedPlayback::Playing {
                position: Duration::from_secs_f64(12.5),
            })
        );
    }

    #[test]
    fn periodic_ticks_while_playing_emit_no_updates() {
        let mut diff = NowPlayingDiffState::default();
        let t0 = Instant::now();
        let meta = sample_metadata("vid1");

        let first = diff.plan_update(&playing_snapshot(meta.clone(), 0.0), t0, false);
        assert!(first.set_metadata.is_some());
        assert!(first.set_playback.is_some());

        for step in 1..=80 {
            let elapsed = Duration::from_millis(step * 125);
            let snap = playing_snapshot(meta.clone(), elapsed.as_secs_f64());
            let plan = diff.plan_update(&snap, t0 + elapsed, false);
            assert_eq!(
                plan,
                NowPlayingUpdatePlan::default(),
                "expected no update at tick {step}"
            );
        }
    }

    #[test]
    fn seek_jump_while_playing_emits_playback_only() {
        let mut diff = NowPlayingDiffState::default();
        let t0 = Instant::now();
        let meta = sample_metadata("vid1");

        diff.plan_update(&playing_snapshot(meta.clone(), 10.0), t0, false);

        // Natural advance by 1s: no update.
        let t1 = t0 + Duration::from_secs(1);
        assert_eq!(
            diff.plan_update(&playing_snapshot(meta.clone(), 11.0), t1, false),
            NowPlayingUpdatePlan::default()
        );

        // Seek forward to 60s (>= 1.5s drift): playback-only update.
        let t2 = t1 + Duration::from_millis(125);
        let plan = diff.plan_update(&playing_snapshot(meta.clone(), 60.0), t2, false);
        assert_eq!(plan.set_metadata, None);
        assert_eq!(
            plan.set_playback,
            Some(PlannedPlayback::Playing {
                position: Duration::from_secs(60),
            })
        );

        // Following tick along the new timeline: no update.
        let t3 = t2 + Duration::from_millis(125);
        assert_eq!(
            diff.plan_update(&playing_snapshot(meta, 60.125), t3, false),
            NowPlayingUpdatePlan::default()
        );
    }

    #[test]
    fn play_pause_play_transitions_and_paused_scrub_emit_playback_only() {
        let mut diff = NowPlayingDiffState::default();
        let t0 = Instant::now();
        let meta = sample_metadata("vid1");

        diff.plan_update(&playing_snapshot(meta.clone(), 20.0), t0, false);

        let t1 = t0 + Duration::from_secs(5);
        let pause_plan = diff.plan_update(
            &NowPlayingSnapshot {
                metadata: Some(meta.clone()),
                playback: NowPlayingPlayback::Paused,
                position_secs: 25.0,
            },
            t1,
            false,
        );
        assert_eq!(pause_plan.set_metadata, None);
        assert_eq!(
            pause_plan.set_playback,
            Some(PlannedPlayback::Paused {
                position: Duration::from_secs(25),
            })
        );

        // Staying paused with tiny jitter (< 0.75s): no update.
        let t2 = t1 + Duration::from_secs(3);
        assert_eq!(
            diff.plan_update(
                &NowPlayingSnapshot {
                    metadata: Some(meta.clone()),
                    playback: NowPlayingPlayback::Paused,
                    position_secs: 25.2,
                },
                t2,
                false,
            ),
            NowPlayingUpdatePlan::default()
        );

        // Scrubbing while paused (>= 0.75s): playback-only update.
        let t3 = t2 + Duration::from_millis(125);
        let scrub_plan = diff.plan_update(
            &NowPlayingSnapshot {
                metadata: Some(meta.clone()),
                playback: NowPlayingPlayback::Paused,
                position_secs: 42.0,
            },
            t3,
            false,
        );
        assert_eq!(scrub_plan.set_metadata, None);
        assert_eq!(
            scrub_plan.set_playback,
            Some(PlannedPlayback::Paused {
                position: Duration::from_secs(42),
            })
        );

        // Resume playing: playback-only update.
        let t4 = t3 + Duration::from_secs(1);
        let resume_plan = diff.plan_update(&playing_snapshot(meta, 42.0), t4, false);
        assert_eq!(resume_plan.set_metadata, None);
        assert_eq!(
            resume_plan.set_playback,
            Some(PlannedPlayback::Playing {
                position: Duration::from_secs(42),
            })
        );
    }

    #[test]
    fn cover_artwork_arriving_emits_metadata_and_playback() {
        let mut diff = NowPlayingDiffState::default();
        let t0 = Instant::now();
        let mut meta = sample_metadata("vid1");

        diff.plan_update(&playing_snapshot(meta.clone(), 5.0), t0, false);

        meta.cover_file_path = Some(PathBuf::from("/Users/alex/.cache/youtube-rune/art/abcd.bin"));
        let t1 = t0 + Duration::from_millis(500);
        let plan = diff.plan_update(&playing_snapshot(meta, 5.5), t1, false);

        assert_eq!(
            plan.set_metadata.as_ref().and_then(|m| m.cover_url.as_deref()),
            Some("file:///Users/alex/.cache/youtube-rune/art/abcd.bin")
        );
        assert_eq!(
            plan.set_playback,
            Some(PlannedPlayback::Playing {
                position: Duration::from_secs_f64(5.5),
            })
        );
    }

    #[test]
    fn duration_resolving_emits_metadata_and_playback_while_tiny_jitter_is_ignored() {
        let mut diff = NowPlayingDiffState::default();
        let t0 = Instant::now();
        let mut meta = sample_metadata("vid1");
        meta.duration_secs = None;

        diff.plan_update(&playing_snapshot(meta.clone(), 1.0), t0, false);

        meta.duration_secs = Some(215.0);
        let t1 = t0 + Duration::from_millis(250);
        let plan = diff.plan_update(&playing_snapshot(meta.clone(), 1.25), t1, false);
        assert_eq!(
            plan.set_metadata.as_ref().and_then(|m| m.duration),
            Some(Duration::from_secs(215))
        );
        assert_eq!(
            plan.set_playback,
            Some(PlannedPlayback::Playing {
                position: Duration::from_secs_f64(1.25),
            })
        );

        // Tiny sub-50ms float jitter in duration does not re-publish metadata.
        meta.duration_secs = Some(215.02);
        let t2 = t1 + Duration::from_millis(125);
        assert_eq!(
            diff.plan_update(&playing_snapshot(meta, 1.375), t2, false),
            NowPlayingUpdatePlan::default()
        );
    }

    #[test]
    fn track_change_emits_metadata_and_playback() {
        let mut diff = NowPlayingDiffState::default();
        let t0 = Instant::now();

        diff.plan_update(&playing_snapshot(sample_metadata("vid1"), 30.0), t0, false);

        let mut next = sample_metadata("vid2");
        next.title = "Voyager".to_string();
        next.duration_secs = Some(227.0);
        let t1 = t0 + Duration::from_millis(125);
        let plan = diff.plan_update(&playing_snapshot(next, 0.0), t1, false);

        assert_eq!(
            plan.set_metadata.as_ref().and_then(|m| m.title.as_deref()),
            Some("Voyager")
        );
        assert_eq!(
            plan.set_playback,
            Some(PlannedPlayback::Playing {
                position: Duration::ZERO,
            })
        );
    }

    #[test]
    fn stopped_emits_clear_once_and_subsequent_stopped_calls_are_noops() {
        let mut diff = NowPlayingDiffState::default();
        let t0 = Instant::now();

        let stopped = NowPlayingSnapshot {
            metadata: None,
            playback: NowPlayingPlayback::Stopped,
            position_secs: 0.0,
        };

        // Already stopped/idle before anything plays: no-op.
        assert_eq!(
            diff.plan_update(&stopped, t0, false),
            NowPlayingUpdatePlan::default()
        );

        // Start playing, then stop.
        let t1 = t0 + Duration::from_secs(1);
        diff.plan_update(&playing_snapshot(sample_metadata("vid1"), 15.0), t1, false);

        let t2 = t1 + Duration::from_secs(2);
        let clear_plan = diff.plan_update(
            &NowPlayingSnapshot {
                metadata: Some(sample_metadata("vid1")),
                playback: NowPlayingPlayback::Stopped,
                position_secs: 17.0,
            },
            t2,
            false,
        );
        assert_eq!(clear_plan.set_metadata, Some(PlannedMetadata::default()));
        assert_eq!(clear_plan.set_playback, Some(PlannedPlayback::Stopped));

        // Subsequent stopped updates are no-ops.
        let t3 = t2 + Duration::from_millis(125);
        assert_eq!(
            diff.plan_update(&stopped, t3, false),
            NowPlayingUpdatePlan::default()
        );
        assert_eq!(
            diff.plan_update(
                &NowPlayingSnapshot {
                    metadata: Some(sample_metadata("vid1")),
                    playback: NowPlayingPlayback::Stopped,
                    position_secs: 0.0,
                },
                t3 + Duration::from_millis(125),
                false,
            ),
            NowPlayingUpdatePlan::default()
        );
    }

    #[test]
    fn forced_update_emits_playback_on_small_seeks() {
        let mut diff = NowPlayingDiffState::default();
        let t0 = Instant::now();
        let meta = sample_metadata("vid1");

        diff.plan_update(&playing_snapshot(meta.clone(), 20.0), t0, false);

        // Small seek (+0.4s < 1.5s playing drift threshold) with force_playback = true emits playback.
        let t1 = t0 + Duration::from_millis(100);
        let playing_seek = diff.plan_update(&playing_snapshot(meta.clone(), 20.5), t1, true);
        assert_eq!(playing_seek.set_metadata, None);
        assert_eq!(
            playing_seek.set_playback,
            Some(PlannedPlayback::Playing {
                position: Duration::from_secs_f64(20.5),
            })
        );

        // Anchor was reset to 20.5 at t1, so advancing naturally by 0.25s emits no update.
        let t2 = t1 + Duration::from_millis(250);
        assert_eq!(
            diff.plan_update(&playing_snapshot(meta.clone(), 20.75), t2, false),
            NowPlayingUpdatePlan::default()
        );

        // Pause at 20.75s.
        let t3 = t2 + Duration::from_millis(100);
        diff.plan_update(
            &NowPlayingSnapshot {
                metadata: Some(meta.clone()),
                playback: NowPlayingPlayback::Paused,
                position_secs: 20.75,
            },
            t3,
            false,
        );

        // Small paused seek (+0.2s < 0.75s paused drift threshold) with force_playback = true emits playback.
        let t4 = t3 + Duration::from_millis(100);
        let paused_seek = diff.plan_update(
            &NowPlayingSnapshot {
                metadata: Some(meta.clone()),
                playback: NowPlayingPlayback::Paused,
                position_secs: 20.95,
            },
            t4,
            true,
        );
        assert_eq!(paused_seek.set_metadata, None);
        assert_eq!(
            paused_seek.set_playback,
            Some(PlannedPlayback::Paused {
                position: Duration::from_secs_f64(20.95),
            })
        );

        // Anchor was reset to 20.95 while paused, so staying at 20.95 emits no update.
        let t5 = t4 + Duration::from_millis(250);
        assert_eq!(
            diff.plan_update(
                &NowPlayingSnapshot {
                    metadata: Some(meta),
                    playback: NowPlayingPlayback::Paused,
                    position_secs: 20.95,
                },
                t5,
                false,
            ),
            NowPlayingUpdatePlan::default()
        );
    }
}
