use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rusqlite::types::Value as SqlValue;
use rusqlite::{Connection, params, params_from_iter};

use crate::models::{MusicProvider, Track};

pub const MAX_SESSION_SIGNALS: usize = 200;
pub const DEFAULT_SESSION_SIGNALS_LIMIT: usize = 50;
pub const MAX_STORED_SIGNALS: i64 = 50_000;
pub const RETENTION_DAYS: i64 = 365;
pub const REPLAY_SEEK_BACK_THRESHOLD_SECS: f64 = 15.0;
pub const REPLAY_RESTART_THRESHOLD_SECS: f64 = 15.0;
pub const REPLAY_COOLDOWN: Duration = Duration::from_secs(5);

pub const DEFAULT_TASTE_PROFILE_DAYS: u32 = 30;
pub const MAX_TASTE_PROFILE_DAYS: u32 = 365;
pub const DEFAULT_TASTE_COOLDOWN_HOURS: u32 = 48;
pub const MAX_TASTE_COOLDOWN_HOURS: u32 = 168;
pub const DEFAULT_TASTE_LIMIT: usize = 20;
pub const MAX_TASTE_LIMIT: usize = 100;
pub const MAX_COOLDOWN_TRACKS: usize = 200;

const SCHEMA_SQL: &str = "
PRAGMA busy_timeout = 3000;
PRAGMA journal_mode = WAL;
PRAGMA synchronous = NORMAL;

CREATE TABLE IF NOT EXISTS session_signals (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    session_id TEXT NOT NULL,
    timestamp_ms INTEGER NOT NULL,
    local_hour INTEGER NOT NULL,
    kind TEXT NOT NULL,
    provider TEXT NOT NULL,
    video_id TEXT NOT NULL,
    title TEXT NOT NULL,
    artist TEXT NOT NULL,
    album TEXT,
    duration TEXT NOT NULL,
    duration_secs REAL,
    is_liked INTEGER NOT NULL,
    played_secs REAL,
    completion_ratio REAL,
    reason TEXT,
    queued_by TEXT,
    queue_origin TEXT,
    queue_len INTEGER,
    prev_queue_len INTEGER,
    queue_revision INTEGER
);
CREATE INDEX IF NOT EXISTS idx_signals_session_id ON session_signals(session_id, id);
CREATE INDEX IF NOT EXISTS idx_signals_ts ON session_signals(timestamp_ms);
CREATE INDEX IF NOT EXISTS idx_signals_track ON session_signals(provider, video_id, timestamp_ms);
";

/// Columns added after the first release of the signals table. Databases
/// created by older builds lack them; `migrate_schema` adds them in place so
/// existing rows keep parsing (the new columns are NULL for old rows).
const ADDED_COLUMNS: &[(&str, &str)] = &[
    ("queue_origin", "TEXT"),
    ("queue_len", "INTEGER"),
    ("prev_queue_len", "INTEGER"),
    ("queue_revision", "INTEGER"),
];

fn migrate_schema(conn: &Connection) -> Result<(), String> {
    let mut existing = Vec::new();
    {
        let mut stmt = conn
            .prepare("PRAGMA table_info(session_signals)")
            .map_err(|err| format!("failed to read session_signals schema: {err}"))?;
        let rows = stmt
            .query_map([], |row| row.get::<_, String>(1))
            .map_err(|err| format!("failed to read session_signals columns: {err}"))?;
        for name in rows.flatten() {
            existing.push(name);
        }
    }
    for (column, ty) in ADDED_COLUMNS {
        if existing.iter().any(|name| name.eq_ignore_ascii_case(column)) {
            continue;
        }
        if let Err(err) = conn.execute_batch(&format!(
            "ALTER TABLE session_signals ADD COLUMN {column} {ty};"
        )) {
            // Another process (the app vs. the MCP server) may have added
            // it between our schema read and the ALTER.
            if !err.to_string().to_ascii_lowercase().contains("duplicate column name") {
                return Err(format!("failed to add session_signals.{column}: {err}"));
            }
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SessionSignalKind {
    Liked,
    Unliked,
    Completed,
    SkippedEarly,
    SkippedMid,
    Replayed,
    QueueRemoved,
    /// The whole queue was replaced (set, play from Liked Songs / history /
    /// a playlist / an album, play a single track, clear). Carries a
    /// [`QueueChange`] with who did it and the before/after sizes.
    QueueReplaced,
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
        Self::QueueReplaced,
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
            Self::QueueReplaced => "queue_replaced",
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
            "queue_replaced" => Ok(Self::QueueReplaced),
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum QueueSource {
    User,
    Mcp,
    Radio,
}

impl QueueSource {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Mcp => "mcp",
            Self::Radio => "radio",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "user" => Some(Self::User),
            "mcp" => Some(Self::Mcp),
            "radio" => Some(Self::Radio),
            _ => None,
        }
    }
}

/// Maximum length of an agent label in `agent:<label>` origins.
pub const MAX_AGENT_LABEL_LEN: usize = 48;

/// Fine-grained provenance of a queue entry or a queue replacement.
///
/// `QueueSource` stays the coarse, persisted `queued_by` value (user / mcp /
/// radio) that taste-profile feedback is computed from; `QueueOrigin` adds
/// where in the app (or which agent) a track came from. Serialized as
/// `user`, `liked`, `history`, `playlist`, `album`, `artist`, `search`,
/// `home`, `clipboard`, `radio`, `agent` or `agent:<label>`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum QueueOrigin {
    User,
    Liked,
    History,
    Playlist,
    Album,
    Artist,
    Search,
    Home,
    Clipboard,
    Radio,
    Agent(Option<String>),
}

impl QueueOrigin {
    /// An agent origin with an optional caller-supplied label. The label is
    /// trimmed, stripped of control characters and capped at
    /// [`MAX_AGENT_LABEL_LEN`] characters; an empty label means plain `agent`.
    pub fn agent(label: Option<&str>) -> Self {
        let cleaned = label.map(|raw| {
            raw.trim()
                .chars()
                .filter(|c| !c.is_control())
                .take(MAX_AGENT_LABEL_LEN)
                .collect::<String>()
                .trim()
                .to_string()
        });
        Self::Agent(cleaned.filter(|l| !l.is_empty()))
    }

    pub fn label(&self) -> String {
        match self {
            Self::User => "user".to_string(),
            Self::Liked => "liked".to_string(),
            Self::History => "history".to_string(),
            Self::Playlist => "playlist".to_string(),
            Self::Album => "album".to_string(),
            Self::Artist => "artist".to_string(),
            Self::Search => "search".to_string(),
            Self::Home => "home".to_string(),
            Self::Clipboard => "clipboard".to_string(),
            Self::Radio => "radio".to_string(),
            Self::Agent(None) => "agent".to_string(),
            Self::Agent(Some(label)) => format!("agent:{label}"),
        }
    }

    #[allow(dead_code)]
    pub fn parse(raw: &str) -> Option<Self> {
        let trimmed = raw.trim();
        let lower = trimmed.to_ascii_lowercase();
        if lower.starts_with("agent:") {
            // ASCII lowercasing keeps byte offsets, so slicing `trimmed` is safe.
            return Some(Self::agent(Some(&trimmed["agent:".len()..])));
        }
        match lower.as_str() {
            "user" => Some(Self::User),
            "liked" => Some(Self::Liked),
            "history" => Some(Self::History),
            "playlist" => Some(Self::Playlist),
            "album" => Some(Self::Album),
            "artist" => Some(Self::Artist),
            "search" => Some(Self::Search),
            "home" => Some(Self::Home),
            "clipboard" => Some(Self::Clipboard),
            "radio" => Some(Self::Radio),
            "agent" | "mcp" | "ipc" => Some(Self::Agent(None)),
            _ => None,
        }
    }

    /// Coarse persisted source: agents map to `mcp`, radio to `radio`, and
    /// every in-app action to `user`.
    pub const fn source(&self) -> QueueSource {
        match self {
            Self::Agent(_) => QueueSource::Mcp,
            Self::Radio => QueueSource::Radio,
            _ => QueueSource::User,
        }
    }
}

impl From<QueueSource> for QueueOrigin {
    fn from(source: QueueSource) -> Self {
        match source {
            QueueSource::User => Self::User,
            QueueSource::Mcp => Self::Agent(None),
            QueueSource::Radio => Self::Radio,
        }
    }
}

/// Details attached to a `queue_replaced` signal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueueChange {
    /// `QueueOrigin::label()` of whoever replaced the queue.
    pub origin: String,
    pub new_len: u64,
    pub prev_len: u64,
    /// Queue revision after the replacement.
    pub revision: u64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum SessionSignalsScope {
    #[default]
    Session,
    All,
}

impl SessionSignalsScope {
    #[allow(dead_code)]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Session => "session",
            Self::All => "all",
        }
    }

    #[allow(dead_code)]
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "session" => Ok(Self::Session),
            "all" => Ok(Self::All),
            _ => Err(format!(
                "Unknown scope '{raw}'. Expected one of: session, all."
            )),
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
    pub queued_by: Option<QueueSource>,
    /// Present only on `queue_replaced` signals.
    pub queue_change: Option<QueueChange>,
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
    pub queue_replaced_count: u64,
}

impl SessionSignalsSummary {
    fn add(&mut self, kind: SessionSignalKind, count: u64) {
        let counter = match kind {
            SessionSignalKind::Liked => &mut self.liked_count,
            SessionSignalKind::Unliked => &mut self.unliked_count,
            SessionSignalKind::Completed => &mut self.completed_count,
            SessionSignalKind::SkippedEarly => &mut self.skipped_early_count,
            SessionSignalKind::SkippedMid => &mut self.skipped_mid_count,
            SessionSignalKind::Replayed => &mut self.replayed_count,
            SessionSignalKind::QueueRemoved => &mut self.queue_removed_count,
            SessionSignalKind::QueueReplaced => &mut self.queue_replaced_count,
        };
        *counter = counter.saturating_add(count);
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct SessionSignalsSnapshot {
    pub scope: SessionSignalsScope,
    pub cursor: u64,
    pub session_started_at_ms: u64,
    pub returned_count: usize,
    pub truncated: bool,
    pub summary: SessionSignalsSummary,
    pub signals: Vec<SessionSignal>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TasteTrackScore {
    pub video_id: String,
    pub provider: MusicProvider,
    pub title: String,
    pub artist: String,
    pub album: Option<String>,
    pub score: f64,
    pub likes: u64,
    pub completions: u64,
    pub replays: u64,
    pub early_skips: u64,
    pub last_seen_ms: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TasteArtistScore {
    pub artist: String,
    pub score: f64,
    pub likes: u64,
    pub completions: u64,
    pub replays: u64,
    pub early_skips: u64,
    pub queue_removals: u64,
    pub unique_tracks: u64,
    pub last_seen_ms: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TasteHardVetoes {
    pub tracks: Vec<TasteTrackScore>,
    pub artists: Vec<TasteArtistScore>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TasteCooldownTrack {
    pub video_id: String,
    pub provider: MusicProvider,
    pub title: String,
    pub artist: String,
    pub last_played_ms: u64,
    pub last_kind: SessionSignalKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TimeOfDayArtistCount {
    pub artist: String,
    pub count: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TimeOfDayBucket {
    pub positive_signals: u64,
    pub top_artists: Vec<TimeOfDayArtistCount>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TasteTimeOfDay {
    pub morning: TimeOfDayBucket,
    pub afternoon: TimeOfDayBucket,
    pub evening: TimeOfDayBucket,
    pub late_night: TimeOfDayBucket,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TasteMcpFeedback {
    pub total_signals: u64,
    pub accepted_count: u64,
    pub rejected_count: u64,
    pub acceptance_rate: Option<f64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TasteProfile {
    pub window_days: u32,
    pub cooldown_hours: u32,
    pub total_signals: u64,
    pub summary: SessionSignalsSummary,
    pub top_tracks: Vec<TasteTrackScore>,
    pub top_artists: Vec<TasteArtistScore>,
    pub hard_vetoes: TasteHardVetoes,
    pub recent_cooldown: Vec<TasteCooldownTrack>,
    pub time_of_day: TasteTimeOfDay,
    pub mcp_feedback: TasteMcpFeedback,
}

pub fn signals_db_path() -> PathBuf {
    for var in ["MUZAK_CONFIG_DIR", "YOUTUBE_RUNE_CONFIG_DIR"] {
        if let Some(dir) = std::env::var_os(var).filter(|value| !value.is_empty()) {
            return PathBuf::from(dir).join("signals.db");
        }
    }
    let home = std::env::var_os("HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    home.join(".config")
        .join("youtube-rune")
        .join("signals.db")
}

fn next_session_id(session_started_at_ms: u64) -> String {
    static SESSION_SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = SESSION_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("{session_started_at_ms}-{}-{seq}", std::process::id())
}

fn u64_to_i64(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

fn i64_to_u64(value: i64) -> u64 {
    u64::try_from(value).unwrap_or(0)
}

pub struct SessionSignalsLog {
    conn: Connection,
    is_in_memory: bool,
    session_id: String,
    session_started_at_ms: u64,
}

impl fmt::Debug for SessionSignalsLog {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SessionSignalsLog")
            .field("is_in_memory", &self.is_in_memory)
            .field("session_id", &self.session_id)
            .field("session_started_at_ms", &self.session_started_at_ms)
            .field("last_id", &self.last_id())
            .finish()
    }
}

impl Default for SessionSignalsLog {
    fn default() -> Self {
        Self::new()
    }
}

impl SessionSignalsLog {
    pub fn new() -> Self {
        let path = signals_db_path();
        match Self::open_path(&path) {
            Ok(log) => log,
            Err(err) => {
                eprintln!(
                    "session_signals: failed to open {}: {err}; falling back to in-memory database",
                    path.display()
                );
                Self::in_memory()
            }
        }
    }

    pub fn in_memory() -> Self {
        Self::with_started_at(now_epoch_ms())
    }

    pub fn with_started_at(session_started_at_ms: u64) -> Self {
        let conn = Connection::open_in_memory()
            .expect("failed to open in-memory sqlite database for session_signals");
        conn.execute_batch(SCHEMA_SQL)
            .expect("failed to initialize in-memory session_signals schema");
        migrate_schema(&conn).expect("failed to migrate in-memory session_signals schema");
        Self {
            conn,
            is_in_memory: true,
            session_id: next_session_id(session_started_at_ms),
            session_started_at_ms,
        }
    }

    pub fn open_path(path: &Path) -> Result<Self, String> {
        Self::open_path_with_started_at(path, now_epoch_ms())
    }

    pub fn open_path_with_started_at(
        path: &Path,
        session_started_at_ms: u64,
    ) -> Result<Self, String> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent).map_err(|err| {
                format!(
                    "failed to create signals directory {}: {err}",
                    parent.display()
                )
            })?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if let Err(err) = fs::set_permissions(parent, fs::Permissions::from_mode(0o700)) {
                    eprintln!(
                        "session_signals: failed to set permissions on {}: {err}",
                        parent.display()
                    );
                }
            }
        }

        let conn = Connection::open(path)
            .map_err(|err| format!("failed to open {}: {err}", path.display()))?;
        conn.execute_batch(SCHEMA_SQL)
            .map_err(|err| format!("failed to initialize schema in {}: {err}", path.display()))?;
        migrate_schema(&conn)
            .map_err(|err| format!("failed to migrate schema in {}: {err}", path.display()))?;

        let log = Self {
            conn,
            is_in_memory: false,
            session_id: next_session_id(session_started_at_ms),
            session_started_at_ms,
        };
        log.prune_old_rows(session_started_at_ms);
        Ok(log)
    }

    fn prune_old_rows(&self, now_ms: u64) {
        let retention_ms = (RETENTION_DAYS as u64).saturating_mul(86_400_000);
        let cutoff_ms = now_ms.saturating_sub(retention_ms);
        if cutoff_ms > 0
            && let Err(err) = self.conn.execute(
                "DELETE FROM session_signals WHERE timestamp_ms < ?1",
                params![u64_to_i64(cutoff_ms)],
            )
        {
            eprintln!("session_signals: failed to prune expired rows: {err}");
        }

        let count: i64 = match self.conn.query_row(
            "SELECT COUNT(*) FROM session_signals",
            [],
            |row| row.get(0),
        ) {
            Ok(c) => c,
            Err(err) => {
                eprintln!("session_signals: failed to count stored rows: {err}");
                return;
            }
        };

        if count > MAX_STORED_SIGNALS
            && let Err(err) = self.conn.execute(
                "DELETE FROM session_signals WHERE id <= (SELECT id FROM session_signals ORDER BY id DESC LIMIT 1 OFFSET ?1)",
                params![MAX_STORED_SIGNALS],
            )
        {
            eprintln!("session_signals: failed to cap stored rows: {err}");
        }
    }

    pub fn last_id(&self) -> u64 {
        self.scope_cursor(SessionSignalsScope::Session)
    }

    #[allow(dead_code)]
    pub fn clear(&mut self) {
        if self.is_in_memory {
            if let Err(err) = self.conn.execute("DELETE FROM session_signals", []) {
                eprintln!("session_signals: failed to clear in-memory rows: {err}");
            }
            let _ = self.conn.execute(
                "DELETE FROM sqlite_sequence WHERE name = 'session_signals'",
                [],
            );
        }
        self.session_started_at_ms = now_epoch_ms();
        self.session_id = next_session_id(self.session_started_at_ms);
    }

    pub fn record(
        &mut self,
        kind: SessionSignalKind,
        track: Track,
        played_secs: Option<f64>,
        duration_secs: Option<f64>,
        reason: Option<impl Into<String>>,
        queued_by: Option<QueueSource>,
    ) -> u64 {
        self.record_at(
            now_epoch_ms(),
            kind,
            track,
            played_secs,
            duration_secs,
            reason,
            queued_by,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn record_at(
        &mut self,
        timestamp_ms: u64,
        kind: SessionSignalKind,
        track: Track,
        played_secs: Option<f64>,
        duration_secs: Option<f64>,
        reason: Option<impl Into<String>>,
        queued_by: Option<QueueSource>,
    ) -> u64 {
        self.record_at_with_local_hour(
            timestamp_ms,
            None,
            kind,
            track,
            played_secs,
            duration_secs,
            reason,
            queued_by,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn record_at_with_local_hour(
        &mut self,
        timestamp_ms: u64,
        local_hour: Option<u8>,
        kind: SessionSignalKind,
        track: Track,
        played_secs: Option<f64>,
        duration_secs: Option<f64>,
        reason: Option<impl Into<String>>,
        queued_by: Option<QueueSource>,
    ) -> u64 {
        self.insert_row(
            timestamp_ms,
            local_hour,
            kind,
            &track,
            played_secs,
            duration_secs,
            reason.map(Into::into),
            queued_by,
            None,
        )
    }

    /// Records that the whole queue was replaced. `track` is the entry that
    /// is current (or first) in the new queue, if any.
    pub fn record_queue_replaced(
        &mut self,
        track: Option<&Track>,
        origin: &QueueOrigin,
        new_len: usize,
        prev_len: usize,
        revision: u64,
        reason: &str,
    ) -> u64 {
        self.record_queue_replaced_at(
            now_epoch_ms(),
            track,
            origin,
            new_len,
            prev_len,
            revision,
            reason,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn record_queue_replaced_at(
        &mut self,
        timestamp_ms: u64,
        track: Option<&Track>,
        origin: &QueueOrigin,
        new_len: usize,
        prev_len: usize,
        revision: u64,
        reason: &str,
    ) -> u64 {
        let blank;
        let track = match track {
            Some(track) => track,
            None => {
                blank = Track {
                    provider: MusicProvider::YouTubeMusic,
                    video_id: String::new(),
                    title: String::new(),
                    artist: String::new(),
                    artist_browse_id: None,
                    album: None,
                    album_browse_id: None,
                    duration_text: None,
                    duration_secs: None,
                    thumbnail_url: None,
                    playlist_id: None,
                    set_video_id: None,
                    is_liked: false,
                };
                &blank
            }
        };
        let change = QueueChange {
            origin: origin.label(),
            new_len: new_len as u64,
            prev_len: prev_len as u64,
            revision,
        };
        self.insert_row(
            timestamp_ms,
            None,
            SessionSignalKind::QueueReplaced,
            track,
            None,
            None,
            Some(reason.to_string()),
            Some(origin.source()),
            Some(&change),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn insert_row(
        &mut self,
        timestamp_ms: u64,
        local_hour: Option<u8>,
        kind: SessionSignalKind,
        track: &Track,
        played_secs: Option<f64>,
        duration_secs: Option<f64>,
        reason_str: Option<String>,
        queued_by: Option<QueueSource>,
        queue_change: Option<&QueueChange>,
    ) -> u64 {
        let played_secs = played_secs.filter(|v| v.is_finite() && *v >= 0.0);
        let duration_secs = duration_secs.filter(|v| v.is_finite() && *v > 0.0);
        let completion_ratio = match (played_secs, duration_secs) {
            (Some(played), Some(dur)) if dur > 0.0 => Some((played / dur).clamp(0.0, 1.0)),
            _ => None,
        };
        let duration = track.display_duration();
        let local_hour_param = local_hour.map(|h| i64::from(h % 24));

        let result = self.conn.execute(
            "INSERT INTO session_signals (
                session_id,
                timestamp_ms,
                local_hour,
                kind,
                provider,
                video_id,
                title,
                artist,
                album,
                duration,
                duration_secs,
                is_liked,
                played_secs,
                completion_ratio,
                reason,
                queued_by,
                queue_origin,
                queue_len,
                prev_queue_len,
                queue_revision
            ) VALUES (
                ?1,
                ?2,
                COALESCE(?3, CAST(strftime('%H', ?2 / 1000, 'unixepoch', 'localtime') AS INTEGER), 0),
                ?4,
                ?5,
                ?6,
                ?7,
                ?8,
                ?9,
                ?10,
                ?11,
                ?12,
                ?13,
                ?14,
                ?15,
                ?16,
                ?17,
                ?18,
                ?19,
                ?20
            )",
            params![
                &self.session_id,
                u64_to_i64(timestamp_ms),
                local_hour_param,
                kind.as_str(),
                track.provider.id(),
                &track.video_id,
                &track.title,
                &track.artist,
                track.album.as_deref(),
                &duration,
                duration_secs,
                i64::from(track.is_liked),
                played_secs,
                completion_ratio,
                reason_str.as_deref(),
                queued_by.map(QueueSource::as_str),
                queue_change.map(|c| c.origin.as_str()),
                queue_change.map(|c| u64_to_i64(c.new_len)),
                queue_change.map(|c| u64_to_i64(c.prev_len)),
                queue_change.map(|c| u64_to_i64(c.revision)),
            ],
        );

        match result {
            Ok(_) => i64_to_u64(self.conn.last_insert_rowid()),
            Err(err) => {
                eprintln!("session_signals: failed to insert signal: {err}");
                0
            }
        }
    }

    #[allow(dead_code)]
    pub fn query(
        &self,
        since_id: Option<u64>,
        limit: Option<usize>,
        kinds: Option<&[SessionSignalKind]>,
    ) -> SessionSignalsSnapshot {
        self.query_with_options(SessionSignalsScope::Session, since_id, None, limit, kinds)
    }

    pub fn query_with_options(
        &self,
        scope: SessionSignalsScope,
        since_id: Option<u64>,
        since_ms: Option<u64>,
        limit: Option<usize>,
        kinds: Option<&[SessionSignalKind]>,
    ) -> SessionSignalsSnapshot {
        let limit = limit
            .unwrap_or(DEFAULT_SESSION_SIGNALS_LIMIT)
            .clamp(1, MAX_SESSION_SIGNALS);

        let cursor = self.scope_cursor(scope);
        let summary = self.scope_summary(scope);

        let mut conditions: Vec<String> = Vec::new();
        let mut sql_params: Vec<SqlValue> = Vec::new();

        if scope == SessionSignalsScope::Session {
            sql_params.push(SqlValue::Text(self.session_id.clone()));
            conditions.push(format!("session_id = ?{}", sql_params.len()));
        }
        if let Some(id) = since_id {
            sql_params.push(SqlValue::Integer(u64_to_i64(id)));
            conditions.push(format!("id > ?{}", sql_params.len()));
        }
        if let Some(ts) = since_ms {
            sql_params.push(SqlValue::Integer(u64_to_i64(ts)));
            conditions.push(format!("timestamp_ms >= ?{}", sql_params.len()));
        }
        if let Some(ks) = kinds
            && !ks.is_empty()
        {
            let mut placeholders = Vec::with_capacity(ks.len());
            for kind in ks {
                sql_params.push(SqlValue::Text(kind.as_str().to_string()));
                placeholders.push(format!("?{}", sql_params.len()));
            }
            conditions.push(format!("kind IN ({})", placeholders.join(", ")));
        }

        let where_clause = if conditions.is_empty() {
            String::new()
        } else {
            format!(" WHERE {}", conditions.join(" AND "))
        };

        let fetch_limit = (limit + 1) as i64;
        sql_params.push(SqlValue::Integer(fetch_limit));
        let limit_placeholder = sql_params.len();

        let sql = format!(
            "SELECT id, timestamp_ms, kind, provider, video_id, title, artist, album, \
             duration, duration_secs, is_liked, played_secs, completion_ratio, reason, queued_by, \
             queue_origin, queue_len, prev_queue_len, queue_revision \
             FROM session_signals{where_clause} ORDER BY id DESC LIMIT ?{limit_placeholder}"
        );

        let mut signals = Vec::new();
        match self.conn.prepare(&sql) {
            Ok(mut stmt) => match stmt.query_map(params_from_iter(sql_params.iter()), |row| {
                let id = i64_to_u64(row.get::<_, i64>(0)?);
                let timestamp_ms = i64_to_u64(row.get::<_, i64>(1)?);
                let kind_raw: String = row.get(2)?;
                let provider_raw: String = row.get(3)?;
                let video_id: String = row.get(4)?;
                let title: String = row.get(5)?;
                let artist: String = row.get(6)?;
                let album: Option<String> = row.get(7)?;
                let duration: String = row.get(8)?;
                let duration_secs: Option<f64> = row.get(9)?;
                let is_liked_int: i64 = row.get(10)?;
                let played_secs: Option<f64> = row.get(11)?;
                let completion_ratio: Option<f64> = row.get(12)?;
                let reason: Option<String> = row.get(13)?;
                let queued_by_raw: Option<String> = row.get(14)?;
                let queue_origin: Option<String> = row.get(15)?;
                let queue_len: Option<i64> = row.get(16)?;
                let prev_queue_len: Option<i64> = row.get(17)?;
                let queue_revision: Option<i64> = row.get(18)?;

                let Ok(kind) = SessionSignalKind::parse(&kind_raw) else {
                    return Ok(None);
                };
                let provider =
                    MusicProvider::parse(&provider_raw).unwrap_or(MusicProvider::YouTubeMusic);
                let queued_by = queued_by_raw.as_deref().and_then(QueueSource::parse);
                let queue_change = (kind == SessionSignalKind::QueueReplaced).then(|| QueueChange {
                    origin: queue_origin.unwrap_or_else(|| {
                        queued_by.map_or("unknown", QueueSource::as_str).to_string()
                    }),
                    new_len: queue_len.map_or(0, i64_to_u64),
                    prev_len: prev_queue_len.map_or(0, i64_to_u64),
                    revision: queue_revision.map_or(0, i64_to_u64),
                });

                let track = Track {
                    provider,
                    video_id,
                    title,
                    artist,
                    artist_browse_id: None,
                    album,
                    album_browse_id: None,
                    duration_text: (!duration.is_empty()).then_some(duration),
                    duration_secs,
                    thumbnail_url: None,
                    playlist_id: None,
                    set_video_id: None,
                    is_liked: is_liked_int != 0,
                };

                Ok(Some(SessionSignal {
                    id,
                    timestamp_ms,
                    kind,
                    track,
                    played_secs,
                    duration_secs,
                    completion_ratio,
                    reason,
                    queued_by,
                    queue_change,
                }))
            }) {
                Ok(rows) => {
                    for row in rows {
                        match row {
                            Ok(Some(signal)) => signals.push(signal),
                            Ok(None) => {}
                            Err(err) => {
                                eprintln!("session_signals: failed to decode signal row: {err}");
                            }
                        }
                    }
                }
                Err(err) => {
                    eprintln!("session_signals: failed to query signals: {err}");
                }
            },
            Err(err) => {
                eprintln!("session_signals: failed to prepare signals query: {err}");
            }
        }

        let truncated = signals.len() > limit;
        if truncated {
            signals.truncate(limit);
        }
        signals.reverse();
        let returned_count = signals.len();

        SessionSignalsSnapshot {
            scope,
            cursor,
            session_started_at_ms: self.session_started_at_ms,
            returned_count,
            truncated,
            summary,
            signals,
        }
    }

    #[allow(dead_code)]
    pub fn taste_profile(
        &self,
        days: u32,
        cooldown_hours: u32,
        limit: usize,
        provider: Option<MusicProvider>,
    ) -> TasteProfile {
        self.taste_profile_at(now_epoch_ms(), days, cooldown_hours, limit, provider)
    }

    pub fn taste_profile_at(
        &self,
        now_ms: u64,
        days: u32,
        cooldown_hours: u32,
        limit: usize,
        provider: Option<MusicProvider>,
    ) -> TasteProfile {
        let window_days = days.clamp(1, MAX_TASTE_PROFILE_DAYS);
        let cooldown_hours = cooldown_hours.clamp(1, MAX_TASTE_COOLDOWN_HOURS);
        let limit = limit.clamp(1, MAX_TASTE_LIMIT);

        let window_cutoff_ms = now_ms.saturating_sub(u64::from(window_days) * 86_400_000);
        let cooldown_cutoff_ms = now_ms.saturating_sub(u64::from(cooldown_hours) * 3_600_000);
        let provider_id = provider.map(MusicProvider::id);

        let (summary, total_signals) = self.window_summary(window_cutoff_ms, provider_id);
        let top_tracks = self.query_track_scores(window_cutoff_ms, provider_id, limit, false);
        let veto_tracks = self.query_track_scores(window_cutoff_ms, provider_id, limit, true);
        let top_artists = self.query_artist_scores(window_cutoff_ms, provider_id, limit, false);
        let veto_artists = self.query_artist_scores(window_cutoff_ms, provider_id, limit, true);
        let recent_cooldown = self.query_recent_cooldown(cooldown_cutoff_ms, provider_id);
        let time_of_day = self.query_time_of_day(window_cutoff_ms, provider_id);
        let mcp_feedback = self.query_mcp_feedback(window_cutoff_ms, provider_id);

        TasteProfile {
            window_days,
            cooldown_hours,
            total_signals,
            summary,
            top_tracks,
            top_artists,
            hard_vetoes: TasteHardVetoes {
                tracks: veto_tracks,
                artists: veto_artists,
            },
            recent_cooldown,
            time_of_day,
            mcp_feedback,
        }
    }

    fn scope_cursor(&self, scope: SessionSignalsScope) -> u64 {
        let result: rusqlite::Result<i64> = match scope {
            SessionSignalsScope::Session => self.conn.query_row(
                "SELECT COALESCE(MAX(id), 0) FROM session_signals WHERE session_id = ?1",
                params![&self.session_id],
                |row| row.get(0),
            ),
            SessionSignalsScope::All => self.conn.query_row(
                "SELECT COALESCE(MAX(id), 0) FROM session_signals",
                [],
                |row| row.get(0),
            ),
        };
        match result {
            Ok(max_id) => i64_to_u64(max_id),
            Err(err) => {
                eprintln!("session_signals: failed to query cursor: {err}");
                0
            }
        }
    }

    fn scope_summary(&self, scope: SessionSignalsScope) -> SessionSignalsSummary {
        let mut summary = SessionSignalsSummary::default();
        let sql = match scope {
            SessionSignalsScope::Session => {
                "SELECT kind, COUNT(*) FROM session_signals WHERE session_id = ?1 GROUP BY kind"
            }
            SessionSignalsScope::All => {
                "SELECT kind, COUNT(*) FROM session_signals GROUP BY kind"
            }
        };
        let mut stmt = match self.conn.prepare(sql) {
            Ok(stmt) => stmt,
            Err(err) => {
                eprintln!("session_signals: failed to prepare summary query: {err}");
                return summary;
            }
        };
        let parse_row = |row: &rusqlite::Row<'_>| -> rusqlite::Result<(String, i64)> {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        };
        let rows_result = match scope {
            SessionSignalsScope::Session => stmt.query_map(params![&self.session_id], parse_row),
            SessionSignalsScope::All => stmt.query_map([], parse_row),
        };
        if let Ok(rows) = rows_result {
            for row in rows.flatten() {
                if let Ok(kind) = SessionSignalKind::parse(&row.0) {
                    summary.add(kind, i64_to_u64(row.1));
                }
            }
        }
        summary
    }

    fn window_summary(
        &self,
        window_cutoff_ms: u64,
        provider_id: Option<&str>,
    ) -> (SessionSignalsSummary, u64) {
        let mut summary = SessionSignalsSummary::default();
        let mut total_signals: u64 = 0;

        let mut stmt = match self.conn.prepare(
            "SELECT kind, COUNT(*)
             FROM session_signals
             WHERE timestamp_ms >= ?1
               AND (?2 IS NULL OR provider = ?2)
               AND kind != 'queue_replaced'
             GROUP BY kind",
        ) {
            Ok(stmt) => stmt,
            Err(err) => {
                eprintln!("session_signals: failed to prepare window summary query: {err}");
                return (summary, total_signals);
            }
        };

        if let Ok(rows) = stmt.query_map(params![u64_to_i64(window_cutoff_ms), provider_id], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        }) {
            for (kind_raw, count_i64) in rows.flatten() {
                let count = i64_to_u64(count_i64);
                total_signals = total_signals.saturating_add(count);
                if let Ok(kind) = SessionSignalKind::parse(&kind_raw) {
                    summary.add(kind, count);
                }
            }
        }

        (summary, total_signals)
    }

    fn query_track_scores(
        &self,
        window_cutoff_ms: u64,
        provider_id: Option<&str>,
        limit: usize,
        vetoes: bool,
    ) -> Vec<TasteTrackScore> {
        let sql = if vetoes {
            "WITH agg AS (
                SELECT
                    provider,
                    video_id,
                    SUM(CASE kind
                        WHEN 'liked' THEN 4.0
                        WHEN 'replayed' THEN 3.0
                        WHEN 'completed' THEN 2.0
                        WHEN 'skipped_mid' THEN -0.5
                        WHEN 'skipped_early' THEN -3.0
                        WHEN 'queue_removed' THEN -3.0
                        WHEN 'unliked' THEN -4.0
                        ELSE 0.0
                    END) AS score,
                    SUM(CASE WHEN kind = 'liked' THEN 1 ELSE 0 END) AS likes,
                    SUM(CASE WHEN kind = 'completed' THEN 1 ELSE 0 END) AS completions,
                    SUM(CASE WHEN kind = 'replayed' THEN 1 ELSE 0 END) AS replays,
                    SUM(CASE WHEN kind = 'skipped_early' THEN 1 ELSE 0 END) AS early_skips,
                    SUM(CASE WHEN kind = 'unliked' THEN 1 ELSE 0 END) AS unlikes,
                    SUM(CASE WHEN kind = 'queue_removed' THEN 1 ELSE 0 END) AS queue_removals,
                    MAX(timestamp_ms) AS last_seen_ms,
                    MAX(id) AS latest_id,
                    MAX(CASE WHEN TRIM(title) != '' THEN id END) AS latest_title_id,
                    MAX(CASE WHEN TRIM(artist) != '' THEN id END) AS latest_artist_id,
                    MAX(CASE WHEN album IS NOT NULL AND TRIM(album) != '' THEN id END) AS latest_album_id
                FROM session_signals
                WHERE timestamp_ms >= ?1
                  AND (?2 IS NULL OR provider = ?2)
                  AND kind != 'queue_replaced'
                GROUP BY provider, video_id
            )
            SELECT
                agg.video_id,
                agg.provider,
                COALESCE(t.title, latest.title, '') AS title,
                COALESCE(a.artist, latest.artist, '') AS artist,
                al.album AS album,
                agg.score,
                agg.likes,
                agg.completions,
                agg.replays,
                agg.early_skips,
                agg.last_seen_ms
            FROM agg
            LEFT JOIN session_signals AS latest ON latest.id = agg.latest_id
            LEFT JOIN session_signals AS t ON t.id = agg.latest_title_id
            LEFT JOIN session_signals AS a ON a.id = agg.latest_artist_id
            LEFT JOIN session_signals AS al ON al.id = agg.latest_album_id
            WHERE agg.score < 0.0
              AND (agg.unlikes > 0 OR agg.queue_removals > 0 OR agg.early_skips > 0)
            ORDER BY agg.score ASC, (agg.unlikes + agg.queue_removals + agg.early_skips) DESC, agg.last_seen_ms DESC, agg.video_id ASC, agg.provider ASC
            LIMIT ?3"
        } else {
            "WITH agg AS (
                SELECT
                    provider,
                    video_id,
                    SUM(CASE kind
                        WHEN 'liked' THEN 4.0
                        WHEN 'replayed' THEN 3.0
                        WHEN 'completed' THEN 2.0
                        WHEN 'skipped_mid' THEN -0.5
                        WHEN 'skipped_early' THEN -3.0
                        WHEN 'queue_removed' THEN -3.0
                        WHEN 'unliked' THEN -4.0
                        ELSE 0.0
                    END) AS score,
                    SUM(CASE WHEN kind = 'liked' THEN 1 ELSE 0 END) AS likes,
                    SUM(CASE WHEN kind = 'completed' THEN 1 ELSE 0 END) AS completions,
                    SUM(CASE WHEN kind = 'replayed' THEN 1 ELSE 0 END) AS replays,
                    SUM(CASE WHEN kind = 'skipped_early' THEN 1 ELSE 0 END) AS early_skips,
                    MAX(timestamp_ms) AS last_seen_ms,
                    MAX(id) AS latest_id,
                    MAX(CASE WHEN TRIM(title) != '' THEN id END) AS latest_title_id,
                    MAX(CASE WHEN TRIM(artist) != '' THEN id END) AS latest_artist_id,
                    MAX(CASE WHEN album IS NOT NULL AND TRIM(album) != '' THEN id END) AS latest_album_id
                FROM session_signals
                WHERE timestamp_ms >= ?1
                  AND (?2 IS NULL OR provider = ?2)
                  AND kind != 'queue_replaced'
                GROUP BY provider, video_id
            )
            SELECT
                agg.video_id,
                agg.provider,
                COALESCE(t.title, latest.title, '') AS title,
                COALESCE(a.artist, latest.artist, '') AS artist,
                al.album AS album,
                agg.score,
                agg.likes,
                agg.completions,
                agg.replays,
                agg.early_skips,
                agg.last_seen_ms
            FROM agg
            LEFT JOIN session_signals AS latest ON latest.id = agg.latest_id
            LEFT JOIN session_signals AS t ON t.id = agg.latest_title_id
            LEFT JOIN session_signals AS a ON a.id = agg.latest_artist_id
            LEFT JOIN session_signals AS al ON al.id = agg.latest_album_id
            WHERE agg.score > 0.0
            ORDER BY agg.score DESC, agg.last_seen_ms DESC, agg.video_id ASC, agg.provider ASC
            LIMIT ?3"
        };

        let mut stmt = match self.conn.prepare(sql) {
            Ok(stmt) => stmt,
            Err(err) => {
                eprintln!("session_signals: failed to prepare track scores query: {err}");
                return Vec::new();
            }
        };

        let mut out = Vec::new();
        if let Ok(rows) = stmt.query_map(
            params![u64_to_i64(window_cutoff_ms), provider_id, limit as i64],
            |row| {
                let video_id: String = row.get(0)?;
                let provider_raw: String = row.get(1)?;
                let title: String = row.get(2)?;
                let artist: String = row.get(3)?;
                let album: Option<String> = row.get(4)?;
                let score: f64 = row.get(5)?;
                let likes = i64_to_u64(row.get::<_, i64>(6)?);
                let completions = i64_to_u64(row.get::<_, i64>(7)?);
                let replays = i64_to_u64(row.get::<_, i64>(8)?);
                let early_skips = i64_to_u64(row.get::<_, i64>(9)?);
                let last_seen_ms = i64_to_u64(row.get::<_, i64>(10)?);

                Ok(TasteTrackScore {
                    video_id,
                    provider: MusicProvider::parse(&provider_raw)
                        .unwrap_or(MusicProvider::YouTubeMusic),
                    title,
                    artist,
                    album,
                    score,
                    likes,
                    completions,
                    replays,
                    early_skips,
                    last_seen_ms,
                })
            },
        ) {
            for row in rows.flatten() {
                out.push(row);
            }
        }
        out
    }

    fn query_artist_scores(
        &self,
        window_cutoff_ms: u64,
        provider_id: Option<&str>,
        limit: usize,
        vetoes: bool,
    ) -> Vec<TasteArtistScore> {
        let sql = if vetoes {
            "WITH agg AS (
                SELECT
                    LOWER(TRIM(artist)) AS artist_key,
                    SUM(CASE kind
                        WHEN 'liked' THEN 4.0
                        WHEN 'replayed' THEN 3.0
                        WHEN 'completed' THEN 2.0
                        WHEN 'skipped_mid' THEN -0.5
                        WHEN 'skipped_early' THEN -3.0
                        WHEN 'queue_removed' THEN -3.0
                        WHEN 'unliked' THEN -4.0
                        ELSE 0.0
                    END) AS score,
                    SUM(CASE WHEN kind = 'liked' THEN 1 ELSE 0 END) AS likes,
                    SUM(CASE WHEN kind = 'completed' THEN 1 ELSE 0 END) AS completions,
                    SUM(CASE WHEN kind = 'replayed' THEN 1 ELSE 0 END) AS replays,
                    SUM(CASE WHEN kind = 'skipped_early' THEN 1 ELSE 0 END) AS early_skips,
                    SUM(CASE WHEN kind = 'unliked' THEN 1 ELSE 0 END) AS unlikes,
                    SUM(CASE WHEN kind = 'queue_removed' THEN 1 ELSE 0 END) AS queue_removals,
                    COUNT(DISTINCT provider || char(31) || video_id) AS unique_tracks,
                    MAX(timestamp_ms) AS last_seen_ms,
                    MAX(id) AS latest_id
                FROM session_signals
                WHERE timestamp_ms >= ?1
                  AND (?2 IS NULL OR provider = ?2)
                  AND kind != 'queue_replaced'
                  AND TRIM(artist) != ''
                GROUP BY LOWER(TRIM(artist))
            )
            SELECT
                TRIM(latest.artist) AS artist,
                agg.score,
                agg.likes,
                agg.completions,
                agg.replays,
                agg.early_skips,
                agg.queue_removals,
                agg.unique_tracks,
                agg.last_seen_ms
            FROM agg
            JOIN session_signals AS latest ON latest.id = agg.latest_id
            WHERE agg.score < 0.0
              AND (agg.unlikes > 0 OR agg.queue_removals > 0 OR agg.early_skips > 0)
            ORDER BY agg.score ASC, (agg.unlikes + agg.queue_removals + agg.early_skips) DESC, agg.last_seen_ms DESC, agg.artist_key ASC
            LIMIT ?3"
        } else {
            "WITH agg AS (
                SELECT
                    LOWER(TRIM(artist)) AS artist_key,
                    SUM(CASE kind
                        WHEN 'liked' THEN 4.0
                        WHEN 'replayed' THEN 3.0
                        WHEN 'completed' THEN 2.0
                        WHEN 'skipped_mid' THEN -0.5
                        WHEN 'skipped_early' THEN -3.0
                        WHEN 'queue_removed' THEN -3.0
                        WHEN 'unliked' THEN -4.0
                        ELSE 0.0
                    END) AS score,
                    SUM(CASE WHEN kind = 'liked' THEN 1 ELSE 0 END) AS likes,
                    SUM(CASE WHEN kind = 'completed' THEN 1 ELSE 0 END) AS completions,
                    SUM(CASE WHEN kind = 'replayed' THEN 1 ELSE 0 END) AS replays,
                    SUM(CASE WHEN kind = 'skipped_early' THEN 1 ELSE 0 END) AS early_skips,
                    SUM(CASE WHEN kind = 'queue_removed' THEN 1 ELSE 0 END) AS queue_removals,
                    COUNT(DISTINCT provider || char(31) || video_id) AS unique_tracks,
                    MAX(timestamp_ms) AS last_seen_ms,
                    MAX(id) AS latest_id
                FROM session_signals
                WHERE timestamp_ms >= ?1
                  AND (?2 IS NULL OR provider = ?2)
                  AND kind != 'queue_replaced'
                  AND TRIM(artist) != ''
                GROUP BY LOWER(TRIM(artist))
            )
            SELECT
                TRIM(latest.artist) AS artist,
                agg.score,
                agg.likes,
                agg.completions,
                agg.replays,
                agg.early_skips,
                agg.queue_removals,
                agg.unique_tracks,
                agg.last_seen_ms
            FROM agg
            JOIN session_signals AS latest ON latest.id = agg.latest_id
            WHERE agg.score > 0.0
            ORDER BY agg.score DESC, agg.last_seen_ms DESC, agg.artist_key ASC
            LIMIT ?3"
        };

        let mut stmt = match self.conn.prepare(sql) {
            Ok(stmt) => stmt,
            Err(err) => {
                eprintln!("session_signals: failed to prepare artist scores query: {err}");
                return Vec::new();
            }
        };

        let mut out = Vec::new();
        if let Ok(rows) = stmt.query_map(
            params![u64_to_i64(window_cutoff_ms), provider_id, limit as i64],
            |row| {
                Ok(TasteArtistScore {
                    artist: row.get(0)?,
                    score: row.get(1)?,
                    likes: i64_to_u64(row.get::<_, i64>(2)?),
                    completions: i64_to_u64(row.get::<_, i64>(3)?),
                    replays: i64_to_u64(row.get::<_, i64>(4)?),
                    early_skips: i64_to_u64(row.get::<_, i64>(5)?),
                    queue_removals: i64_to_u64(row.get::<_, i64>(6)?),
                    unique_tracks: i64_to_u64(row.get::<_, i64>(7)?),
                    last_seen_ms: i64_to_u64(row.get::<_, i64>(8)?),
                })
            },
        ) {
            for row in rows.flatten() {
                out.push(row);
            }
        }
        out
    }

    fn query_recent_cooldown(
        &self,
        cooldown_cutoff_ms: u64,
        provider_id: Option<&str>,
    ) -> Vec<TasteCooldownTrack> {
        let mut stmt = match self.conn.prepare(
            "WITH recent AS (
                SELECT
                    id,
                    video_id,
                    provider,
                    title,
                    artist,
                    timestamp_ms,
                    kind,
                    ROW_NUMBER() OVER (
                        PARTITION BY provider, video_id
                        ORDER BY timestamp_ms DESC, id DESC
                    ) AS rn
                FROM session_signals
                WHERE timestamp_ms >= ?1
                  AND (?2 IS NULL OR provider = ?2)
                  AND kind IN ('completed', 'skipped_early', 'skipped_mid', 'replayed', 'liked')
            ),
            meta AS (
                SELECT
                    provider,
                    video_id,
                    MAX(CASE WHEN TRIM(title) != '' THEN id END) AS latest_title_id,
                    MAX(CASE WHEN TRIM(artist) != '' THEN id END) AS latest_artist_id
                FROM session_signals
                WHERE (?2 IS NULL OR provider = ?2)
                GROUP BY provider, video_id
            )
            SELECT
                r.video_id,
                r.provider,
                COALESCE(t.title, r.title, '') AS title,
                COALESCE(a.artist, r.artist, '') AS artist,
                r.timestamp_ms,
                r.kind
            FROM recent AS r
            LEFT JOIN meta AS m ON m.provider = r.provider AND m.video_id = r.video_id
            LEFT JOIN session_signals AS t ON t.id = m.latest_title_id
            LEFT JOIN session_signals AS a ON a.id = m.latest_artist_id
            WHERE r.rn = 1
            ORDER BY r.timestamp_ms DESC, r.id DESC
            LIMIT ?3",
        ) {
            Ok(stmt) => stmt,
            Err(err) => {
                eprintln!("session_signals: failed to prepare cooldown query: {err}");
                return Vec::new();
            }
        };

        let mut out = Vec::new();
        if let Ok(rows) = stmt.query_map(
            params![
                u64_to_i64(cooldown_cutoff_ms),
                provider_id,
                MAX_COOLDOWN_TRACKS as i64
            ],
            |row| {
                let video_id: String = row.get(0)?;
                let provider_raw: String = row.get(1)?;
                let title: String = row.get(2)?;
                let artist: String = row.get(3)?;
                let last_played_ms = i64_to_u64(row.get::<_, i64>(4)?);
                let kind_raw: String = row.get(5)?;
                let Ok(last_kind) = SessionSignalKind::parse(&kind_raw) else {
                    return Ok(None);
                };
                Ok(Some(TasteCooldownTrack {
                    video_id,
                    provider: MusicProvider::parse(&provider_raw)
                        .unwrap_or(MusicProvider::YouTubeMusic),
                    title,
                    artist,
                    last_played_ms,
                    last_kind,
                }))
            },
        ) {
            for row in rows.flatten().flatten() {
                out.push(row);
            }
        }
        out
    }

    fn query_time_of_day(
        &self,
        window_cutoff_ms: u64,
        provider_id: Option<&str>,
    ) -> TasteTimeOfDay {
        let mut tod = TasteTimeOfDay::default();

        match self.conn.prepare(
            "WITH bucketed AS (
                SELECT
                    CASE
                        WHEN local_hour BETWEEN 5 AND 11 THEN 'morning'
                        WHEN local_hour BETWEEN 12 AND 16 THEN 'afternoon'
                        WHEN local_hour BETWEEN 17 AND 21 THEN 'evening'
                        ELSE 'late_night'
                    END AS bucket
                FROM session_signals
                WHERE timestamp_ms >= ?1
                  AND (?2 IS NULL OR provider = ?2)
                  AND kind IN ('liked', 'completed', 'replayed')
            )
            SELECT bucket, COUNT(*)
            FROM bucketed
            GROUP BY bucket",
        ) {
            Ok(mut stmt) => match stmt.query_map(
                params![u64_to_i64(window_cutoff_ms), provider_id],
                |row| Ok((row.get::<_, String>(0)?, i64_to_u64(row.get::<_, i64>(1)?))),
            ) {
                Ok(rows) => {
                    for (bucket, count) in rows.flatten() {
                        match bucket.as_str() {
                            "morning" => tod.morning.positive_signals = count,
                            "afternoon" => tod.afternoon.positive_signals = count,
                            "evening" => tod.evening.positive_signals = count,
                            "late_night" => tod.late_night.positive_signals = count,
                            _ => {}
                        }
                    }
                }
                Err(err) => {
                    eprintln!("session_signals: failed to query time-of-day counts: {err}");
                }
            },
            Err(err) => {
                eprintln!("session_signals: failed to prepare time-of-day counts query: {err}");
            }
        }

        match self.conn.prepare(
            "WITH bucketed AS (
                SELECT
                    id,
                    timestamp_ms,
                    artist,
                    LOWER(TRIM(artist)) AS artist_key,
                    CASE
                        WHEN local_hour BETWEEN 5 AND 11 THEN 'morning'
                        WHEN local_hour BETWEEN 12 AND 16 THEN 'afternoon'
                        WHEN local_hour BETWEEN 17 AND 21 THEN 'evening'
                        ELSE 'late_night'
                    END AS bucket
                FROM session_signals
                WHERE timestamp_ms >= ?1
                  AND (?2 IS NULL OR provider = ?2)
                  AND kind IN ('liked', 'completed', 'replayed')
                  AND TRIM(artist) != ''
            ),
            grouped AS (
                SELECT
                    bucket,
                    artist_key,
                    COUNT(*) AS cnt,
                    MAX(timestamp_ms) AS max_ts,
                    MAX(id) AS latest_id
                FROM bucketed
                GROUP BY bucket, artist_key
            ),
            named AS (
                SELECT
                    g.bucket,
                    TRIM(s.artist) AS artist,
                    g.cnt,
                    ROW_NUMBER() OVER (
                        PARTITION BY g.bucket
                        ORDER BY g.cnt DESC, g.max_ts DESC, g.artist_key ASC
                    ) AS rn
                FROM grouped AS g
                JOIN session_signals AS s ON s.id = g.latest_id
            )
            SELECT bucket, artist, cnt
            FROM named
            WHERE rn <= 5
            ORDER BY bucket ASC, rn ASC",
        ) {
            Ok(mut stmt) => match stmt.query_map(
                params![u64_to_i64(window_cutoff_ms), provider_id],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        i64_to_u64(row.get::<_, i64>(2)?),
                    ))
                },
            ) {
                Ok(rows) => {
                    for (bucket, artist, count) in rows.flatten() {
                        let entry = TimeOfDayArtistCount { artist, count };
                        match bucket.as_str() {
                            "morning" => tod.morning.top_artists.push(entry),
                            "afternoon" => tod.afternoon.top_artists.push(entry),
                            "evening" => tod.evening.top_artists.push(entry),
                            "late_night" => tod.late_night.top_artists.push(entry),
                            _ => {}
                        }
                    }
                }
                Err(err) => {
                    eprintln!("session_signals: failed to query time-of-day artists: {err}");
                }
            },
            Err(err) => {
                eprintln!("session_signals: failed to prepare time-of-day artists query: {err}");
            }
        }

        tod
    }

    fn query_mcp_feedback(
        &self,
        window_cutoff_ms: u64,
        provider_id: Option<&str>,
    ) -> TasteMcpFeedback {
        let result = self.conn.query_row(
            "SELECT
                COUNT(*),
                COALESCE(SUM(CASE WHEN kind IN ('liked', 'completed', 'replayed') THEN 1 ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN kind IN ('skipped_early', 'queue_removed') THEN 1 ELSE 0 END), 0)
             FROM session_signals
             WHERE timestamp_ms >= ?1
               AND (?2 IS NULL OR provider = ?2)
               AND queued_by = 'mcp'
               AND kind != 'queue_replaced'",
            params![u64_to_i64(window_cutoff_ms), provider_id],
            |row| {
                Ok((
                    i64_to_u64(row.get::<_, i64>(0)?),
                    i64_to_u64(row.get::<_, i64>(1)?),
                    i64_to_u64(row.get::<_, i64>(2)?),
                ))
            },
        );

        match result {
            Ok((total_signals, accepted_count, rejected_count)) => {
                let decided = accepted_count.saturating_add(rejected_count);
                let acceptance_rate = if decided > 0 {
                    Some(accepted_count as f64 / decided as f64)
                } else {
                    None
                };
                TasteMcpFeedback {
                    total_signals,
                    accepted_count,
                    rejected_count,
                    acceptance_rate,
                }
            }
            Err(err) => {
                eprintln!("session_signals: failed to query mcp feedback: {err}");
                TasteMcpFeedback {
                    total_signals: 0,
                    accepted_count: 0,
                    rejected_count: 0,
                    acceptance_rate: None,
                }
            }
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

    fn custom_track(
        provider: MusicProvider,
        id: &str,
        title: &str,
        artist: &str,
        album: Option<&str>,
    ) -> Track {
        Track {
            provider,
            video_id: id.to_string(),
            title: title.to_string(),
            artist: artist.to_string(),
            artist_browse_id: None,
            album: album.map(str::to_string),
            album_browse_id: None,
            duration_text: None,
            duration_secs: Some(200.0),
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

    fn assert_f64_approx(actual: f64, expected: f64) {
        assert!(
            (actual - expected).abs() < 1e-9,
            "expected {expected}, got {actual}"
        );
    }

    fn unique_temp_db_dir(label: &str) -> PathBuf {
        static TEST_DIR_SEQ: AtomicU64 = AtomicU64::new(0);
        let seq = TEST_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!(
            "muzak-signals-test-{label}-{}-{seq}",
            std::process::id()
        ))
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
            (SessionSignalKind::QueueReplaced, "queue_replaced"),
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
            "Unknown session signal kind 'disliked'. Expected one of: liked, unliked, completed, skipped_early, skipped_mid, replayed, queue_removed, queue_replaced."
        );
    }

    #[test]
    fn queue_source_and_scope_parse_and_as_str_roundtrip() {
        for (source, expected) in [
            (QueueSource::User, "user"),
            (QueueSource::Mcp, "mcp"),
            (QueueSource::Radio, "radio"),
        ] {
            assert_eq!(source.as_str(), expected);
            assert_eq!(QueueSource::parse(expected), Some(source));
        }
        assert_eq!(QueueSource::parse("  MCP \n"), Some(QueueSource::Mcp));
        assert_eq!(QueueSource::parse("\tRadio "), Some(QueueSource::Radio));
        assert_eq!(QueueSource::parse("USER"), Some(QueueSource::User));
        assert_eq!(QueueSource::parse("autoplay"), None);
        assert_eq!(QueueSource::parse(""), None);

        for (scope, expected) in [
            (SessionSignalsScope::Session, "session"),
            (SessionSignalsScope::All, "all"),
        ] {
            assert_eq!(scope.as_str(), expected);
            assert_eq!(SessionSignalsScope::parse(expected), Ok(scope));
        }
        assert_eq!(SessionSignalsScope::default(), SessionSignalsScope::Session);
        assert_eq!(
            SessionSignalsScope::parse("  ALL\t"),
            Ok(SessionSignalsScope::All)
        );
        assert_eq!(
            SessionSignalsScope::parse(" Session "),
            Ok(SessionSignalsScope::Session)
        );
        let err = SessionSignalsScope::parse("recent").expect_err("unknown scope should fail");
        assert_eq!(
            err,
            "Unknown scope 'recent'. Expected one of: session, all."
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
        assert_eq!(
            classify_track_departure(20.0, Some(200.0), false, false),
            Some(SessionSignalKind::SkippedEarly)
        );
        assert_eq!(
            classify_track_departure(29.0, Some(95.0), false, false),
            Some(SessionSignalKind::SkippedEarly)
        );
        assert_eq!(
            classify_track_departure(25.0, Some(100.0), false, false),
            Some(SessionSignalKind::SkippedEarly)
        );
        assert_eq!(
            classify_track_departure(1.0, Some(200.0), false, false),
            None
        );
        assert_eq!(
            classify_track_departure(0.0, Some(200.0), false, false),
            None
        );
        assert_eq!(
            classify_track_departure(0.5, Some(200.0), false, true),
            Some(SessionSignalKind::SkippedEarly)
        );
    }

    #[test]
    fn classify_mid_skips() {
        assert_eq!(
            classify_track_departure(100.0, Some(200.0), false, true),
            Some(SessionSignalKind::SkippedMid)
        );
        assert_eq!(
            classify_track_departure(35.0, Some(100.0), false, false),
            Some(SessionSignalKind::SkippedMid)
        );
        assert_eq!(
            classify_track_departure(25.0, Some(60.0), false, false),
            Some(SessionSignalKind::SkippedMid)
        );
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
        assert_eq!(snap.scope, SessionSignalsScope::Session);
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
            Some(QueueSource::User),
        );
        let id2 = log.record_at(
            1002,
            SessionSignalKind::Unliked,
            sample_track("t2", Some(200.0)),
            Some(300.0),
            Some(200.0),
            Some(String::from("user_unlike")),
            Some(QueueSource::Mcp),
        );
        let id3 = log.record_at(
            1003,
            SessionSignalKind::Completed,
            sample_track("t3", Some(180.0)),
            Some(180.0),
            Some(180.0),
            None::<&str>,
            Some(QueueSource::Radio),
        );
        let id4 = log.record_at(
            1004,
            SessionSignalKind::SkippedEarly,
            sample_track("t4", Some(200.0)),
            Some(-5.0),
            Some(200.0),
            Some("next_track"),
            None,
        );
        let id5 = log.record_at(
            1005,
            SessionSignalKind::SkippedMid,
            sample_track("t5", Some(200.0)),
            Some(90.0),
            Some(0.0),
            Some("next_track"),
            None,
        );
        let id6 = log.record_at(
            1006,
            SessionSignalKind::Replayed,
            sample_track("t6", Some(200.0)),
            Some(f64::NAN),
            Some(200.0),
            Some("seek_back"),
            None,
        );
        let id7 = log.record_at(
            1007,
            SessionSignalKind::QueueRemoved,
            sample_track("t7", None),
            None,
            Some(f64::INFINITY),
            Some("remove_from_queue"),
            Some(QueueSource::Mcp),
        );

        assert_eq!([id1, id2, id3, id4, id5, id6, id7], [1, 2, 3, 4, 5, 6, 7]);
        assert_eq!(log.last_id(), 7);

        let snap = log.query(None, None, None);
        assert_eq!(snap.scope, SessionSignalsScope::Session);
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
                queue_replaced_count: 0,
            }
        );

        assert_opt_f64_approx(snap.signals[0].completion_ratio, 0.25);
        assert_eq!(snap.signals[0].reason.as_deref(), Some("user_like"));
        assert_eq!(snap.signals[0].queued_by, Some(QueueSource::User));
        assert_opt_f64_approx(snap.signals[1].completion_ratio, 1.0);
        assert_eq!(snap.signals[1].queued_by, Some(QueueSource::Mcp));
        assert_opt_f64_approx(snap.signals[2].completion_ratio, 1.0);
        assert_eq!(snap.signals[2].queued_by, Some(QueueSource::Radio));
        assert!(snap.signals[3].played_secs.is_none());
        assert!(snap.signals[3].completion_ratio.is_none());
        assert_eq!(snap.signals[3].queued_by, None);
        assert!(snap.signals[4].duration_secs.is_none());
        assert!(snap.signals[4].completion_ratio.is_none());
        assert!(snap.signals[5].played_secs.is_none());
        assert!(snap.signals[5].completion_ratio.is_none());
        assert!(snap.signals[6].duration_secs.is_none());
        assert!(snap.signals[6].completion_ratio.is_none());
        assert_eq!(snap.signals[6].queued_by, Some(QueueSource::Mcp));
    }

    #[test]
    fn query_caps_to_max_session_signals_while_preserving_cumulative_summary() {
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
                None,
            );
            assert_eq!(id, i);
        }

        assert_eq!(log.last_id(), 250);

        let snap = log.query(None, Some(MAX_SESSION_SIGNALS), None);
        assert_eq!(snap.cursor, 250);
        assert_eq!(snap.returned_count, MAX_SESSION_SIGNALS);
        assert!(snap.truncated);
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
                None,
            );
        }

        let empty_filtered = log.query(None, None, Some(&[SessionSignalKind::QueueRemoved]));
        assert_eq!(empty_filtered.cursor, 10);
        assert_eq!(empty_filtered.returned_count, 0);
        assert!(!empty_filtered.truncated);
        assert!(empty_filtered.signals.is_empty());

        let liked_recent = log.query(Some(1), Some(2), Some(&[SessionSignalKind::Liked]));
        assert_eq!(liked_recent.cursor, 10);
        assert_eq!(liked_recent.returned_count, 2);
        assert!(liked_recent.truncated);
        let ids: Vec<u64> = liked_recent.signals.iter().map(|s| s.id).collect();
        assert_eq!(ids, vec![6, 8]);

        let clamped_min = log.query(None, Some(0), None);
        assert_eq!(clamped_min.cursor, 10);
        assert_eq!(clamped_min.returned_count, 1);
        assert!(clamped_min.truncated);
        assert_eq!(clamped_min.signals[0].id, 10);

        let empty_kinds_slice = log.query(Some(8), Some(500), Some(&[]));
        assert_eq!(empty_kinds_slice.cursor, 10);
        assert_eq!(empty_kinds_slice.returned_count, 2);
        assert!(!empty_kinds_slice.truncated);
        let ids: Vec<u64> = empty_kinds_slice.signals.iter().map(|s| s.id).collect();
        assert_eq!(ids, vec![9, 10]);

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
            None,
        );
        assert_eq!(next_id, 1);
    }

    #[test]
    fn sqlite_persistence_across_reopen_scopes_filters_and_queued_by() {
        let dir = unique_temp_db_dir("persist");
        let db_path = dir.join("signals.db");

        {
            let mut log_a = SessionSignalsLog::open_path_with_started_at(&db_path, 10_000)
                .expect("open instance A");
            let id1 = log_a.record_at(
                10_100,
                SessionSignalKind::Completed,
                custom_track(
                    MusicProvider::YouTubeMusic,
                    "yt-1",
                    "First Song",
                    "Artist One",
                    Some("Album One"),
                ),
                Some(195.0),
                Some(200.0),
                Some("ended"),
                Some(QueueSource::User),
            );
            let id2 = log_a.record_at(
                10_200,
                SessionSignalKind::Liked,
                custom_track(
                    MusicProvider::Spotify,
                    "sp-1",
                    "Second Song",
                    "Artist Two",
                    Some("Album Two"),
                ),
                Some(80.0),
                Some(200.0),
                Some("mcp_pick"),
                Some(QueueSource::Mcp),
            );
            assert_eq!((id1, id2), (1, 2));
        }

        let mut log_b = SessionSignalsLog::open_path_with_started_at(&db_path, 20_000)
            .expect("open instance B");

        assert_eq!(log_b.last_id(), 0);
        let b_session_before =
            log_b.query_with_options(SessionSignalsScope::Session, None, None, None, None);
        assert_eq!(b_session_before.scope, SessionSignalsScope::Session);
        assert_eq!(b_session_before.cursor, 0);
        assert_eq!(b_session_before.returned_count, 0);
        assert_eq!(b_session_before.summary, SessionSignalsSummary::default());

        let b_all_before =
            log_b.query_with_options(SessionSignalsScope::All, None, None, None, None);
        assert_eq!(b_all_before.scope, SessionSignalsScope::All);
        assert_eq!(b_all_before.cursor, 2);
        assert_eq!(b_all_before.returned_count, 2);
        assert_eq!(b_all_before.summary.completed_count, 1);
        assert_eq!(b_all_before.summary.liked_count, 1);
        assert_eq!(b_all_before.signals[0].queued_by, Some(QueueSource::User));
        assert_eq!(
            b_all_before.signals[0].track.provider,
            MusicProvider::YouTubeMusic
        );
        assert_eq!(b_all_before.signals[1].queued_by, Some(QueueSource::Mcp));
        assert_eq!(
            b_all_before.signals[1].track.provider,
            MusicProvider::Spotify
        );

        let id3 = log_b.record_at(
            20_300,
            SessionSignalKind::Replayed,
            custom_track(
                MusicProvider::YouTubeMusic,
                "yt-2",
                "Third Song",
                "Artist Three",
                None,
            ),
            Some(40.0),
            Some(200.0),
            Some("seek_back"),
            Some(QueueSource::Radio),
        );
        assert_eq!(id3, 3);
        assert_eq!(log_b.last_id(), 3);

        let b_session =
            log_b.query_with_options(SessionSignalsScope::Session, None, None, None, None);
        assert_eq!(b_session.cursor, 3);
        assert_eq!(b_session.returned_count, 1);
        assert_eq!(b_session.signals[0].id, 3);
        assert_eq!(b_session.signals[0].queued_by, Some(QueueSource::Radio));
        assert_eq!(b_session.summary.replayed_count, 1);
        assert_eq!(b_session.summary.completed_count, 0);

        let all_since_id =
            log_b.query_with_options(SessionSignalsScope::All, Some(1), None, None, None);
        assert_eq!(all_since_id.cursor, 3);
        assert_eq!(
            all_since_id.signals.iter().map(|s| s.id).collect::<Vec<_>>(),
            vec![2, 3]
        );

        let all_since_ms =
            log_b.query_with_options(SessionSignalsScope::All, None, Some(10_200), None, None);
        assert_eq!(
            all_since_ms.signals.iter().map(|s| s.id).collect::<Vec<_>>(),
            vec![2, 3]
        );

        let session_since_ms = log_b.query_with_options(
            SessionSignalsScope::Session,
            None,
            Some(20_301),
            None,
            None,
        );
        assert_eq!(session_since_ms.cursor, 3);
        assert_eq!(session_since_ms.returned_count, 0);

        // Clearing a disk-backed log rotates session_id without deleting persisted rows.
        log_b.clear();
        assert_eq!(log_b.last_id(), 0);
        let all_after_clear =
            log_b.query_with_options(SessionSignalsScope::All, None, None, None, None);
        assert_eq!(all_after_clear.cursor, 3);
        assert_eq!(all_after_clear.returned_count, 3);

        drop(log_b);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn taste_profile_scoring_vetoes_cooldown_time_of_day_mcp_and_provider_filter() {
        const HOUR_MS: u64 = 3_600_000;
        const DAY_MS: u64 = 86_400_000;
        let now_ms: u64 = 1_750_000_000_000;

        let mut log = SessionSignalsLog::with_started_at(now_ms - 40 * DAY_MS);

        // Expired signal outside the 30-day window (must be excluded from profile).
        log.record_at_with_local_hour(
            now_ms - 31 * DAY_MS,
            Some(9),
            SessionSignalKind::Liked,
            custom_track(
                MusicProvider::YouTubeMusic,
                "old-1",
                "Ancient Track",
                "Ancient Artist",
                Some("Old Album"),
            ),
            Some(100.0),
            Some(200.0),
            None::<&str>,
            Some(QueueSource::Mcp),
        );

        // YT Music track "yt-fav": Liked (+4) + Replayed (+3) + Completed (+2) = +9.0
        // Test latest non-empty title/artist and album retention across signals.
        log.record_at_with_local_hour(
            now_ms - 5 * DAY_MS,
            Some(8), // morning
            SessionSignalKind::Completed,
            custom_track(
                MusicProvider::YouTubeMusic,
                "yt-fav",
                "Fav Old Title",
                "Daft Punk",
                Some("Discovery"),
            ),
            Some(195.0),
            Some(200.0),
            None::<&str>,
            Some(QueueSource::Mcp),
        );
        log.record_at_with_local_hour(
            now_ms - 10 * HOUR_MS,
            Some(14), // afternoon
            SessionSignalKind::Replayed,
            custom_track(
                MusicProvider::YouTubeMusic,
                "yt-fav",
                "Fav New Title",
                "  daft punk  ",
                None,
            ),
            Some(50.0),
            Some(200.0),
            None::<&str>,
            Some(QueueSource::Mcp),
        );
        log.record_at_with_local_hour(
            now_ms - 2 * HOUR_MS,
            Some(19), // evening
            SessionSignalKind::Liked,
            custom_track(
                MusicProvider::YouTubeMusic,
                "yt-fav",
                "",
                "Daft Punk",
                None,
            ),
            Some(120.0),
            Some(200.0),
            None::<&str>,
            Some(QueueSource::User),
        );

        // Second unique track by same artist (case-insensitive): Completed (+2.0) -> artist total +11.0, unique_tracks = 2.
        log.record_at_with_local_hour(
            now_ms - 3 * DAY_MS,
            Some(23), // late_night
            SessionSignalKind::Completed,
            custom_track(
                MusicProvider::YouTubeMusic,
                "yt-fav-2",
                "Second Hit",
                "DAFT PUNK",
                Some("Homework"),
            ),
            Some(190.0),
            Some(200.0),
            None::<&str>,
            Some(QueueSource::Radio),
        );

        // Neutral track (Replayed +3.0, SkippedEarly -3.0 => 0.0): excluded from both top_tracks and hard_vetoes.
        log.record_at_with_local_hour(
            now_ms - 4 * DAY_MS,
            Some(1), // late_night
            SessionSignalKind::Replayed,
            custom_track(
                MusicProvider::YouTubeMusic,
                "yt-neutral",
                "Neutral Song",
                "Neutral Artist",
                None,
            ),
            Some(30.0),
            Some(200.0),
            None::<&str>,
            None,
        );
        log.record_at_with_local_hour(
            now_ms - 4 * DAY_MS + 1000,
            Some(1),
            SessionSignalKind::SkippedEarly,
            custom_track(
                MusicProvider::YouTubeMusic,
                "yt-neutral",
                "Neutral Song",
                "Neutral Artist",
                None,
            ),
            Some(10.0),
            Some(200.0),
            None::<&str>,
            None,
        );

        // Hard veto track 1: Unliked (-4.0) + SkippedEarly (-3.0) + QueueRemoved (-3.0) = -10.0
        log.record_at_with_local_hour(
            now_ms - 20 * HOUR_MS,
            Some(10),
            SessionSignalKind::SkippedEarly,
            custom_track(
                MusicProvider::YouTubeMusic,
                "yt-veto-1",
                "Veto One",
                "Veto Artist A",
                None,
            ),
            Some(5.0),
            Some(200.0),
            None::<&str>,
            Some(QueueSource::Mcp),
        );
        log.record_at_with_local_hour(
            now_ms - 19 * HOUR_MS,
            Some(11),
            SessionSignalKind::Unliked,
            custom_track(
                MusicProvider::YouTubeMusic,
                "yt-veto-1",
                "Veto One",
                "Veto Artist A",
                None,
            ),
            None,
            Some(200.0),
            None::<&str>,
            None,
        );
        log.record_at_with_local_hour(
            now_ms - 18 * HOUR_MS,
            Some(12),
            SessionSignalKind::QueueRemoved,
            custom_track(
                MusicProvider::YouTubeMusic,
                "yt-veto-1",
                "Veto One",
                "Veto Artist A",
                None,
            ),
            None,
            Some(200.0),
            None::<&str>,
            Some(QueueSource::Mcp),
        );

        // Hard veto track 2 (Spotify): SkippedMid (-0.5) + SkippedEarly (-3.0) = -3.5
        log.record_at_with_local_hour(
            now_ms - 6 * HOUR_MS,
            Some(15),
            SessionSignalKind::SkippedMid,
            custom_track(
                MusicProvider::Spotify,
                "sp-veto",
                "Spotify Mid",
                "Spotify Veto Artist",
                None,
            ),
            Some(90.0),
            Some(200.0),
            None::<&str>,
            Some(QueueSource::Mcp),
        );
        log.record_at_with_local_hour(
            now_ms - 5 * HOUR_MS,
            Some(16),
            SessionSignalKind::SkippedEarly,
            custom_track(
                MusicProvider::Spotify,
                "sp-veto",
                "Spotify Mid",
                "Spotify Veto Artist",
                None,
            ),
            Some(12.0),
            Some(200.0),
            None::<&str>,
            Some(QueueSource::User),
        );

        // Positive Spotify track: Liked (+4.0)
        log.record_at_with_local_hour(
            now_ms - HOUR_MS,
            Some(6), // morning
            SessionSignalKind::Liked,
            custom_track(
                MusicProvider::Spotify,
                "sp-fav",
                "Spotify Hit",
                "Spotify Hero",
                Some("Hero LP"),
            ),
            Some(180.0),
            Some(200.0),
            None::<&str>,
            Some(QueueSource::Mcp),
        );

        // Add 5 more distinct morning artists so morning has 7 distinct artists (tests top-5 cap).
        for (i, name) in [
            "Morning Artist B",
            "Morning Artist C",
            "Morning Artist D",
            "Morning Artist E",
            "Morning Artist F",
        ]
        .into_iter()
        .enumerate()
        {
            log.record_at_with_local_hour(
                now_ms - (7 + i as u64) * DAY_MS,
                Some(7), // morning
                SessionSignalKind::Completed,
                custom_track(
                    MusicProvider::YouTubeMusic,
                    &format!("yt-m-{i}"),
                    &format!("Morning Song {i}"),
                    name,
                    None,
                ),
                Some(190.0),
                Some(200.0),
                None::<&str>,
                None,
            );
        }

        // Full profile across all providers
        let profile = log.taste_profile_at(now_ms, 30, 48, 20, None);
        assert_eq!(profile.window_days, 30);
        assert_eq!(profile.cooldown_hours, 48);
        assert_eq!(profile.total_signals, 17);
        assert_eq!(profile.summary.liked_count, 2);
        assert_eq!(profile.summary.unliked_count, 1);
        assert_eq!(profile.summary.completed_count, 7);
        assert_eq!(profile.summary.replayed_count, 2);
        assert_eq!(profile.summary.skipped_early_count, 3);
        assert_eq!(profile.summary.skipped_mid_count, 1);
        assert_eq!(profile.summary.queue_removed_count, 1);

        // Top tracks: yt-fav (+9.0) first, sp-fav (+4.0) second; yt-neutral excluded.
        assert_eq!(profile.top_tracks[0].video_id, "yt-fav");
        assert_eq!(profile.top_tracks[0].title, "Fav New Title");
        assert_eq!(profile.top_tracks[0].artist, "Daft Punk");
        assert_eq!(profile.top_tracks[0].album.as_deref(), Some("Discovery"));
        assert_f64_approx(profile.top_tracks[0].score, 9.0);
        assert_eq!(profile.top_tracks[0].likes, 1);
        assert_eq!(profile.top_tracks[0].completions, 1);
        assert_eq!(profile.top_tracks[0].replays, 1);
        assert_eq!(profile.top_tracks[0].early_skips, 0);

        assert_eq!(profile.top_tracks[1].video_id, "sp-fav");
        assert_eq!(profile.top_tracks[1].provider, MusicProvider::Spotify);
        assert_f64_approx(profile.top_tracks[1].score, 4.0);
        assert!(
            !profile
                .top_tracks
                .iter()
                .any(|t| t.video_id == "yt-neutral")
        );

        // Top artists: DAFT PUNK merged case-insensitively with latest display name & unique_tracks = 2.
        assert_eq!(profile.top_artists[0].artist, "DAFT PUNK");
        assert_f64_approx(profile.top_artists[0].score, 11.0);
        assert_eq!(profile.top_artists[0].unique_tracks, 2);
        assert_eq!(profile.top_artists[0].likes, 1);
        assert_eq!(profile.top_artists[0].completions, 2);
        assert_eq!(profile.top_artists[0].replays, 1);

        // Hard vetoes sorted most-negative first
        assert_eq!(profile.hard_vetoes.tracks.len(), 2);
        assert_eq!(profile.hard_vetoes.tracks[0].video_id, "yt-veto-1");
        assert_f64_approx(profile.hard_vetoes.tracks[0].score, -10.0);
        assert_eq!(profile.hard_vetoes.tracks[1].video_id, "sp-veto");
        assert_f64_approx(profile.hard_vetoes.tracks[1].score, -3.5);

        assert_eq!(profile.hard_vetoes.artists.len(), 2);
        assert_eq!(profile.hard_vetoes.artists[0].artist, "Veto Artist A");
        assert_f64_approx(profile.hard_vetoes.artists[0].score, -10.0);
        assert_eq!(profile.hard_vetoes.artists[0].queue_removals, 1);
        assert_eq!(profile.hard_vetoes.artists[1].artist, "Spotify Veto Artist");
        assert_f64_approx(profile.hard_vetoes.artists[1].score, -3.5);

        // Recent cooldown (48h): sp-fav (-1h, Liked), yt-fav (-2h, Liked deduped), sp-veto (-5h, SkippedEarly deduped), yt-veto-1 (-20h, SkippedEarly; unliked/queue_removed ignored).
        assert_eq!(profile.recent_cooldown.len(), 4);
        assert_eq!(profile.recent_cooldown[0].video_id, "sp-fav");
        assert_eq!(profile.recent_cooldown[0].last_kind, SessionSignalKind::Liked);
        assert_eq!(profile.recent_cooldown[1].video_id, "yt-fav");
        assert_eq!(profile.recent_cooldown[1].title, "Fav New Title");
        assert_eq!(profile.recent_cooldown[1].artist, "Daft Punk");
        assert_eq!(profile.recent_cooldown[1].last_kind, SessionSignalKind::Liked);
        assert_eq!(profile.recent_cooldown[2].video_id, "sp-veto");
        assert_eq!(
            profile.recent_cooldown[2].last_kind,
            SessionSignalKind::SkippedEarly
        );
        assert_eq!(profile.recent_cooldown[3].video_id, "yt-veto-1");
        assert_eq!(
            profile.recent_cooldown[3].last_kind,
            SessionSignalKind::SkippedEarly
        );
        assert_eq!(
            profile.recent_cooldown[3].last_played_ms,
            now_ms - 20 * HOUR_MS
        );

        // Time of day buckets (positive signals only)
        assert_eq!(profile.time_of_day.morning.positive_signals, 7);
        assert_eq!(profile.time_of_day.morning.top_artists.len(), 5);
        assert_eq!(profile.time_of_day.afternoon.positive_signals, 1);
        assert_eq!(profile.time_of_day.afternoon.top_artists.len(), 1);
        assert_eq!(profile.time_of_day.afternoon.top_artists[0].artist, "daft punk");
        assert_eq!(profile.time_of_day.evening.positive_signals, 1);
        assert_eq!(profile.time_of_day.late_night.positive_signals, 2);

        // MCP feedback across all providers in window:
        // total=6 (yt-fav Completed, yt-fav Replayed, yt-veto-1 SkippedEarly, yt-veto-1 QueueRemoved, sp-veto SkippedMid, sp-fav Liked)
        // accepted=3 (Completed, Replayed, Liked), rejected=2 (SkippedEarly, QueueRemoved) -> 3 / 5 = 0.6
        assert_eq!(profile.mcp_feedback.total_signals, 6);
        assert_eq!(profile.mcp_feedback.accepted_count, 3);
        assert_eq!(profile.mcp_feedback.rejected_count, 2);
        assert_opt_f64_approx(profile.mcp_feedback.acceptance_rate, 0.6);

        // Provider filter: Spotify only
        let sp_profile = log.taste_profile_at(now_ms, 30, 48, 20, Some(MusicProvider::Spotify));
        assert_eq!(sp_profile.total_signals, 3);
        assert_eq!(sp_profile.top_tracks.len(), 1);
        assert_eq!(sp_profile.top_tracks[0].video_id, "sp-fav");
        assert_eq!(sp_profile.hard_vetoes.tracks.len(), 1);
        assert_eq!(sp_profile.hard_vetoes.tracks[0].video_id, "sp-veto");
        assert_eq!(sp_profile.recent_cooldown.len(), 2);
        assert_eq!(sp_profile.time_of_day.morning.positive_signals, 1);
        assert_eq!(sp_profile.time_of_day.afternoon.positive_signals, 0);
        // Spotify MCP signals: sp-fav Liked (accepted) + sp-veto SkippedMid (neither) => accepted=1, rejected=0 => 1.0
        assert_eq!(sp_profile.mcp_feedback.total_signals, 2);
        assert_eq!(sp_profile.mcp_feedback.accepted_count, 1);
        assert_eq!(sp_profile.mcp_feedback.rejected_count, 0);
        assert_opt_f64_approx(sp_profile.mcp_feedback.acceptance_rate, 1.0);

        // Provider filter: YouTubeMusic only
        let yt_profile =
            log.taste_profile_at(now_ms, 30, 48, 20, Some(MusicProvider::YouTubeMusic));
        assert_eq!(yt_profile.total_signals, 14);
        assert!(
            yt_profile
                .top_tracks
                .iter()
                .all(|t| t.provider == MusicProvider::YouTubeMusic)
        );
        assert!(
            yt_profile
                .recent_cooldown
                .iter()
                .all(|t| t.provider == MusicProvider::YouTubeMusic)
        );

        // Verify acceptance_rate is None when only undecided MCP signals exist.
        let mut empty_mcp = SessionSignalsLog::with_started_at(now_ms - DAY_MS);
        empty_mcp.record_at_with_local_hour(
            now_ms - HOUR_MS,
            Some(12),
            SessionSignalKind::SkippedMid,
            custom_track(MusicProvider::YouTubeMusic, "mid-1", "Mid", "Artist", None),
            Some(90.0),
            Some(200.0),
            None::<&str>,
            Some(QueueSource::Mcp),
        );
        let mid_profile = empty_mcp.taste_profile_at(now_ms, 30, 48, 20, None);
        assert_eq!(mid_profile.mcp_feedback.total_signals, 1);
        assert_eq!(mid_profile.mcp_feedback.accepted_count, 0);
        assert_eq!(mid_profile.mcp_feedback.rejected_count, 0);
        assert_eq!(mid_profile.mcp_feedback.acceptance_rate, None);
        assert!(mid_profile.hard_vetoes.tracks.is_empty());
        assert!(mid_profile.hard_vetoes.artists.is_empty());
    }

    #[test]
    fn queue_origin_labels_roundtrip_and_map_to_coarse_sources() {
        let cases = [
            (QueueOrigin::User, "user", QueueSource::User),
            (QueueOrigin::Liked, "liked", QueueSource::User),
            (QueueOrigin::History, "history", QueueSource::User),
            (QueueOrigin::Playlist, "playlist", QueueSource::User),
            (QueueOrigin::Album, "album", QueueSource::User),
            (QueueOrigin::Artist, "artist", QueueSource::User),
            (QueueOrigin::Search, "search", QueueSource::User),
            (QueueOrigin::Home, "home", QueueSource::User),
            (QueueOrigin::Clipboard, "clipboard", QueueSource::User),
            (QueueOrigin::Radio, "radio", QueueSource::Radio),
            (QueueOrigin::Agent(None), "agent", QueueSource::Mcp),
            (
                QueueOrigin::Agent(Some("DJ Night".to_string())),
                "agent:DJ Night",
                QueueSource::Mcp,
            ),
        ];
        for (origin, label, source) in cases {
            assert_eq!(origin.label(), label);
            assert_eq!(QueueOrigin::parse(label), Some(origin.clone()));
            assert_eq!(origin.source(), source);
        }
        assert_eq!(QueueOrigin::parse("mcp"), Some(QueueOrigin::Agent(None)));
        assert_eq!(QueueOrigin::parse("Agent:"), Some(QueueOrigin::Agent(None)));
        assert_eq!(QueueOrigin::parse("autoplay"), None);
        assert_eq!(QueueOrigin::agent(Some("   ")), QueueOrigin::Agent(None));
        assert_eq!(
            QueueOrigin::agent(Some(" dj\u{7}\n ")),
            QueueOrigin::Agent(Some("dj".to_string()))
        );
        let long = "x".repeat(200);
        match QueueOrigin::agent(Some(&long)) {
            QueueOrigin::Agent(Some(label)) => assert_eq!(label.len(), MAX_AGENT_LABEL_LEN),
            other => panic!("unexpected {other:?}"),
        }
        assert_eq!(QueueOrigin::from(QueueSource::Mcp), QueueOrigin::Agent(None));
        assert_eq!(QueueOrigin::from(QueueSource::Radio), QueueOrigin::Radio);
    }

    #[test]
    fn queue_replaced_signal_roundtrips_and_is_excluded_from_taste() {
        let mut log = SessionSignalsLog::with_started_at(1_000);
        let now = now_epoch_ms();
        let track = sample_track("first", Some(200.0));
        let id = log.record_queue_replaced_at(
            now,
            Some(&track),
            &QueueOrigin::Liked,
            700,
            9,
            42,
            "play_tracks",
        );
        assert!(id > 0);
        log.record_queue_replaced_at(
            now + 1,
            None,
            &QueueOrigin::agent(Some("dj")),
            0,
            700,
            43,
            "clear",
        );

        let snap = log.query(None, None, Some(&[SessionSignalKind::QueueReplaced]));
        assert_eq!(snap.returned_count, 2);
        assert_eq!(snap.summary.queue_replaced_count, 2);
        let first = &snap.signals[0];
        assert_eq!(first.kind, SessionSignalKind::QueueReplaced);
        assert_eq!(first.track.video_id, "first");
        assert_eq!(first.reason.as_deref(), Some("play_tracks"));
        assert_eq!(first.queued_by, Some(QueueSource::User));
        assert_eq!(
            first.queue_change,
            Some(QueueChange {
                origin: "liked".to_string(),
                new_len: 700,
                prev_len: 9,
                revision: 42,
            })
        );
        let second = &snap.signals[1];
        assert!(second.track.video_id.is_empty());
        assert_eq!(second.queued_by, Some(QueueSource::Mcp));
        assert_eq!(second.queue_change.as_ref().unwrap().origin, "agent:dj");

        // Non-replacement signals carry no queue_change.
        log.record_at(
            now + 2,
            SessionSignalKind::Completed,
            sample_track("first", Some(200.0)),
            Some(200.0),
            Some(200.0),
            None::<String>,
            Some(QueueSource::Mcp),
        );
        let all = log.query(None, None, None);
        assert!(all.signals[2].queue_change.is_none());

        // Taste aggregates ignore queue_replaced rows.
        let profile = log.taste_profile_at(now + 10, 30, 48, 20, None);
        assert_eq!(profile.total_signals, 1);
        assert_eq!(profile.summary.queue_replaced_count, 0);
        assert_eq!(profile.mcp_feedback.total_signals, 1);
        assert_eq!(profile.top_tracks.len(), 1);
        assert_eq!(profile.top_tracks[0].completions, 1);
    }

    #[test]
    fn legacy_database_without_queue_columns_is_migrated_and_still_parses() {
        let dir = unique_temp_db_dir("legacy-migrate");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("signals.db");
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE session_signals (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    session_id TEXT NOT NULL,
                    timestamp_ms INTEGER NOT NULL,
                    local_hour INTEGER NOT NULL,
                    kind TEXT NOT NULL,
                    provider TEXT NOT NULL,
                    video_id TEXT NOT NULL,
                    title TEXT NOT NULL,
                    artist TEXT NOT NULL,
                    album TEXT,
                    duration TEXT NOT NULL,
                    duration_secs REAL,
                    is_liked INTEGER NOT NULL,
                    played_secs REAL,
                    completion_ratio REAL,
                    reason TEXT,
                    queued_by TEXT
                );
                INSERT INTO session_signals (session_id, timestamp_ms, local_hour, kind, provider,
                    video_id, title, artist, album, duration, duration_secs, is_liked, played_secs,
                    completion_ratio, reason, queued_by)
                VALUES ('old', 5000, 3, 'completed', 'youtube_music', 'legacy', 'Legacy', 'Old Artist',
                    NULL, '3:00', 180.0, 0, 180.0, 1.0, 'ended', 'mcp');",
            )
            .unwrap();
        }

        let mut log = SessionSignalsLog::open_path_with_started_at(&path, 10_000).unwrap();
        let all = log.query_with_options(SessionSignalsScope::All, None, None, None, None);
        assert_eq!(all.returned_count, 1);
        assert_eq!(all.signals[0].track.video_id, "legacy");
        assert_eq!(all.signals[0].queued_by, Some(QueueSource::Mcp));
        assert!(all.signals[0].queue_change.is_none());

        log.record_queue_replaced_at(
            11_000,
            None,
            &QueueOrigin::History,
            12,
            3,
            7,
            "play_tracks",
        );
        drop(log);

        // Reopening an already-migrated database is a no-op.
        let log = SessionSignalsLog::open_path_with_started_at(&path, 12_000).unwrap();
        let all = log.query_with_options(SessionSignalsScope::All, None, None, None, None);
        assert_eq!(all.returned_count, 2);
        assert_eq!(all.signals[1].queue_change.as_ref().unwrap().origin, "history");
        assert_eq!(all.signals[1].queue_change.as_ref().unwrap().new_len, 12);
        let _ = std::fs::remove_dir_all(&dir);
    }

}
