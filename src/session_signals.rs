use std::collections::VecDeque;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::models::Track;

pub const MAX_SESSION_SIGNALS: usize = 200;
pub const DEFAULT_SESSION_SIGNALS_LIMIT: usize = 50;
pub const REPLAY_SEEK_BACK_THRESHOLD_SECS: f64 = 15.0;
pub const REPLAY_RESTART_THRESHOLD_SECS: f64 = 15.0;
pub const REPLAY_COOLDOWN: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SessionSignalKind {
    Liked,
    Unliked,
    Completed,
    SkippedEarly,
    SkippedMid,
    Replayed,
    QueueRemoved,
}

impl SessionSignalKind {
    pub const ALL: &[Self] = &[
        Self::Liked,
        Self::Unliked,
        Self::Completed,
        Self::SkippedEarly,
        Self::SkippedMid,
        Self::Replayed,
        Self::QueueRemoved,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Liked => "liked",
            Self::Unliked => "unliked",
            Self::Completed => "completed",
            Self::SkippedEarly => "skipped_early",
            Self::SkippedMid => "skipped_mid",
            Self::Replayed => "replayed",
            Self::QueueRemoved => "queue_removed",
        }
    }

    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "liked" => Ok(Self::Liked),
            "unliked" => Ok(Self::Unliked),
            "completed" => Ok(Self::Completed),
            "skipped_early" => Ok(Self::SkippedEarly),
            "skipped_mid" => Ok(Self::SkippedMid),
            "replayed" => Ok(Self::Replayed),
            "queue_removed" => Ok(Self::QueueRemoved),
            _ => {
                let valid = Self::ALL
                    .iter()
                    .map(|kind| kind.as_str())
                    .collect::<Vec<_>>()
                    .join(", ");
                Err(format!(
                    "Unknown session signal kind '{raw}'. Expected one of: {valid}."
                ))
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct SessionSignal {
    pub id: u64,
    pub timestamp_ms: u64,
    pub kind: SessionSignalKind,
    pub track: Track,
    pub played_secs: Option<f64>,
    pub duration_secs: Option<f64>,
    pub completion_ratio: Option<f64>,
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SessionSignalsSummary {
    pub liked_count: u64,
    pub unliked_count: u64,
    pub completed_count: u64,
    pub skipped_early_count: u64,
    pub skipped_mid_count: u64,
    pub replayed_count: u64,
    pub queue_removed_count: u64,
}

impl SessionSignalsSummary {
    fn increment(&mut self, kind: SessionSignalKind) {
        let counter = match kind {
            SessionSignalKind::Liked => &mut self.liked_count,
            SessionSignalKind::Unliked => &mut self.unliked_count,
            SessionSignalKind::Completed => &mut self.completed_count,
            SessionSignalKind::SkippedEarly => &mut self.skipped_early_count,
            SessionSignalKind::SkippedMid => &mut self.skipped_mid_count,
            SessionSignalKind::Replayed => &mut self.replayed_count,
            SessionSignalKind::QueueRemoved => &mut self.queue_removed_count,
        };
        *counter = counter.saturating_add(1);
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct SessionSignalsSnapshot {
    pub cursor: u64,
    pub session_started_at_ms: u64,
    pub returned_count: usize,
    pub truncated: bool,
    pub summary: SessionSignalsSummary,
    pub signals: Vec<SessionSignal>,
}

#[derive(Debug, Clone)]
pub struct SessionSignalsLog {
    session_started_at_ms: u64,
    next_id: u64,
    entries: VecDeque<SessionSignal>,
    summary: SessionSignalsSummary,
}

impl Default for SessionSignalsLog {
    fn default() -> Self {
        Self::new()
    }
}

impl SessionSignalsLog {
    pub fn new() -> Self {
        Self::with_started_at(now_epoch_ms())
    }

    pub fn with_started_at(session_started_at_ms: u64) -> Self {
        Self {
            session_started_at_ms,
            next_id: 1,
            entries: VecDeque::new(),
            summary: SessionSignalsSummary::default(),
        }
    }

    pub fn last_id(&self) -> u64 {
        self.next_id.saturating_sub(1)
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.summary = SessionSignalsSummary::default();
        self.next_id = 1;
        self.session_started_at_ms = now_epoch_ms();
    }

    pub fn record(
        &mut self,
        kind: SessionSignalKind,
        track: Track,
        played_secs: Option<f64>,
        duration_secs: Option<f64>,
        reason: Option<impl Into<String>>,
    ) -> u64 {
        self.record_at(
            now_epoch_ms(),
            kind,
            track,
            played_secs,
            duration_secs,
            reason,
        )
    }

    pub fn record_at(
        &mut self,
        timestamp_ms: u64,
        kind: SessionSignalKind,
        track: Track,
        played_secs: Option<f64>,
        duration_secs: Option<f64>,
        reason: Option<impl Into<String>>,
    ) -> u64 {
        let id = self.next_id;
        self.next_id = self.next_id.saturating_add(1);

        let played_secs = played_secs.filter(|v| v.is_finite() && *v >= 0.0);
        let duration_secs = duration_secs.filter(|v| v.is_finite() && *v > 0.0);
        let completion_ratio = match (played_secs, duration_secs) {
            (Some(played), Some(dur)) if dur > 0.0 => Some((played / dur).clamp(0.0, 1.0)),
            _ => None,
        };

        self.summary.increment(kind);

        self.entries.push_back(SessionSignal {
            id,
            timestamp_ms,
            kind,
            track,
            played_secs,
            duration_secs,
            completion_ratio,
            reason: reason.map(Into::into),
        });

        while self.entries.len() > MAX_SESSION_SIGNALS {
            self.entries.pop_front();
        }

        id
    }

    pub fn query(
        &self,
        since_id: Option<u64>,
        limit: Option<usize>,
        kinds: Option<&[SessionSignalKind]>,
    ) -> SessionSignalsSnapshot {
        let limit = limit
            .unwrap_or(DEFAULT_SESSION_SIGNALS_LIMIT)
            .clamp(1, MAX_SESSION_SIGNALS);

        let matching: Vec<&SessionSignal> = self
            .entries
            .iter()
            .filter(|entry| since_id.is_none_or(|s| entry.id > s))
            .filter(|entry| kinds.is_none_or(|ks| ks.is_empty() || ks.contains(&entry.kind)))
            .collect();

        let (truncated, selected) = if matching.len() > limit {
            (true, &matching[matching.len() - limit..])
        } else {
            (false, matching.as_slice())
        };

        let signals: Vec<SessionSignal> = selected.iter().copied().cloned().collect();
        let returned_count = signals.len();

        SessionSignalsSnapshot {
            cursor: self.last_id(),
            session_started_at_ms: self.session_started_at_ms,
            returned_count,
            truncated,
            summary: self.summary,
            signals,
        }
    }
}

pub fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(u128::from(u64::MAX)) as u64
}

pub fn classify_track_departure(
    played_secs: f64,
    duration_secs: Option<f64>,
    ended_naturally: bool,
    explicit_skip: bool,
) -> Option<SessionSignalKind> {
    let played = if played_secs.is_finite() {
        played_secs.max(0.0)
    } else {
        0.0
    };

    if ended_naturally {
        return Some(SessionSignalKind::Completed);
    }

    if let Some(dur) = duration_secs.filter(|d| d.is_finite() && *d > 1.0) {
        let ratio = (played / dur).clamp(0.0, 1.0);
        if ratio >= 0.80 {
            Some(SessionSignalKind::Completed)
        } else if ratio < 0.35 || (dur >= 90.0 && played < 30.0) {
            if played >= 1.5 || explicit_skip {
                Some(SessionSignalKind::SkippedEarly)
            } else {
                None
            }
        } else {
            Some(SessionSignalKind::SkippedMid)
        }
    } else if played >= 1.5 && explicit_skip {
        Some(SessionSignalKind::SkippedEarly)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::MusicProvider;

    fn sample_track(id: &str, duration_secs: Option<f64>) -> Track {
        Track {
            provider: MusicProvider::YouTubeMusic,
            video_id: id.to_string(),
            title: format!("Track {id}"),
            artist: "Test Artist".to_string(),
            artist_browse_id: None,
            album: None,
            album_browse_id: None,
            duration_text: None,
            duration_secs,
            thumbnail_url: None,
            playlist_id: None,
            set_video_id: None,
            is_liked: false,
        }
    }

    fn assert_opt_f64_approx(actual: Option<f64>, expected: f64) {
        let val = actual.expect("expected Some(f64)");
        assert!(
            (val - expected).abs() < 1e-9,
            "expected {expected}, got {val}"
        );
    }

    #[test]
    fn kind_parse_and_as_str_roundtrip() {
        let expected_names = [
            (SessionSignalKind::Liked, "liked"),
            (SessionSignalKind::Unliked, "unliked"),
            (SessionSignalKind::Completed, "completed"),
            (SessionSignalKind::SkippedEarly, "skipped_early"),
            (SessionSignalKind::SkippedMid, "skipped_mid"),
            (SessionSignalKind::Replayed, "replayed"),
            (SessionSignalKind::QueueRemoved, "queue_removed"),
        ];

        assert_eq!(SessionSignalKind::ALL.len(), expected_names.len());
        for (kind, name) in expected_names {
            assert_eq!(kind.as_str(), name);
            assert_eq!(SessionSignalKind::parse(name), Ok(kind));
        }
    }

    #[test]
    fn kind_parse_handles_whitespace_case_and_unknown() {
        assert_eq!(
            SessionSignalKind::parse("  SKIPPED_EARLY \n"),
            Ok(SessionSignalKind::SkippedEarly)
        );
        assert_eq!(
            SessionSignalKind::parse("\tQueue_Removed "),
            Ok(SessionSignalKind::QueueRemoved)
        );

        let err = SessionSignalKind::parse("disliked").expect_err("unknown kind should fail");
        assert_eq!(
            err,
            "Unknown session signal kind 'disliked'. Expected one of: liked, unliked, completed, skipped_early, skipped_mid, replayed, queue_removed."
        );
    }

    #[test]
    fn classify_ended_naturally_always_completed() {
        assert_eq!(
            classify_track_departure(0.0, None, true, false),
            Some(SessionSignalKind::Completed)
        );
        assert_eq!(
            classify_track_departure(0.0, Some(0.0), true, false),
            Some(SessionSignalKind::Completed)
        );
        assert_eq!(
            classify_track_departure(5.0, Some(240.0), true, true),
            Some(SessionSignalKind::Completed)
        );
    }

    #[test]
    fn classify_high_completion_ratio_is_completed() {
        assert_eq!(
            classify_track_departure(160.0, Some(200.0), false, true),
            Some(SessionSignalKind::Completed)
        );
        assert_eq!(
            classify_track_departure(210.0, Some(200.0), false, false),
            Some(SessionSignalKind::Completed)
        );
    }

    #[test]
    fn classify_early_skips_and_short_switch_suppression() {
        // ratio < 0.35 with played >= 1.5 -> SkippedEarly
        assert_eq!(
            classify_track_departure(20.0, Some(200.0), false, false),
            Some(SessionSignalKind::SkippedEarly)
        );
        // dur >= 90.0 && played < 30.0 -> SkippedEarly
        assert_eq!(
            classify_track_departure(29.0, Some(95.0), false, false),
            Some(SessionSignalKind::SkippedEarly)
        );
        assert_eq!(
            classify_track_departure(25.0, Some(100.0), false, false),
            Some(SessionSignalKind::SkippedEarly)
        );
        // played < 1.5 on non-explicit switch -> None
        assert_eq!(
            classify_track_departure(1.0, Some(200.0), false, false),
            None
        );
        assert_eq!(
            classify_track_departure(0.0, Some(200.0), false, false),
            None
        );
        // explicit_skip at 0.5s -> SkippedEarly
        assert_eq!(
            classify_track_departure(0.5, Some(200.0), false, true),
            Some(SessionSignalKind::SkippedEarly)
        );
    }

    #[test]
    fn classify_mid_skips() {
        // ratio in [0.35, 0.80) with played >= 30.0
        assert_eq!(
            classify_track_departure(100.0, Some(200.0), false, true),
            Some(SessionSignalKind::SkippedMid)
        );
        assert_eq!(
            classify_track_departure(35.0, Some(100.0), false, false),
            Some(SessionSignalKind::SkippedMid)
        );
        // dur < 90.0 with ratio >= 0.35 and < 0.80
        assert_eq!(
            classify_track_departure(25.0, Some(60.0), false, false),
            Some(SessionSignalKind::SkippedMid)
        );
        // Just below 0.80
        assert_eq!(
            classify_track_departure(159.0, Some(200.0), false, true),
            Some(SessionSignalKind::SkippedMid)
        );
    }

    #[test]
    fn classify_unknown_or_tiny_duration_and_non_finite_inputs() {
        assert_eq!(
            classify_track_departure(10.0, None, false, true),
            Some(SessionSignalKind::SkippedEarly)
        );
        assert_eq!(classify_track_departure(10.0, None, false, false), None);
        assert_eq!(classify_track_departure(1.0, None, false, true), None);
        assert_eq!(
            classify_track_departure(5.0, Some(1.0), false, true),
            Some(SessionSignalKind::SkippedEarly)
        );
        assert_eq!(
            classify_track_departure(5.0, Some(0.5), false, false),
            None
        );

        // Non-finite values handled safely
        assert_eq!(
            classify_track_departure(f64::NAN, Some(200.0), false, false),
            None
        );
        assert_eq!(
            classify_track_departure(f64::NAN, Some(200.0), false, true),
            Some(SessionSignalKind::SkippedEarly)
        );
        assert_eq!(
            classify_track_departure(f64::INFINITY, Some(200.0), false, false),
            None
        );
        assert_eq!(
            classify_track_departure(10.0, Some(f64::NAN), false, true),
            Some(SessionSignalKind::SkippedEarly)
        );
        assert_eq!(
            classify_track_departure(10.0, Some(f64::INFINITY), false, false),
            None
        );
        assert_eq!(
            classify_track_departure(f64::NEG_INFINITY, Some(200.0), true, false),
            Some(SessionSignalKind::Completed)
        );
    }

    #[test]
    fn empty_log_snapshot() {
        let log = SessionSignalsLog::with_started_at(1_700_000_000_000);
        assert_eq!(log.last_id(), 0);

        let snap = log.query(None, None, None);
        assert_eq!(snap.cursor, 0);
        assert_eq!(snap.session_started_at_ms, 1_700_000_000_000);
        assert_eq!(snap.returned_count, 0);
        assert!(!snap.truncated);
        assert_eq!(snap.summary, SessionSignalsSummary::default());
        assert!(snap.signals.is_empty());
    }

    #[test]
    fn record_all_kinds_updates_summary_ids_and_completion_ratio() {
        let mut log = SessionSignalsLog::with_started_at(1000);

        let id1 = log.record_at(
            1001,
            SessionSignalKind::Liked,
            sample_track("t1", Some(200.0)),
            Some(50.0),
            Some(200.0),
            Some("user_like"),
        );
        let id2 = log.record_at(
            1002,
            SessionSignalKind::Unliked,
            sample_track("t2", Some(200.0)),
            Some(300.0),
            Some(200.0),
            Some(String::from("user_unlike")),
        );
        let id3 = log.record_at(
            1003,
            SessionSignalKind::Completed,
            sample_track("t3", Some(180.0)),
            Some(180.0),
            Some(180.0),
            None::<&str>,
        );
        let id4 = log.record_at(
            1004,
            SessionSignalKind::SkippedEarly,
            sample_track("t4", Some(200.0)),
            Some(-5.0),
            Some(200.0),
            Some("next_track"),
        );
        let id5 = log.record_at(
            1005,
            SessionSignalKind::SkippedMid,
            sample_track("t5", Some(200.0)),
            Some(90.0),
            Some(0.0),
            Some("next_track"),
        );
        let id6 = log.record_at(
            1006,
            SessionSignalKind::Replayed,
            sample_track("t6", Some(200.0)),
            Some(f64::NAN),
            Some(200.0),
            Some("seek_back"),
        );
        let id7 = log.record_at(
            1007,
            SessionSignalKind::QueueRemoved,
            sample_track("t7", None),
            None,
            Some(f64::INFINITY),
            Some("remove_from_queue"),
        );

        assert_eq!([id1, id2, id3, id4, id5, id6, id7], [1, 2, 3, 4, 5, 6, 7]);
        assert_eq!(log.last_id(), 7);

        let snap = log.query(None, None, None);
        assert_eq!(snap.cursor, 7);
        assert_eq!(snap.returned_count, 7);
        assert!(!snap.truncated);
        assert_eq!(
            snap.summary,
            SessionSignalsSummary {
                liked_count: 1,
                unliked_count: 1,
                completed_count: 1,
                skipped_early_count: 1,
                skipped_mid_count: 1,
                replayed_count: 1,
                queue_removed_count: 1,
            }
        );

        // Normal ratio
        assert_opt_f64_approx(snap.signals[0].completion_ratio, 0.25);
        assert_eq!(snap.signals[0].reason.as_deref(), Some("user_like"));
        // Clamped to 1.0 when played > duration
        assert_opt_f64_approx(snap.signals[1].completion_ratio, 1.0);
        // Exact 1.0
        assert_opt_f64_approx(snap.signals[2].completion_ratio, 1.0);
        // Negative played_secs sanitized to None
        assert!(snap.signals[3].played_secs.is_none());
        assert!(snap.signals[3].completion_ratio.is_none());
        // Zero duration_secs sanitized to None
        assert!(snap.signals[4].duration_secs.is_none());
        assert!(snap.signals[4].completion_ratio.is_none());
        // NaN played_secs sanitized to None
        assert!(snap.signals[5].played_secs.is_none());
        assert!(snap.signals[5].completion_ratio.is_none());
        // Infinite duration_secs sanitized to None
        assert!(snap.signals[6].duration_secs.is_none());
        assert!(snap.signals[6].completion_ratio.is_none());
    }

    #[test]
    fn ring_buffer_evicts_oldest_while_preserving_cumulative_summary() {
        let mut log = SessionSignalsLog::with_started_at(500);
        let mut is_completed = false;
        for i in 1..=250u64 {
            let kind = if is_completed {
                SessionSignalKind::Completed
            } else {
                SessionSignalKind::SkippedEarly
            };
            is_completed = !is_completed;
            let id = log.record_at(
                500 + i,
                kind,
                sample_track(&format!("t{i}"), Some(180.0)),
                Some(60.0),
                Some(180.0),
                None::<&str>,
            );
            assert_eq!(id, i);
        }

        assert_eq!(log.last_id(), 250);

        let snap = log.query(None, Some(MAX_SESSION_SIGNALS), None);
        assert_eq!(snap.cursor, 250);
        assert_eq!(snap.returned_count, MAX_SESSION_SIGNALS);
        assert!(!snap.truncated);
        assert_eq!(snap.signals.first().map(|s| s.id), Some(51));
        assert_eq!(snap.signals.last().map(|s| s.id), Some(250));
        assert_eq!(snap.summary.completed_count, 125);
        assert_eq!(snap.summary.skipped_early_count, 125);
    }

    #[test]
    fn query_since_id_kinds_filter_limit_clamping_and_truncation() {
        let mut log = SessionSignalsLog::with_started_at(2000);
        let kinds_seq = [
            SessionSignalKind::Liked,        // 1
            SessionSignalKind::SkippedEarly, // 2
            SessionSignalKind::Completed,    // 3
            SessionSignalKind::Liked,        // 4
            SessionSignalKind::SkippedMid,   // 5
            SessionSignalKind::Liked,        // 6
            SessionSignalKind::Replayed,     // 7
            SessionSignalKind::Liked,        // 8
            SessionSignalKind::Completed,    // 9
            SessionSignalKind::SkippedEarly, // 10
        ];

        for (idx, kind) in kinds_seq.into_iter().enumerate() {
            log.record_at(
                2000 + idx as u64,
                kind,
                sample_track(&format!("t{}", idx + 1), Some(120.0)),
                Some(40.0),
                Some(120.0),
                None::<&str>,
            );
        }

        // Filtering by kind with empty matches still returns global cursor == last_id()
        let empty_filtered = log.query(None, None, Some(&[SessionSignalKind::QueueRemoved]));
        assert_eq!(empty_filtered.cursor, 10);
        assert_eq!(empty_filtered.returned_count, 0);
        assert!(!empty_filtered.truncated);
        assert!(empty_filtered.signals.is_empty());

        // Filtering by kind + since_id + truncation keeps most recent matching in chronological order
        let liked_recent = log.query(Some(1), Some(2), Some(&[SessionSignalKind::Liked]));
        assert_eq!(liked_recent.cursor, 10);
        assert_eq!(liked_recent.returned_count, 2);
        assert!(liked_recent.truncated);
        let ids: Vec<u64> = liked_recent.signals.iter().map(|s| s.id).collect();
        assert_eq!(ids, vec![6, 8]);

        // limit == 0 is clamped to 1, returning the single most recent matching entry
        let clamped_min = log.query(None, Some(0), None);
        assert_eq!(clamped_min.cursor, 10);
        assert_eq!(clamped_min.returned_count, 1);
        assert!(clamped_min.truncated);
        assert_eq!(clamped_min.signals[0].id, 10);

        // Empty kinds slice behaves as no kind filter
        let empty_kinds_slice = log.query(Some(8), Some(500), Some(&[]));
        assert_eq!(empty_kinds_slice.cursor, 10);
        assert_eq!(empty_kinds_slice.returned_count, 2);
        assert!(!empty_kinds_slice.truncated);
        let ids: Vec<u64> = empty_kinds_slice.signals.iter().map(|s| s.id).collect();
        assert_eq!(ids, vec![9, 10]);

        // clear() resets entries, summary, and monotonic id sequence
        log.clear();
        assert_eq!(log.last_id(), 0);
        let after_clear = log.query(None, None, None);
        assert_eq!(after_clear.cursor, 0);
        assert_eq!(after_clear.returned_count, 0);
        assert_eq!(after_clear.summary, SessionSignalsSummary::default());
        let next_id = log.record(
            SessionSignalKind::Liked,
            sample_track("after-clear", Some(100.0)),
            Some(10.0),
            Some(100.0),
            None::<&str>,
        );
        assert_eq!(next_id, 1);
    }
}
