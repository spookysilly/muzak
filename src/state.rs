use std::collections::HashSet;
use std::sync::OnceLock;
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;
use std::time::{Duration, Instant};

use rune::{PointerPress, TextEdit, Tx, WakeKey, Waker};
use rune_kit::{ToastEffect, ToastEvent, ToastStack};

use muzak_core::artist_match;
#[cfg(test)]
use muzak_core::artist_match::normalize_text;
pub use muzak_core::artist_match::SearchLikedMatches;

use crate::artwork::ArtworkManager;
use crate::audio::AudioEngine;
use crate::audio::eq::{EQ_BAND_COUNT, EqPreset, EqSettings};
use crate::auth;
use crate::clipboard_offer::{
    self, ClipboardMediaTarget, ClipboardOfferState, ClipboardOfferStatus,
};
use crate::history::{self, LocalPlayEntry};
use crate::innertube::{self, InnerTubeClient};
use crate::models::{
    AudioOutputDevice, AudioOutputKind, AudioOutputsSnapshot, AudioQuality, AuthCredentials,
    BrowseKind, BrowseSummary, CollectionDetail, ContextMenuState, ContextMenuTarget,
    HistorySection, HomeShelf, LibraryData, MusicProvider, NavTab, PlaybackSnapshot,
    PlaybackStatus, PlaylistPrivacy, SearchFilter, SearchResults, ShareTarget, ShelfItem,
    ShelfLayout, ToastMessage, ToastTone, Track,
};
use crate::now_playing::{
    NowPlayingController, NowPlayingMetadata, NowPlayingPlayback, NowPlayingSnapshot,
};
use crate::session_signals::{
    QueueOrigin, QueueSource, REPLAY_COOLDOWN, REPLAY_RESTART_THRESHOLD_SECS, REPLAY_SEEK_BACK_THRESHOLD_SECS,
    SessionSignalKind, SessionSignalsLog, classify_track_departure, now_epoch_ms,
};
use crate::settings::{self, AppSettings};
use crate::spotify::{SpotifyAuthSummary, SpotifyClient};
use crate::theme::{self, ThemeMode};
use crate::ui;

static CLI_THEME_OVERRIDES: OnceLock<(Option<String>, Option<ThemeMode>)> = OnceLock::new();
static CLI_IN_MEMORY_SIGNALS: OnceLock<bool> = OnceLock::new();
static CLI_ALLOW_WEBKIT: OnceLock<bool> = OnceLock::new();

const COLLECTION_CACHE_CAPACITY: usize = 24;
const NAV_HISTORY_CAPACITY: usize = 32;
pub const INLINE_NAV_HOVER_ARM_DELAY: Duration = Duration::from_millis(320);
const INLINE_NAV_HOVER_WAKE_KEY: WakeKey = WakeKey::new(0x494E_4C49_4E45_4E41);
pub const TRACK_HOVER_PREBUFFER_DELAY: Duration = Duration::from_millis(150);
pub const WEBKIT_PREBUFFER_COOLDOWN: Duration = Duration::from_millis(300);
pub const WEBKIT_QUEUE_NEXT_DELAY: Duration = Duration::from_millis(1500);
pub const WEBKIT_QUEUE_REARM_REMAINING_SECS: f64 = 15.0;
const TRACK_HOVER_PREBUFFER_WAKE_KEY: WakeKey = WakeKey::new(0x5452_4143_4B50_5245);
const WEBKIT_QUEUE_NEXT_WAKE_KEY: WakeKey = WakeKey::new(0x574B_5155_4555_454E);

#[derive(Clone, Debug)]
struct PendingHoverPrebuffer {
    provider: MusicProvider,
    video_id: String,
    started_at: Instant,
    triggered: bool,
}

#[derive(Clone, Debug)]
struct PendingQueuePrebuffer {
    video_id: String,
    ready_at: Instant,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RepeatMode {
    #[default]
    Off,
    All,
    One,
}

#[derive(Clone, Debug)]
pub struct NavSnapshot {
    pub tab: NavTab,
    pub collection_provider: Option<MusicProvider>,
    pub collection_id: Option<String>,
    pub collection_kind: Option<BrowseKind>,
    pub collection: Option<CollectionDetail>,
}

#[derive(Clone, Debug)]
struct CollectionHint {
    title: String,
    subtitle: Option<String>,
    thumbnail_url: Option<String>,
    artist_name: Option<String>,
    artist_browse_id: Option<String>,
}

pub struct CreatePlaylistModalState {
    pub privacy: PlaylistPrivacy,
    pub provider: MusicProvider,
    pub seed_track: Option<Track>,
    pub is_submitting: bool,
    pub error: Option<String>,
}

pub struct AddToPlaylistModalState {
    pub track: Track,
    pub submitting_playlist_id: Option<String>,
    pub error: Option<String>,
}

pub fn set_cli_theme_overrides(theme_override: Option<String>, mode_override: Option<ThemeMode>) {
    let _ = CLI_THEME_OVERRIDES.set((theme_override, mode_override));
}

pub fn set_cli_in_memory_signals(in_memory: bool) {
    let _ = CLI_IN_MEMORY_SIGNALS.set(in_memory);
}

pub fn set_cli_allow_webkit(allow: bool) {
    let _ = CLI_ALLOW_WEBKIT.set(allow);
}

enum BgEvent {
    AuthResolved {
        epoch: u64,
        auth_user: Option<String>,
    },
    SpotifySignInFinished {
        seq: u64,
        result: Result<SpotifyAuthSummary, String>,
    },
    HomeLoaded {
        provider: MusicProvider,
        epoch: u64,
        seq: u64,
        result: Result<Vec<HomeShelf>, String>,
    },
    SearchLoaded {
        provider: MusicProvider,
        seq: u64,
        result: Result<SearchResults, String>,
    },
    CollectionLoaded {
        seq: u64,
        epoch: u64,
        provider: MusicProvider,
        browse_id: String,
        result: Result<CollectionDetail, String>,
    },
    ArtistMoreTracksLoaded {
        seq: u64,
        epoch: u64,
        artist_browse_id: String,
        result: Result<Vec<Track>, String>,
    },
    LibraryLoaded {
        provider: MusicProvider,
        epoch: u64,
        seq: u64,
        result: Result<LibraryData, String>,
    },
    HistoryLoaded {
        provider: MusicProvider,
        epoch: u64,
        seq: u64,
        result: Result<Vec<HistorySection>, String>,
    },
    UpNextLoaded {
        queue_seq: u64,
        seed_provider: MusicProvider,
        seed_video_id: String,
        result: Result<Vec<Track>, String>,
    },
    LikeUpdated {
        provider: MusicProvider,
        epoch: u64,
        video_id: String,
        liked: bool,
        previous_track: Option<Track>,
        result: Result<(), String>,
    },
    ClipboardTrackLoaded {
        seq: u64,
        provider: MusicProvider,
        video_id: String,
        result: Result<Track, String>,
    },
    ClipboardPlaylistLoaded {
        seq: u64,
        provider: MusicProvider,
        playlist_id: String,
        result: Result<CollectionDetail, String>,
    },
    PlaylistCreated {
        seq: u64,
        provider: MusicProvider,
        epoch: u64,
        seed_track: Option<Track>,
        open_after: bool,
        result: Result<BrowseSummary, String>,
    },
    PlaylistTracksAdded {
        seq: u64,
        provider: MusicProvider,
        epoch: u64,
        playlist_browse_id: String,
        playlist_title: String,
        track_title: String,
        result: Result<usize, String>,
    },
    PlaylistTrackRemoved {
        seq: u64,
        provider: MusicProvider,
        epoch: u64,
        playlist_browse_id: String,
        track_title: String,
        previous_detail: Option<CollectionDetail>,
        result: Result<usize, String>,
    },
}

#[derive(Default)]
struct ProviderViewCache {
    home_shelves: Vec<HomeShelf>,
    is_loading_home: bool,
    home_error: Option<String>,
    home_seq: u64,
    search_results: Option<SearchResults>,
    is_searching: bool,
    search_error: Option<String>,
    search_seq: u64,
    library: LibraryData,
    has_loaded_library: bool,
    is_loading_library: bool,
    library_error: Option<String>,
    library_seq: u64,
    cloud_history: Vec<HistorySection>,
    has_loaded_cloud_history: bool,
    is_loading_history: bool,
    history_error: Option<String>,
    history_seq: u64,
}

/// Per-entry provenance kept parallel to `AppState::queue`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueueEntryMeta {
    pub origin: QueueOrigin,
    /// Unix epoch milliseconds when the entry was added to the queue.
    pub added_at_ms: u64,
}

impl QueueEntryMeta {
    pub fn new(origin: QueueOrigin) -> Self {
        Self {
            origin,
            added_at_ms: now_epoch_ms(),
        }
    }

    pub const fn source(&self) -> QueueSource {
        self.origin.source()
    }
}

impl From<QueueSource> for QueueEntryMeta {
    fn from(source: QueueSource) -> Self {
        Self::new(source.into())
    }
}

/// Result of an agent `set` that may have kept the playing track.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QueueSetOutcome {
    /// Number of new tracks placed in the queue.
    pub added: usize,
    /// The currently playing track was kept (not interrupted) and the new
    /// tracks were placed around it.
    pub kept_current: bool,
    /// The new track list contained the playing track; that duplicate was
    /// dropped instead of being queued twice.
    pub deduped_current: bool,
}

pub struct AppState {
    // Navigation & Provider
    pub active_provider: MusicProvider,
    pub active_tab: NavTab,
    pub previous_tab: NavTab,
    nav_history: Vec<NavSnapshot>,
    nav_forward: Vec<NavSnapshot>,
    ytm_cache: ProviderViewCache,
    spotify_cache: ProviderViewCache,

    // Search
    pub search_input: TextEdit,
    pub search_filter: SearchFilter,
    pub search_results: Option<SearchResults>,
    pub is_searching: bool,
    pub search_error: Option<String>,
    pub search_seq: u64,
    pub search_liked_songs_expanded: bool,

    // Home
    pub home_shelves: Vec<HomeShelf>,
    pub expanded_home_shelves: HashSet<usize>,
    pub is_loading_home: bool,
    pub home_error: Option<String>,

    // Collection detail
    pub collection: Option<CollectionDetail>,
    pub is_loading_collection: bool,
    pub collection_error: Option<String>,
    active_collection_id: Option<String>,
    pub active_collection_provider: Option<MusicProvider>,
    active_collection_kind: Option<BrowseKind>,
    collection_seq: u64,
    collection_cache: Vec<((MusicProvider, String), CollectionDetail)>,
    pub artist_top_songs_expanded: bool,
    pub is_loading_artist_more_tracks: bool,
    pub artist_liked_songs_expanded: bool,

    // Library
    pub library: LibraryData,
    pub is_loading_library: bool,
    pub library_error: Option<String>,

    // Listening History
    pub local_history: Vec<LocalPlayEntry>,
    pub history_sections: Vec<HistorySection>,
    pub is_loading_history: bool,
    pub history_error: Option<String>,

    // Session Signals
    pub session_signals: SessionSignalsLog,
    current_play_seq: u64,
    last_departed_play_seq: u64,
    last_replay_signal_at: Option<Instant>,

    // Queue & Playback
    pub queue: Vec<Track>,
    /// Provenance of each queue entry; always the same length as `queue`.
    pub queue_meta: Vec<QueueEntryMeta>,
    pub queue_index: Option<usize>,
    /// Bumped on every change to the queue's contents or order, from any
    /// source (UI, radio, IPC/MCP). Moving the current index alone (next,
    /// previous, track ended, play_index) does not bump it. Agents echo it
    /// back as `expected_revision` to detect concurrent changes. Only mutate
    /// `queue`/`queue_meta` through the `*_queue_entries` helpers, which
    /// bump it.
    queue_revision: u64,
    pub current_track_source: Option<QueueSource>,
    pub shuffle_enabled: bool,
    pub repeat_mode: RepeatMode,
    queue_seq: u64,
    pub playback: PlaybackSnapshot,
    pub scrub_preview_secs: Option<f64>,
    pub audio: AudioEngine,
    pub audio_quality: AudioQuality,
    pub eq: EqSettings,
    pub eq_panel_open: bool,
    pub outputs: AudioOutputsSnapshot,
    pub speaker_picker_open: bool,
    pending_hover_prebuffer: Option<PendingHoverPrebuffer>,
    last_webkit_prebuffer_at: Option<Instant>,
    last_webkit_prebuffer_video_id: Option<String>,
    pending_queue_prebuffer: Option<PendingQueuePrebuffer>,
    queue_end_rearm_done_for_track: Option<(String, String)>,

    // Responsive navigation
    pub compact_sidebar_open: bool,
    /// Desktop (≥ 720pt) sidebar collapsed via the titlebar toggle or ⌘\.
    pub sidebar_hidden: bool,
    /// Whether the last rendered frame used the compact (< 720pt) layout, so keyboard shortcuts
    /// can route the sidebar toggle to the drawer there. Written by `ui::view`.
    pub compact_layout: std::cell::Cell<bool>,

    // Clipboard link offer
    pub clipboard_offer: Option<ClipboardOfferState>,
    clipboard_offer_seq: u64,
    last_self_copied_dedupe_key: Option<String>,
    last_dismissed_clipboard_key: Option<String>,
    last_checked_clipboard_rev: Option<u64>,
    clipboard_read_in_flight: bool,
    pending_explicit_paste: bool,

    // Unified Accounts & YouTube Music Auth
    pub accounts_modal_open: bool,
    pub ytm_cookie_editor_open: bool,
    pub auth: Option<AuthCredentials>,
    pub ytm_session_expired: bool,
    should_ignore_passive_webkit_cookies: bool,
    auth_epoch: u64,
    pub is_resolving_auth: bool,
    has_attempted_auth_resolve: bool,
    pub cookie_input: TextEdit,
    pub auth_error: Option<String>,
    pub auth_status_notice: Option<String>,

    // Spotify Client & Auth
    pub spotify: SpotifyClient,
    pub spotify_authenticated: bool,
    pub spotify_account_label: Option<String>,
    pub is_signing_in_spotify: bool,
    pub spotify_auth_error: Option<String>,
    spotify_auth_epoch: u64,
    spotify_sign_in_seq: u64,

    // Appearance & Theme
    pub theme_id: String,
    pub theme_mode: ThemeMode,
    pub theme_picker_open: bool,
    pub theme_search_input: TextEdit,
    saved_settings: AppSettings,
    needs_theme_scroll: bool,

    // Playlist modals
    pub create_playlist_modal: Option<CreatePlaylistModalState>,
    pub create_playlist_title_input: TextEdit,
    pub create_playlist_description_input: TextEdit,
    pub add_to_playlist_modal: Option<AddToPlaylistModalState>,
    pub add_to_playlist_filter_input: TextEdit,
    playlist_op_seq: u64,

    // Context menu, hover sharing & toasts
    pub context_menu: Option<ContextMenuState>,
    pub hovered_track_row_key: Option<String>,
    hovered_share_target: Option<(String, ShareTarget)>,
    hovered_inline_nav: Option<(String, Instant)>,
    inline_nav_armed_notified: bool,
    pub toasts: ToastStack<ToastMessage>,

    // Infrastructure
    pub window_focused: bool,
    pub artwork: ArtworkManager,
    now_playing: Option<NowPlayingController>,
    waker: Option<Waker>,
    bg_tx: Sender<BgEvent>,
    bg_rx: Receiver<BgEvent>,
    pub is_demo_scene: bool,
    last_poll_position: f64,
}

impl Default for AppState {
    fn default() -> Self {
        Self::new()
    }
}

impl AppState {
    pub fn new() -> Self {
        let (theme_override, mode_override) = CLI_THEME_OVERRIDES
            .get()
            .cloned()
            .unwrap_or((None, None));
        Self::new_with_theme_overrides(theme_override, mode_override)
    }

    pub fn new_with_theme_overrides(
        theme_override: Option<String>,
        mode_override: Option<ThemeMode>,
    ) -> Self {
        let (bg_tx, bg_rx) = mpsc::channel();
        let auth = auth::load_credentials();
        let spotify = SpotifyClient::new();
        let spotify_authenticated = spotify.is_authenticated();
        let spotify_account_label = spotify.account_label();
        let audio = AudioEngine::new();
        audio.set_spotify_client(spotify.clone());
        audio.set_youtube_auth(auth.as_ref());
        let mut playback = audio.snapshot();
        if playback.volume <= 0.0 && !playback.is_muted {
            playback.volume = 0.85;
        }
        let saved = settings::load_settings();
        let eq = saved.eq.normalized();
        let audio_quality = saved.audio_quality;
        let allow_webkit = !cfg!(test) && CLI_ALLOW_WEBKIT.get().copied().unwrap_or(false);
        audio.set_allow_webkit(allow_webkit);
        audio.set_eq(eq.clone());
        audio.set_audio_quality(audio_quality);
        let outputs = AudioOutputsSnapshot::default();
        let saved_settings = AppSettings {
            theme_id: theme::normalize_theme_id(&saved.theme_id).to_string(),
            mode: saved.mode,
            eq: eq.clone(),
            active_provider: saved.active_provider,
            audio_quality,
        };
        let mut theme_id = saved_settings.theme_id.clone();
        let mut theme_mode = saved_settings.mode;
        if let Some(id) = theme_override {
            theme_id = theme::normalize_theme_id(&id).to_string();
        }
        if let Some(mode) = mode_override {
            theme_mode = mode;
        }
        let local_history = history::load_local_history();
        let history_sections =
            history::merge_history_sections(&local_history, &[], history::now_epoch_secs());
        Self {
            active_provider: saved_settings.active_provider,
            active_tab: NavTab::Home,
            previous_tab: NavTab::Home,
            nav_history: Vec::new(),
            nav_forward: Vec::new(),
            ytm_cache: ProviderViewCache::default(),
            spotify_cache: ProviderViewCache::default(),

            search_input: TextEdit::new(""),
            search_filter: SearchFilter::All,
            search_results: None,
            is_searching: false,
            search_error: None,
            search_seq: 0,
            search_liked_songs_expanded: false,

            home_shelves: Vec::new(),
            expanded_home_shelves: HashSet::new(),
            is_loading_home: false,
            home_error: None,

            collection: None,
            is_loading_collection: false,
            collection_error: None,
            active_collection_id: None,
            active_collection_provider: None,
            active_collection_kind: None,
            collection_seq: 0,
            collection_cache: Vec::new(),
            artist_top_songs_expanded: false,
            is_loading_artist_more_tracks: false,
            artist_liked_songs_expanded: false,

            library: LibraryData::default(),
            is_loading_library: false,
            library_error: None,

            local_history,
            history_sections,
            is_loading_history: false,
            history_error: None,

            session_signals: if cfg!(test)
                || CLI_IN_MEMORY_SIGNALS.get().copied().unwrap_or(false)
            {
                SessionSignalsLog::in_memory()
            } else {
                SessionSignalsLog::new()
            },
            current_play_seq: 0,
            last_departed_play_seq: 0,
            last_replay_signal_at: None,

            queue: Vec::new(),
            queue_meta: Vec::new(),
            queue_revision: 0,
            queue_index: None,
            current_track_source: None,
            shuffle_enabled: false,
            repeat_mode: RepeatMode::Off,
            queue_seq: 0,
            playback,
            scrub_preview_secs: None,
            audio,
            audio_quality,
            eq,
            eq_panel_open: false,
            outputs,
            speaker_picker_open: false,
            pending_hover_prebuffer: None,
            last_webkit_prebuffer_at: None,
            last_webkit_prebuffer_video_id: None,
            pending_queue_prebuffer: None,
            queue_end_rearm_done_for_track: None,

            compact_sidebar_open: false,
            sidebar_hidden: false,
            compact_layout: std::cell::Cell::new(false),

            clipboard_offer: None,
            clipboard_offer_seq: 0,
            last_self_copied_dedupe_key: None,
            last_dismissed_clipboard_key: None,
            last_checked_clipboard_rev: None,
            clipboard_read_in_flight: false,
            pending_explicit_paste: false,

            accounts_modal_open: false,
            ytm_cookie_editor_open: false,
            auth,
            ytm_session_expired: false,
            should_ignore_passive_webkit_cookies: false,
            auth_epoch: 0,
            is_resolving_auth: false,
            has_attempted_auth_resolve: false,
            cookie_input: TextEdit::new(""),
            auth_error: None,
            auth_status_notice: None,

            spotify,
            spotify_authenticated,
            spotify_account_label,
            is_signing_in_spotify: false,
            spotify_auth_error: None,
            spotify_auth_epoch: 0,
            spotify_sign_in_seq: 0,

            theme_id,
            theme_mode,
            theme_picker_open: false,
            theme_search_input: TextEdit::new(""),
            saved_settings,
            needs_theme_scroll: false,

            create_playlist_modal: None,
            create_playlist_title_input: TextEdit::new(""),
            create_playlist_description_input: TextEdit::new(""),
            add_to_playlist_modal: None,
            add_to_playlist_filter_input: TextEdit::new(""),
            playlist_op_seq: 0,

            context_menu: None,
            hovered_track_row_key: None,
            hovered_share_target: None,
            hovered_inline_nav: None,
            inline_nav_armed_notified: false,
            toasts: ToastStack::default(),

            window_focused: true,
            artwork: ArtworkManager::new(),
            now_playing: None,
            waker: None,
            bg_tx,
            bg_rx,
            is_demo_scene: false,
            last_poll_position: 0.0,
        }
    }

    pub fn active_library(&self) -> &LibraryData {
        &self.library
    }

    pub fn is_provider_authenticated(&self, provider: MusicProvider) -> bool {
        match provider {
            MusicProvider::YouTubeMusic => self.auth.is_some(),
            MusicProvider::Spotify => self.spotify_authenticated,
        }
    }

    pub fn connected_providers(&self) -> Vec<MusicProvider> {
        let mut providers = Vec::with_capacity(2);
        if self.auth.is_some() {
            providers.push(MusicProvider::YouTubeMusic);
        }
        if self.spotify_authenticated {
            providers.push(MusicProvider::Spotify);
        }
        providers
    }

    pub fn has_any_connected_provider(&self) -> bool {
        self.auth.is_some() || self.spotify_authenticated
    }

    pub fn has_multiple_connected_providers(&self) -> bool {
        self.auth.is_some() && self.spotify_authenticated
    }

    pub fn home_providers(&self) -> Vec<MusicProvider> {
        if self.auth.is_some() && self.spotify_authenticated {
            vec![MusicProvider::YouTubeMusic, MusicProvider::Spotify]
        } else if self.spotify_authenticated {
            vec![MusicProvider::Spotify]
        } else {
            vec![MusicProvider::YouTubeMusic]
        }
    }

    pub fn search_providers(&self) -> Vec<MusicProvider> {
        self.home_providers()
    }

    pub fn show_source_labels(&self) -> bool {
        self.has_multiple_connected_providers()
    }

    fn personal_account_display_name(&self) -> Option<&str> {
        if let Some(label) = self
            .spotify_account_label
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("Spotify"))
        {
            return Some(label);
        }
        if let Some(label) = self
            .auth
            .as_ref()
            .and_then(|c| c.account_label.as_deref())
            .map(str::trim)
            .filter(|s| {
                !s.is_empty()
                    && !s.eq_ignore_ascii_case("YouTube Music")
                    && !s.eq_ignore_ascii_case("YT Music")
            })
        {
            return Some(label);
        }
        None
    }

    pub fn profile_footer_label(&self) -> String {
        if let Some(name) = self.personal_account_display_name() {
            name.to_string()
        } else if self.has_any_connected_provider() {
            "Account".to_string()
        } else if self.is_signing_in_spotify {
            "Connecting...".to_string()
        } else {
            "Sign in".to_string()
        }
    }

    pub fn profile_avatar_initial(&self) -> Option<String> {
        let name = self.personal_account_display_name()?;
        let ch = name.chars().next()?;
        ch.is_alphanumeric().then(|| ch.to_uppercase().to_string())
    }

    pub fn toggle_home_shelf_expanded(&mut self, shelf_idx: usize) {
        if shelf_idx >= self.home_shelves.len() {
            return;
        }
        self.clear_inline_nav_hover();
        if !self.expanded_home_shelves.remove(&shelf_idx) {
            self.expanded_home_shelves.insert(shelf_idx);
        }
    }

    pub fn is_home_shelf_expanded(&self, shelf_idx: usize) -> bool {
        self.expanded_home_shelves.contains(&shelf_idx)
    }

    pub fn pooled_history_sections(&self) -> Vec<HistorySection> {
        self.history_sections.clone()
    }

    pub fn find_provider_for_known_track(&self, video_id: &str) -> Option<MusicProvider> {
        if let Some(track) = self.queue.iter().find(|t| t.video_id == video_id) {
            return Some(track.provider);
        }
        if cache_contains_track(&self.ytm_cache, video_id) {
            return Some(MusicProvider::YouTubeMusic);
        }
        if cache_contains_track(&self.spotify_cache, video_id) {
            return Some(MusicProvider::Spotify);
        }
        if let Some(ref col) = self.collection
            && let Some(track) = col.tracks.iter().find(|t| t.video_id == video_id)
        {
            return Some(track.provider);
        }
        if let Some(entry) = self
            .local_history
            .iter()
            .find(|e| e.track.video_id == video_id)
        {
            return Some(entry.track.provider);
        }
        None
    }

    pub fn spotify_client(&self) -> SpotifyClient {
        self.spotify.clone()
    }

    pub fn spotify_auth_epoch(&self) -> u64 {
        self.spotify_auth_epoch
    }

    fn provider_epoch(&self, provider: MusicProvider) -> u64 {
        match provider {
            MusicProvider::YouTubeMusic => self.auth_epoch,
            MusicProvider::Spotify => self.spotify_auth_epoch,
        }
    }

    fn cache(&self, provider: MusicProvider) -> &ProviderViewCache {
        match provider {
            MusicProvider::YouTubeMusic => &self.ytm_cache,
            MusicProvider::Spotify => &self.spotify_cache,
        }
    }

    fn cache_mut(&mut self, provider: MusicProvider) -> &mut ProviderViewCache {
        match provider {
            MusicProvider::YouTubeMusic => &mut self.ytm_cache,
            MusicProvider::Spotify => &mut self.spotify_cache,
        }
    }

    fn rebuild_pooled_home(&mut self) {
        let providers = self.home_providers();
        let has_ytm = providers.contains(&MusicProvider::YouTubeMusic);
        let has_sp = providers.contains(&MusicProvider::Spotify);

        let ytm_shelves: &[HomeShelf] = if has_ytm {
            &self.ytm_cache.home_shelves
        } else {
            &[]
        };
        let sp_shelves: &[HomeShelf] = if has_sp {
            &self.spotify_cache.home_shelves
        } else {
            &[]
        };

        self.home_shelves = pool_home_shelves(ytm_shelves, sp_shelves);
        self.expanded_home_shelves
            .retain(|&idx| idx < self.home_shelves.len());
        self.is_loading_home = (has_ytm && self.ytm_cache.is_loading_home)
            || (has_sp && self.spotify_cache.is_loading_home);
        self.home_error = if self.home_shelves.is_empty() && !self.is_loading_home {
            providers
                .iter()
                .find_map(|&p| self.cache(p).home_error.clone())
        } else {
            None
        };
    }

    fn rebuild_pooled_search(&mut self) {
        let seq = self.search_seq;
        let ytm_res = if self.ytm_cache.search_seq == seq {
            self.ytm_cache.search_results.as_ref()
        } else {
            None
        };
        let sp_res = if self.spotify_cache.search_seq == seq {
            self.spotify_cache.search_results.as_ref()
        } else {
            None
        };

        let query = ytm_res
            .or(sp_res)
            .map(|r| r.query.clone())
            .unwrap_or_else(|| self.search_input.text.trim().to_string());
        self.search_results = pool_search_results(&query, self.search_filter, ytm_res, sp_res);

        let ytm_loading = self.ytm_cache.is_searching && self.ytm_cache.search_seq == seq;
        let sp_loading = self.spotify_cache.is_searching && self.spotify_cache.search_seq == seq;
        self.is_searching = ytm_loading || sp_loading;

        self.search_error = if !self.is_searching && self.search_results.is_none() {
            [MusicProvider::YouTubeMusic, MusicProvider::Spotify]
                .into_iter()
                .find_map(|p| {
                    let c = self.cache(p);
                    if c.search_seq == seq {
                        c.search_error.clone()
                    } else {
                        None
                    }
                })
        } else {
            None
        };
    }

    fn rebuild_pooled_library(&mut self) {
        let providers = self.connected_providers();
        let has_ytm = providers.contains(&MusicProvider::YouTubeMusic);
        let has_sp = providers.contains(&MusicProvider::Spotify);

        let empty = LibraryData::default();
        let ytm_lib = if has_ytm {
            &self.ytm_cache.library
        } else {
            &empty
        };
        let sp_lib = if has_sp {
            &self.spotify_cache.library
        } else {
            &empty
        };

        self.library = pool_library_data(ytm_lib, sp_lib);
        self.is_loading_library = (has_ytm && self.ytm_cache.is_loading_library)
            || (has_sp && self.spotify_cache.is_loading_library);
        let is_empty = self.library.liked_songs.is_empty()
            && self.library.playlists.is_empty()
            && self.library.albums.is_empty()
            && self.library.artists.is_empty();
        self.library_error = if is_empty && !self.is_loading_library {
            providers
                .iter()
                .find_map(|&p| self.cache(p).library_error.clone())
        } else {
            None
        };
    }

    pub fn set_active_provider(&mut self, provider: MusicProvider) {
        if self.active_provider == provider {
            return;
        }
        self.clear_inline_nav_hover();
        self.active_provider = provider;
        self.search_liked_songs_expanded = false;
        if self.is_demo_scene {
            return;
        }
        self.saved_settings.active_provider = provider;
        self.persist_settings();
    }

    pub fn effective_dark(&self, system_dark: bool) -> bool {
        self.theme_mode.is_dark(system_dark)
    }

    pub fn open_theme_picker(&mut self, tx: &mut Tx) {
        self.context_menu = None;
        let _ = self.clear_inline_nav_hover_with_tx(tx);
        self.compact_sidebar_open = false;
        self.eq_panel_open = false;
        self.speaker_picker_open = false;
        self.clipboard_offer = None;
        self.close_create_playlist_modal();
        self.close_add_to_playlist_modal();
        if self.accounts_modal_open {
            self.close_accounts_modal();
        }
        self.theme_picker_open = true;
        self.theme_search_input = TextEdit::new("");
        self.needs_theme_scroll = true;
        tx.focus(ui::theme_picker::THEME_SEARCH_INPUT_KEY, false);
        tx.scroll_into_view(ui::theme_picker::card_key(&self.theme_id));
    }

    pub fn open_theme_picker_demo(&mut self) {
        self.context_menu = None;
        self.clear_inline_nav_hover();
        self.compact_sidebar_open = false;
        self.accounts_modal_open = false;
        self.ytm_cookie_editor_open = false;
        self.eq_panel_open = false;
        self.speaker_picker_open = false;
        self.close_create_playlist_modal();
        self.close_add_to_playlist_modal();
        self.theme_picker_open = true;
        self.theme_search_input = TextEdit::new("");
        self.needs_theme_scroll = true;
    }

    pub fn close_theme_picker(&mut self) {
        self.theme_picker_open = false;
        self.needs_theme_scroll = false;
        self.theme_search_input.clear();
    }

    pub fn toggle_theme_picker(&mut self, tx: &mut Tx) {
        if self.theme_picker_open {
            self.close_theme_picker();
            tx.blur();
        } else {
            self.open_theme_picker(tx);
        }
    }

    fn persist_settings(&mut self) {
        if self.is_demo_scene {
            return;
        }
        let eq = self.eq.normalized();
        self.saved_settings.eq = eq.clone();
        self.saved_settings.audio_quality = self.audio_quality;
        let settings = AppSettings {
            theme_id: self.saved_settings.theme_id.clone(),
            mode: self.saved_settings.mode,
            eq,
            active_provider: self.saved_settings.active_provider,
            audio_quality: self.saved_settings.audio_quality,
        };
        let _ = settings::save_settings(&settings);
    }

    pub fn select_theme(&mut self, id: &str, tx: &mut Tx) {
        let canonical = theme::normalize_theme_id(id);
        self.theme_id = canonical.to_string();
        tx.instant();
        if !self.is_demo_scene {
            self.saved_settings.theme_id = self.theme_id.clone();
            self.persist_settings();
        }
    }

    pub fn set_theme_mode(&mut self, mode: ThemeMode, tx: &mut Tx) {
        self.theme_mode = mode;
        tx.instant();
        tx.set_color_scheme(mode.color_scheme());
        if !self.is_demo_scene {
            self.saved_settings.mode = mode;
            self.persist_settings();
        }
    }

    pub fn toggle_light_dark(&mut self, system_dark: bool, tx: &mut Tx) {
        let next_mode = if self.effective_dark(system_dark) {
            ThemeMode::Light
        } else {
            ThemeMode::Dark
        };
        self.set_theme_mode(next_mode, tx);
    }

    pub fn set_hovered_track_row(&mut self, key: Option<String>) {
        self.hovered_track_row_key = key;
    }

    pub fn set_audio_quality(&mut self, quality: AudioQuality, tx: &mut Tx) {
        tx.instant();
        if self.audio_quality == quality {
            return;
        }
        self.audio_quality = quality;
        self.audio.set_audio_quality(quality);
        if !self.is_demo_scene {
            self.saved_settings.audio_quality = quality;
            self.persist_settings();
        }
    }

    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub fn open_webkit_login_window(&mut self) {
        if self.is_demo_scene {
            return;
        }
        self.should_ignore_passive_webkit_cookies = false;
        self.audio.open_webkit_login_window();
    }

    pub fn toggle_eq_panel(&mut self, tx: &mut Tx) {
        self.context_menu = None;
        let _ = self.clear_inline_nav_hover_with_tx(tx);
        self.compact_sidebar_open = false;
        self.close_create_playlist_modal();
        self.close_add_to_playlist_modal();
        if self.accounts_modal_open {
            self.close_accounts_modal();
        }
        if self.theme_picker_open {
            self.close_theme_picker();
        }
        if self.clipboard_offer.is_some() {
            self.dismiss_clipboard_offer();
        }
        self.speaker_picker_open = false;
        self.eq_panel_open = !self.eq_panel_open;
        if !self.eq_panel_open {
            tx.blur();
        }
    }

    pub fn close_eq_panel(&mut self) {
        self.eq_panel_open = false;
    }

    pub fn toggle_speaker_picker(&mut self, tx: &mut Tx) {
        self.context_menu = None;
        let _ = self.clear_inline_nav_hover_with_tx(tx);
        self.compact_sidebar_open = false;
        self.close_create_playlist_modal();
        self.close_add_to_playlist_modal();
        if self.accounts_modal_open {
            self.close_accounts_modal();
        }
        if self.theme_picker_open {
            self.close_theme_picker();
        }
        if self.eq_panel_open {
            self.close_eq_panel();
        }
        if self.clipboard_offer.is_some() {
            self.dismiss_clipboard_offer();
        }
        self.speaker_picker_open = !self.speaker_picker_open;
        if self.speaker_picker_open {
            if !self.is_demo_scene {
                self.audio.refresh_outputs();
                self.outputs = self.audio.outputs_snapshot();
            }
        } else {
            tx.blur();
        }
    }

    pub fn close_speaker_picker(&mut self) {
        self.speaker_picker_open = false;
    }

    pub fn refresh_outputs(&mut self) {
        if self.is_demo_scene {
            return;
        }
        self.audio.refresh_outputs();
        self.outputs = self.audio.outputs_snapshot();
    }

    /// Plays through output `id` by making it the macOS default output.
    pub fn select_output(&mut self, id: &str) {
        if let Err(err) = self.try_select_output(id) {
            if !self.is_demo_scene {
                self.outputs = self.audio.outputs_snapshot();
            }
            self.outputs.last_error = Some(err);
        }
    }

    /// Like [`select_output`](Self::select_output) but reports failures.
    /// `selector` is an id, CoreAudio UID or device name.
    pub fn try_select_output(&mut self, selector: &str) -> Result<(), String> {
        if self.is_demo_scene {
            let id = crate::audio::outputs::find_output(&self.outputs.devices, selector)?
                .id
                .clone();
            for dev in &mut self.outputs.devices {
                dev.is_active = dev.id == id;
                dev.is_default = dev.is_active;
            }
            self.outputs.last_error = None;
            return Ok(());
        }
        self.outputs = self.audio.select_output(selector)?;
        Ok(())
    }

    /// The output macOS is currently playing to.
    pub fn active_output(&self) -> Option<&AudioOutputDevice> {
        self.outputs.devices.iter().find(|d| d.is_active)
    }

    pub fn open_speaker_picker_demo(&mut self) {
        let local = |id: &str, name: &str, kind: AudioOutputKind, is_active: bool| {
            AudioOutputDevice {
                id: format!("local:{id}"),
                name: name.to_string(),
                kind,
                is_active,
                is_default: is_active,
                device_uid: Some(id.to_string()),
            }
        };
        self.outputs = AudioOutputsSnapshot {
            devices: vec![
                local("demo-airpods", "AirPods Pro", AudioOutputKind::AirPods, false),
                local("BuiltInSpeakerDevice", "MacBook Pro Speakers", AudioOutputKind::BuiltIn, true),
                local("demo-headphones", "External Headphones", AudioOutputKind::External, false),
            ],
            last_error: None,
        };
        self.speaker_picker_open = true;
    }

    pub fn set_eq_enabled(&mut self, enabled: bool) {
        self.eq.enabled = enabled;
        self.audio.set_eq(self.eq.clone());
        self.persist_settings();
    }

    pub fn toggle_eq_enabled(&mut self) {
        self.set_eq_enabled(!self.eq.enabled);
    }

    pub fn set_eq_preset(&mut self, preset: EqPreset) {
        self.eq.apply_preset(preset);
        self.audio.set_eq(self.eq.clone());
        self.persist_settings();
    }

    pub fn set_eq_band(&mut self, band: usize, db: f32, persist: bool) {
        self.eq.set_band(band, db);
        self.audio.set_eq(self.eq.clone());
        if persist {
            self.persist_settings();
        }
    }

    pub fn restore_eq_drag_cancel(&mut self, band: usize, prev_db: f32, prev_enabled: bool) {
        if band >= EQ_BAND_COUNT {
            return;
        }
        self.eq.bands[band] = prev_db;
        self.eq.enabled = prev_enabled;
        self.eq = self.eq.normalized();
        self.audio.set_eq(self.eq.clone());
    }

    pub fn apply_eq_settings(&mut self, settings: EqSettings) {
        self.eq = settings.normalized();
        self.audio.set_eq(self.eq.clone());
        self.persist_settings();
    }

    pub fn reset_eq(&mut self) {
        self.eq.reset_flat();
        self.audio.set_eq(self.eq.clone());
        self.persist_settings();
    }

    pub fn toggle_compact_sidebar(&mut self) {
        self.context_menu = None;
        self.clear_inline_nav_hover();
        self.compact_sidebar_open = !self.compact_sidebar_open;
    }

    /// Toggle the sidebar: the drawer in the compact layout, the docked sidebar otherwise.
    pub fn toggle_sidebar(&mut self) {
        if self.compact_layout.get() {
            self.toggle_compact_sidebar();
        } else {
            self.sidebar_hidden = !self.sidebar_hidden;
        }
    }

    pub fn close_compact_sidebar(&mut self) {
        self.compact_sidebar_open = false;
    }

    pub fn filtered_theme_ids(&self) -> Vec<&'static str> {
        let query = self.theme_search_input.text.trim().to_ascii_lowercase();
        theme::all_themes()
            .iter()
            .filter(|info| {
                query.is_empty()
                    || info.name.to_ascii_lowercase().contains(&query)
                    || info.id.to_ascii_lowercase().contains(&query)
            })
            .map(|info| info.id.as_str())
            .collect()
    }

    pub fn step_theme_selection(&mut self, delta: isize, tx: &mut Tx) {
        let ids = self.filtered_theme_ids();
        if ids.is_empty() {
            return;
        }
        let next = match ids.iter().position(|&id| id == self.theme_id) {
            Some(idx) => {
                let len = ids.len() as isize;
                (idx as isize + delta).rem_euclid(len) as usize
            }
            None => {
                if delta >= 0 {
                    0
                } else {
                    ids.len() - 1
                }
            }
        };
        let next_id = ids[next];
        self.select_theme(next_id, tx);
        tx.scroll_into_view(ui::theme_picker::card_key(next_id));
    }

    pub fn apply_demo_theme(&mut self, theme_id: &str, mode: ThemeMode) {
        self.theme_id = theme::normalize_theme_id(theme_id).to_string();
        self.theme_mode = mode;
    }

    pub fn setup(&mut self, waker: Waker) {
        self.waker = Some(waker.clone());
        self.audio.set_waker(waker.clone());
        self.artwork.attach_waker(waker);
        self.on_ready_load();
    }

    pub fn attach_now_playing(&mut self, controller: NowPlayingController) {
        self.now_playing = Some(controller);
        self.sync_now_playing();
    }

    pub fn clear_now_playing(&mut self) {
        if let Some(mut ctrl) = self.now_playing.take() {
            ctrl.clear();
        }
    }

    pub fn enable_audio_route_monitor(&mut self) {
        if !self.is_demo_scene {
            self.audio.enable_route_monitor();
            self.audio.enable_output_watch();
            self.outputs = self.audio.outputs_snapshot();
        }
    }

    pub fn sync_now_playing(&mut self) {
        self.sync_now_playing_inner(false);
    }

    pub fn sync_now_playing_forced(&mut self) {
        self.sync_now_playing_inner(true);
    }

    fn sync_now_playing_inner(&mut self, force_playback: bool) {
        if self.is_demo_scene || self.now_playing.is_none() {
            return;
        }

        let snapshot = match self.current_track() {
            None => NowPlayingSnapshot {
                metadata: None,
                playback: NowPlayingPlayback::Stopped,
                position_secs: 0.0,
            },
            Some(_)
                if matches!(
                    self.playback.status,
                    PlaybackStatus::Stopped | PlaybackStatus::Error
                ) =>
            {
                NowPlayingSnapshot {
                    metadata: None,
                    playback: NowPlayingPlayback::Stopped,
                    position_secs: 0.0,
                }
            }
            Some(track) => {
                let dur = self.effective_duration();
                let duration_secs = (dur.is_finite() && dur > 0.0).then_some(dur);
                let cover_file_path = track
                    .thumbnail_url
                    .as_deref()
                    .and_then(|u| self.artwork.cached_file_path(u));
                let metadata = NowPlayingMetadata {
                    track_id: track.video_id.clone(),
                    title: track.title.clone(),
                    artist: track.artist.clone(),
                    album: track.album.clone(),
                    duration_secs,
                    cover_file_path,
                };
                let playback = match self.playback.status {
                    PlaybackStatus::Playing => NowPlayingPlayback::Playing,
                    PlaybackStatus::Buffering | PlaybackStatus::Paused | PlaybackStatus::Ended => {
                        NowPlayingPlayback::Paused
                    }
                    PlaybackStatus::Stopped | PlaybackStatus::Error => NowPlayingPlayback::Stopped,
                };
                let position_secs = if self.playback.position_secs.is_finite() {
                    self.playback.position_secs.max(0.0)
                } else {
                    0.0
                };
                NowPlayingSnapshot {
                    metadata: Some(metadata),
                    playback,
                    position_secs,
                }
            }
        };

        if let Some(ctrl) = self.now_playing.as_mut() {
            if force_playback {
                ctrl.update_forced(&snapshot);
            } else {
                ctrl.update(&snapshot);
            }
        }
    }

    pub fn open_media_uri(&mut self, uri: &str, tx: &mut Tx) {
        if self.is_demo_scene {
            return;
        }
        if let Some(target) = clipboard_offer::parse_media_url(uri) {
            self.open_media_target_offer(target, true, tx);
        }
    }

    pub fn on_ready_load(&mut self) {
        if self.is_demo_scene {
            return;
        }
        self.audio.prewarm();
        let local_urls: Vec<String> = self
            .local_history
            .iter()
            .take(40)
            .filter_map(|e| e.track.thumbnail_url.clone())
            .collect();
        if !local_urls.is_empty() {
            self.artwork.request_urls(local_urls);
        }

        if self.auth.as_ref().is_some_and(|c| c.auth_user.is_none())
            && !self.has_attempted_auth_resolve
            && !self.is_resolving_auth
        {
            self.resolve_and_load_authenticated();
        }

        for provider in self.home_providers() {
            if provider == MusicProvider::YouTubeMusic && self.is_resolving_auth {
                continue;
            }
            let c = self.cache(provider);
            if !c.is_loading_home && c.home_shelves.is_empty() {
                self.load_home_for(provider);
            }
        }

        for provider in self.connected_providers() {
            if provider == MusicProvider::YouTubeMusic && self.is_resolving_auth {
                continue;
            }
            let needs_library = !self.is_loading_library_for(provider)
                && !self.has_loaded_library_for(provider);
            if needs_library {
                self.load_library_for(provider);
            }
            let needs_history = {
                let c = self.cache(provider);
                !c.is_loading_history && !c.has_loaded_cloud_history
            };
            if needs_history {
                self.load_history_for(provider);
            }
        }
    }

    pub fn poll(&mut self, tx: &mut Tx) -> bool {
        let mut changed = false;

        if self.needs_theme_scroll && self.theme_picker_open {
            self.needs_theme_scroll = false;
            tx.instant();
            tx.scroll_into_view(ui::theme_picker::card_key(&self.theme_id));
            changed = true;
        }

        while let Ok(event) = self.bg_rx.try_recv() {
            changed = true;
            match event {
                BgEvent::AuthResolved { epoch, auth_user } => {
                    if epoch != self.auth_epoch || self.auth.is_none() {
                        continue;
                    }
                    self.is_resolving_auth = false;
                    let mut auth_updated = false;
                    if let (Some(creds), Some(user)) = (self.auth.as_mut(), auth_user) {
                        creds.auth_user = Some(user);
                        let _ = auth::save_credentials(creds);
                        auth_updated = true;
                    }
                    if auth_updated {
                        self.audio.set_youtube_auth(self.auth.as_ref());
                    }
                    self.load_home_for(MusicProvider::YouTubeMusic);
                    self.load_library_for(MusicProvider::YouTubeMusic);
                    self.load_history_for(MusicProvider::YouTubeMusic);
                }
                BgEvent::SpotifySignInFinished { seq, result } => {
                    if seq != self.spotify_sign_in_seq {
                        continue;
                    }
                    self.is_signing_in_spotify = false;
                    match result {
                        Ok(summary) => {
                            self.spotify_authenticated = true;
                            self.spotify_account_label = summary
                                .display_name
                                .or(summary.username)
                                .or_else(|| self.spotify.account_label());
                            self.spotify_auth_error = None;
                            self.spotify_auth_epoch = self.spotify_auth_epoch.wrapping_add(1);
                            self.spotify_cache.has_loaded_library = false;
                            self.load_home_for(MusicProvider::Spotify);
                            self.load_library_for(MusicProvider::Spotify);
                            self.load_history_for(MusicProvider::Spotify);
                            self.expanded_home_shelves.clear();
                            self.rebuild_pooled_home();
                            self.rebuild_pooled_library();
                            self.rebuild_merged_history();
                            if self.active_tab == NavTab::Collection
                                && self.active_collection_provider == Some(MusicProvider::Spotify)
                                && self.collection.is_none()
                                && let (Some(browse_id), Some(kind)) = (
                                    self.active_collection_id.clone(),
                                    self.active_collection_kind,
                                )
                            {
                                self.collection_seq = self.collection_seq.wrapping_add(1);
                                self.collection_error = None;
                                if let Some(query) = browse_id.strip_prefix("resolving:") {
                                    let hint = CollectionHint {
                                        title: query.to_string(),
                                        subtitle: None,
                                        thumbnail_url: None,
                                        artist_name: None,
                                        artist_browse_id: None,
                                    };
                                    self.spawn_resolve_and_open_collection(
                                        MusicProvider::Spotify,
                                        kind,
                                        query.to_string(),
                                        hint,
                                    );
                                } else {
                                    self.spawn_collection_fetch(
                                        MusicProvider::Spotify,
                                        browse_id,
                                        kind,
                                    );
                                }
                            }
                            self.show_toast(
                                "spotify-connected",
                                "Spotify connected",
                                self.spotify_account_label.clone(),
                                ToastTone::Success,
                                tx,
                            );
                        }
                        Err(err) => {
                            self.spotify_auth_error = Some(err);
                        }
                    }
                }
                BgEvent::HomeLoaded {
                    provider,
                    epoch,
                    seq,
                    result,
                } => {
                    let expected_epoch = self.provider_epoch(provider);
                    if epoch != expected_epoch {
                        continue;
                    }
                    if self.cache(provider).home_seq != seq {
                        continue;
                    }
                    self.cache_mut(provider).is_loading_home = false;
                    match result {
                        Ok(shelves) => {
                            let urls = collect_shelf_artwork(&shelves);
                            self.artwork.request_urls(urls);
                            if provider == MusicProvider::YouTubeMusic {
                                let prewarm_ids = collect_shelf_track_ids(&shelves);
                                self.prewarm_visible_tracks(prewarm_ids);
                            }
                            let cache = self.cache_mut(provider);
                            cache.home_error = None;
                            cache.home_shelves = shelves;
                            if provider == MusicProvider::YouTubeMusic {
                                self.refresh_ytm_session_expired_on_success();
                            }
                        }
                        Err(err) => {
                            if provider == MusicProvider::YouTubeMusic
                                && self.auth.is_some()
                                && innertube::is_session_expired_error(&err)
                            {
                                self.ytm_session_expired = true;
                            }
                            self.cache_mut(provider).home_error = Some(err);
                        }
                    }
                    self.rebuild_pooled_home();
                }
                BgEvent::SearchLoaded {
                    provider,
                    seq,
                    result,
                } => {
                    if seq != self.search_seq || self.cache(provider).search_seq != seq {
                        continue;
                    }
                    self.cache_mut(provider).is_searching = false;
                    match result {
                        Ok(results) => {
                            let urls = collect_search_artwork(&results);
                            self.artwork.request_urls_high(urls);
                            if provider == MusicProvider::YouTubeMusic {
                                let prewarm_ids = collect_search_track_ids(&results);
                                self.prewarm_visible_tracks(prewarm_ids);
                            }
                            let cache = self.cache_mut(provider);
                            cache.search_error = None;
                            cache.search_results = Some(results);
                        }
                        Err(err) => {
                            self.cache_mut(provider).search_error = Some(err);
                        }
                    }
                    self.rebuild_pooled_search();
                }
                BgEvent::CollectionLoaded {
                    seq,
                    epoch,
                    provider,
                    browse_id,
                    result,
                } => {
                    if epoch != self.provider_epoch(provider)
                        || (provider == MusicProvider::Spotify && !self.spotify_authenticated)
                    {
                        continue;
                    }
                    match result {
                        Ok(mut detail) => {
                            if detail.browse_id.trim().is_empty() {
                                detail.browse_id = browse_id;
                            }
                            self.store_cached_collection(&detail);
                            if seq == self.collection_seq {
                                self.is_loading_collection = false;
                                self.is_loading_artist_more_tracks = false;
                                self.collection_error = None;
                                let urls = collect_collection_artwork(&detail);
                                self.artwork.request_urls_high(urls);
                                if detail.provider == MusicProvider::YouTubeMusic {
                                    self.prewarm_visible_tracks(
                                        detail.tracks.iter().map(|t| t.video_id.clone()),
                                    );
                                }
                                self.active_collection_provider = Some(detail.provider);
                                self.active_collection_id = Some(detail.browse_id.clone());
                                self.active_collection_kind = Some(detail.kind);
                                self.collection = Some(detail);
                            }
                        }
                        Err(err) => {
                            let _ = browse_id;
                            if seq == self.collection_seq {
                                self.is_loading_collection = false;
                                self.is_loading_artist_more_tracks = false;
                                self.collection_error = Some(err);
                            }
                        }
                    }
                }
                BgEvent::ArtistMoreTracksLoaded {
                    seq,
                    epoch,
                    artist_browse_id,
                    result,
                } => {
                    if epoch != self.provider_epoch(MusicProvider::YouTubeMusic) {
                        continue;
                    }
                    match result {
                        Ok(more_tracks) => {
                            if seq == self.collection_seq {
                                self.is_loading_artist_more_tracks = false;
                            }
                            let target_key = collection_cache_key(
                                MusicProvider::YouTubeMusic,
                                &artist_browse_id,
                                BrowseKind::Artist,
                            );
                            let mut active_added: Option<(
                                Vec<String>,
                                Vec<String>,
                                CollectionDetail,
                            )> = None;
                            if !self.is_loading_collection
                                && let Some(ref mut detail) = self.collection
                                && detail.kind == BrowseKind::Artist
                                && collection_cache_key(
                                    detail.provider,
                                    &detail.browse_id,
                                    detail.kind,
                                ) == target_key
                            {
                                let added =
                                    merge_artist_more_tracks(detail, more_tracks.clone());
                                let urls: Vec<String> = added
                                    .iter()
                                    .filter_map(|t| t.thumbnail_url.clone())
                                    .collect();
                                let video_ids: Vec<String> =
                                    added.into_iter().map(|t| t.video_id).collect();
                                active_added = Some((urls, video_ids, detail.clone()));
                            }
                            if let Some((urls, video_ids, detail_snapshot)) = active_added {
                                self.is_loading_artist_more_tracks = false;
                                self.artwork.request_urls_high(urls);
                                self.prewarm_visible_tracks(video_ids);
                                self.store_cached_collection(&detail_snapshot);
                            } else if let Some((_, cached)) = self
                                .collection_cache
                                .iter_mut()
                                .find(|(k, _)| *k == target_key)
                            {
                                let _ = merge_artist_more_tracks(cached, more_tracks.clone());
                            }
                            for snap in self.nav_history.iter_mut().chain(self.nav_forward.iter_mut()) {
                                if let Some(ref mut snap_detail) = snap.collection
                                    && snap_detail.kind == BrowseKind::Artist
                                    && collection_cache_key(
                                        snap_detail.provider,
                                        &snap_detail.browse_id,
                                        snap_detail.kind,
                                    ) == target_key
                                {
                                    let _ = merge_artist_more_tracks(
                                        snap_detail,
                                        more_tracks.clone(),
                                    );
                                }
                            }
                        }
                        Err(_err) => {
                            if seq == self.collection_seq {
                                self.is_loading_artist_more_tracks = false;
                                if self.collection.as_ref().is_some_and(|d| d.tracks.len() <= 5) {
                                    self.artist_top_songs_expanded = false;
                                }
                            }
                        }
                    }
                }
                BgEvent::LibraryLoaded {
                    provider,
                    epoch,
                    seq,
                    result,
                } => {
                    if epoch != self.provider_epoch(provider)
                        || !self.is_provider_authenticated(provider)
                        || self.cache(provider).library_seq != seq
                    {
                        continue;
                    }
                    self.cache_mut(provider).is_loading_library = false;
                    match result {
                        Ok(library) => {
                            let urls = collect_library_artwork(&library);
                            self.artwork.request_urls(urls);
                            if provider == MusicProvider::YouTubeMusic {
                                self.prewarm_visible_tracks(
                                    library.liked_songs.iter().map(|t| t.video_id.clone()),
                                );
                            }
                            let cache = self.cache_mut(provider);
                            cache.library_error = None;
                            cache.has_loaded_library = true;
                            cache.library = library;
                            if provider == MusicProvider::YouTubeMusic {
                                self.refresh_ytm_session_expired_on_success();
                            }
                        }
                        Err(err) => {
                            if provider == MusicProvider::YouTubeMusic
                                && self.auth.is_some()
                                && innertube::is_session_expired_error(&err)
                            {
                                self.ytm_session_expired = true;
                            }
                            self.cache_mut(provider).library_error = Some(err);
                        }
                    }
                    self.rebuild_pooled_library();
                }
                BgEvent::HistoryLoaded {
                    provider,
                    epoch,
                    seq,
                    result,
                } => {
                    if epoch != self.provider_epoch(provider)
                        || !self.is_provider_authenticated(provider)
                        || self.cache(provider).history_seq != seq
                    {
                        continue;
                    }
                    self.cache_mut(provider).is_loading_history = false;
                    match result {
                        Ok(sections) => {
                            let urls = collect_history_artwork(&sections);
                            self.artwork.request_urls(urls);
                            if provider == MusicProvider::YouTubeMusic {
                                let prewarm_ids = collect_history_track_ids(&sections);
                                self.prewarm_visible_tracks(prewarm_ids);
                            }
                            let cache = self.cache_mut(provider);
                            cache.history_error = None;
                            cache.has_loaded_cloud_history = true;
                            cache.cloud_history = sections;
                            if provider == MusicProvider::YouTubeMusic {
                                self.refresh_ytm_session_expired_on_success();
                            }
                        }
                        Err(err) => {
                            if provider == MusicProvider::YouTubeMusic
                                && self.auth.is_some()
                                && innertube::is_session_expired_error(&err)
                            {
                                self.ytm_session_expired = true;
                            }
                            self.cache_mut(provider).history_error = Some(err);
                        }
                    }
                    self.rebuild_merged_history();
                }
                BgEvent::UpNextLoaded {
                    queue_seq,
                    seed_provider,
                    seed_video_id,
                    result,
                } => {
                    if queue_seq != self.queue_seq {
                        continue;
                    }
                    let still_on_seed = self
                        .current_track()
                        .is_some_and(|t| t.provider == seed_provider && t.video_id == seed_video_id);
                    if !still_on_seed {
                        continue;
                    }
                    if let Ok(up_next) = result {
                        let existing: HashSet<(MusicProvider, String)> = self
                            .queue
                            .iter()
                            .map(|t| (t.provider, t.video_id.clone()))
                            .collect();
                        let mut new_urls = Vec::new();
                        let mut new_tracks = Vec::new();
                        for track in up_next {
                            if !existing.contains(&(track.provider, track.video_id.clone())) {
                                if let Some(ref url) = track.thumbnail_url {
                                    new_urls.push(url.clone());
                                }
                                new_tracks.push(track);
                            }
                        }
                        if !new_tracks.is_empty() {
                            let at = self.queue.len();
                            self.insert_queue_entries(at, new_tracks, &QueueOrigin::Radio);
                        }
                        self.sync_current_track_source();
                        if !new_urls.is_empty() {
                            self.artwork.request_urls(new_urls);
                        }
                        self.prefetch_next_track();
                    }
                }
                BgEvent::LikeUpdated {
                    provider,
                    epoch,
                    video_id,
                    liked,
                    previous_track,
                    result,
                } => {
                    if epoch != self.provider_epoch(provider)
                        || !self.is_provider_authenticated(provider)
                    {
                        continue;
                    }
                    if let Err(err) = result {
                        self.apply_like_locally(provider, &video_id, !liked, previous_track);
                        match provider {
                            MusicProvider::YouTubeMusic => {
                                if self.auth.is_some()
                                    && innertube::is_session_expired_error(&err)
                                {
                                    self.ytm_session_expired = true;
                                }
                                self.auth_status_notice = Some(err);
                            }
                            MusicProvider::Spotify => {
                                self.show_toast(
                                    "spotify-like-error",
                                    "Could not update Spotify like",
                                    Some(err),
                                    ToastTone::Neutral,
                                    tx,
                                );
                            }
                        }
                    }
                }
                BgEvent::ClipboardTrackLoaded {
                    seq,
                    provider,
                    video_id,
                    result,
                } => {
                    let matches = self.clipboard_offer.as_ref().is_some_and(|o| {
                        o.seq == seq
                            && o.target.provider() == provider
                            && o.target.video_id() == Some(video_id.as_str())
                    });
                    if !matches {
                        continue;
                    }
                    match result {
                        Ok(track) => {
                            if let Some(ref url) = track.thumbnail_url {
                                self.artwork.request_url_high(url);
                            }
                            if let Some(ref mut offer) = self.clipboard_offer {
                                offer.track = Some(track);
                                offer.status = ClipboardOfferStatus::Ready;
                            }
                        }
                        Err(err) => {
                            if let Some(ref mut offer) = self.clipboard_offer {
                                offer.status = ClipboardOfferStatus::Error(err);
                            }
                        }
                    }
                }
                BgEvent::ClipboardPlaylistLoaded {
                    seq,
                    provider,
                    playlist_id,
                    result,
                } => {
                    let matches = self.clipboard_offer.as_ref().is_some_and(|o| {
                        o.seq == seq
                            && o.target.provider() == provider
                            && o.target.playlist_id() == Some(playlist_id.as_str())
                    });
                    if !matches {
                        continue;
                    }
                    match result {
                        Ok(playlist) => {
                            if let Some(ref url) = playlist.thumbnail_url {
                                self.artwork.request_url_high(url);
                            } else if let Some(url) =
                                playlist.tracks.first().and_then(|t| t.thumbnail_url.as_ref())
                            {
                                self.artwork.request_url_high(url);
                            }
                            if let Some(ref mut offer) = self.clipboard_offer {
                                offer.playlist = Some(playlist);
                                offer.status = ClipboardOfferStatus::Ready;
                            }
                        }
                        Err(err) => {
                            if let Some(ref mut offer) = self.clipboard_offer {
                                offer.status = ClipboardOfferStatus::Error(err);
                            }
                        }
                    }
                }
                BgEvent::PlaylistCreated {
                    seq,
                    provider,
                    epoch,
                    seed_track,
                    open_after,
                    result,
                } => {
                    if epoch != self.provider_epoch(provider)
                        || !self.is_provider_authenticated(provider)
                    {
                        continue;
                    }
                    match result {
                        Ok(summary) => {
                            if seq == self.playlist_op_seq && self.create_playlist_modal.is_some() {
                                self.create_playlist_modal = None;
                                self.create_playlist_title_input.clear();
                                self.create_playlist_description_input.clear();
                                tx.blur();
                            }
                            let browse_id = summary.browse_id.clone();
                            let title = summary.title.clone();
                            self.upsert_playlist_front(provider, summary.clone());
                            self.invalidate_collection_cache_entry(provider, &browse_id);
                            self.show_toast(
                                "playlist-created",
                                format!("Created playlist \"{title}\""),
                                seed_track
                                    .as_ref()
                                    .map(|t| format!("Added \"{}\"", t.title)),
                                ToastTone::Success,
                                tx,
                            );
                            if open_after && seq == self.playlist_op_seq {
                                self.open_browse_summary(&summary);
                            }
                            self.load_library_for(provider);
                        }
                        Err(err) => {
                            if provider == MusicProvider::YouTubeMusic
                                && self.auth.is_some()
                                && innertube::is_session_expired_error(&err)
                            {
                                self.ytm_session_expired = true;
                            }
                            if seq == self.playlist_op_seq
                                && let Some(ref mut modal) = self.create_playlist_modal
                            {
                                modal.is_submitting = false;
                                modal.error = Some(err);
                            } else {
                                self.show_toast(
                                    "playlist-create-error",
                                    "Failed to create playlist",
                                    Some(err),
                                    ToastTone::Danger,
                                    tx,
                                );
                            }
                        }
                    }
                }
                BgEvent::PlaylistTracksAdded {
                    seq,
                    provider,
                    epoch,
                    playlist_browse_id,
                    playlist_title,
                    track_title,
                    result,
                } => {
                    if epoch != self.provider_epoch(provider)
                        || !self.is_provider_authenticated(provider)
                    {
                        continue;
                    }
                    match result {
                        Ok(_) => {
                            if seq == self.playlist_op_seq && self.add_to_playlist_modal.is_some() {
                                self.add_to_playlist_modal = None;
                                self.add_to_playlist_filter_input.clear();
                                tx.blur();
                            }
                            self.invalidate_collection_cache_entry(provider, &playlist_browse_id);
                            if let Some(active_id) =
                                self.active_playlist_id_if_matches(provider, &playlist_browse_id)
                            {
                                self.collection_seq = self.collection_seq.wrapping_add(1);
                                self.spawn_collection_fetch(
                                    provider,
                                    active_id,
                                    BrowseKind::Playlist,
                                );
                            }
                            self.show_toast(
                                "playlist-track-added",
                                format!("Added to \"{playlist_title}\""),
                                Some(track_title),
                                ToastTone::Success,
                                tx,
                            );
                            self.load_library_for(provider);
                        }
                        Err(err) => {
                            if provider == MusicProvider::YouTubeMusic
                                && self.auth.is_some()
                                && innertube::is_session_expired_error(&err)
                            {
                                self.ytm_session_expired = true;
                            }
                            if seq == self.playlist_op_seq
                                && let Some(ref mut modal) = self.add_to_playlist_modal
                            {
                                modal.submitting_playlist_id = None;
                                modal.error = Some(err);
                            } else {
                                self.show_toast(
                                    "playlist-add-error",
                                    "Failed to add to playlist",
                                    Some(err),
                                    ToastTone::Danger,
                                    tx,
                                );
                            }
                        }
                    }
                }
                BgEvent::PlaylistTrackRemoved {
                    seq,
                    provider,
                    epoch,
                    playlist_browse_id,
                    track_title,
                    previous_detail,
                    result,
                } => {
                    if epoch != self.provider_epoch(provider)
                        || !self.is_provider_authenticated(provider)
                    {
                        continue;
                    }
                    match result {
                        Ok(_) => {
                            self.invalidate_collection_cache_entry(provider, &playlist_browse_id);
                            if provider == MusicProvider::Spotify
                                && let Some(active_id) =
                                    self.active_playlist_id_if_matches(provider, &playlist_browse_id)
                            {
                                self.collection_seq = self.collection_seq.wrapping_add(1);
                                self.spawn_collection_fetch(
                                    provider,
                                    active_id,
                                    BrowseKind::Playlist,
                                );
                            }
                            self.show_toast(
                                "playlist-track-removed",
                                "Removed from playlist",
                                Some(track_title),
                                ToastTone::Neutral,
                                tx,
                            );
                            self.load_library_for(provider);
                        }
                        Err(err) => {
                            if provider == MusicProvider::YouTubeMusic
                                && self.auth.is_some()
                                && innertube::is_session_expired_error(&err)
                            {
                                self.ytm_session_expired = true;
                            }
                            if let Some(active_id) =
                                self.active_playlist_id_if_matches(provider, &playlist_browse_id)
                            {
                                if seq == self.playlist_op_seq
                                    && let Some(prev) = previous_detail
                                {
                                    self.collection = Some(prev);
                                } else {
                                    self.collection_seq = self.collection_seq.wrapping_add(1);
                                    self.spawn_collection_fetch(
                                        provider,
                                        active_id,
                                        BrowseKind::Playlist,
                                    );
                                }
                            }
                            self.show_toast(
                                "playlist-remove-error",
                                "Failed to remove track",
                                Some(err),
                                ToastTone::Danger,
                                tx,
                            );
                        }
                    }
                }
            }
        }

        let artwork_changed = self.artwork.poll();
        if artwork_changed {
            changed = true;
        }

        if !self.is_demo_scene {
            if let Some(synced) = self.audio.take_synced_cookies()
                && self.apply_webkit_synced_cookies(synced, tx)
            {
                changed = true;
            }

            let mut had_route_pause_notice = false;
            if let Some(notice) = self.audio.take_route_pause_notice() {
                self.show_toast("audio-route-pause", notice, None, ToastTone::Neutral, tx);
                had_route_pause_notice = true;
                changed = true;
            }

            let snap = self.audio.snapshot();
            let pos_changed = (snap.position_secs - self.last_poll_position).abs() >= 0.25;
            let meta_changed = snap.status != self.playback.status
                || snap.provider != self.playback.provider
                || snap.track_id != self.playback.track_id
                || (snap.duration_secs - self.playback.duration_secs).abs() >= 0.25
                || (snap.volume - self.playback.volume).abs() >= 0.005
                || snap.is_muted != self.playback.is_muted
                || snap.error != self.playback.error
                || snap.codec != self.playback.codec
                || snap.bitrate_kbps != self.playback.bitrate_kbps;

            if pos_changed || meta_changed {
                self.playback = snap;
                self.last_poll_position = self.playback.position_secs;
                changed = true;
            }

            let next_outputs = self.audio.outputs_snapshot();
            if next_outputs != self.outputs {
                self.outputs = next_outputs;
                changed = true;
            }

            let mut track_ended_handled = false;
            if let Some(ended_id) = self.audio.take_track_ended()
                && self.handle_track_ended(&ended_id)
            {
                track_ended_handled = true;
                changed = true;
            }

            if artwork_changed
                || pos_changed
                || meta_changed
                || track_ended_handled
                || had_route_pause_notice
            {
                self.sync_now_playing();
            }

            self.poll_webkit_prebuffers(Instant::now(), Some(tx));

            if matches!(
                self.playback.status,
                PlaybackStatus::Playing | PlaybackStatus::Buffering
            ) {
                tx.wake_after(Duration::from_millis(100));
            }
        }

        if !self.toasts.entries().is_empty()
            && !self.is_demo_scene
            && self.step_toast_event(ToastEvent::Tick { now: tx.clock() }, tx)
        {
            tx.animated();
            changed = true;
        }

        if let Some((_, started)) = &self.hovered_inline_nav {
            let elapsed = started.elapsed();
            if elapsed >= INLINE_NAV_HOVER_ARM_DELAY {
                if !self.inline_nav_armed_notified {
                    self.inline_nav_armed_notified = true;
                    tx.instant();
                    changed = true;
                }
            } else {
                let remaining = INLINE_NAV_HOVER_ARM_DELAY
                    .saturating_sub(elapsed)
                    .max(Duration::from_millis(1));
                tx.wake_after_key(INLINE_NAV_HOVER_WAKE_KEY, remaining);
            }
        }

        changed
    }

    pub fn open_context_menu(&mut self, target: ContextMenuTarget, point: PointerPress) {
        self.clear_inline_nav_hover();
        self.context_menu = Some(ContextMenuState { target, point });
    }

    pub fn close_context_menu(&mut self) {
        self.context_menu = None;
    }

    pub fn set_hovered_share_target(
        &mut self,
        slot_key: impl Into<String>,
        target: ShareTarget,
        inside: bool,
    ) {
        let slot_key = slot_key.into();
        if inside {
            self.hovered_share_target = Some((slot_key, target));
        } else if self
            .hovered_share_target
            .as_ref()
            .is_some_and(|(k, _)| k == &slot_key)
        {
            self.hovered_share_target = None;
        }
    }

    pub fn hovered_share_target(&self) -> Option<&ShareTarget> {
        self.hovered_share_target.as_ref().map(|(_, t)| t)
    }

    pub fn set_inline_nav_hover(&mut self, key: String, is_hovered: bool) {
        if is_hovered {
            if self
                .hovered_inline_nav
                .as_ref()
                .is_some_and(|(k, _)| k == &key)
            {
                return;
            }
            self.hovered_inline_nav = Some((key, Instant::now()));
            self.inline_nav_armed_notified = false;
        } else if self
            .hovered_inline_nav
            .as_ref()
            .is_some_and(|(k, _)| k == &key)
        {
            self.hovered_inline_nav = None;
            self.inline_nav_armed_notified = false;
        }
    }

    pub fn is_inline_nav_armed(&self, key: &str) -> bool {
        self.hovered_inline_nav
            .as_ref()
            .is_some_and(|(k, started)| k == key && started.elapsed() >= INLINE_NAV_HOVER_ARM_DELAY)
    }

    pub fn is_inline_nav_visually_armed(&self, key: &str) -> bool {
        self.inline_nav_armed_notified && self.is_inline_nav_armed(key)
    }

    pub fn clear_inline_nav_hover(&mut self) {
        self.hovered_inline_nav = None;
        self.inline_nav_armed_notified = false;
    }

    pub fn handle_inline_nav_hover_change(&mut self, key: String, is_hovered: bool, tx: &mut Tx) {
        let prev_visual_armed_key = if self.inline_nav_armed_notified {
            self.hovered_inline_nav.as_ref().map(|(k, _)| k.clone())
        } else {
            None
        };
        self.set_inline_nav_hover(key, is_hovered);
        if let Some((_, started)) = &self.hovered_inline_nav {
            let elapsed = started.elapsed();
            if elapsed < INLINE_NAV_HOVER_ARM_DELAY {
                let remaining = INLINE_NAV_HOVER_ARM_DELAY
                    .saturating_sub(elapsed)
                    .max(Duration::from_millis(1));
                tx.wake_after_key(INLINE_NAV_HOVER_WAKE_KEY, remaining);
            } else {
                self.inline_nav_armed_notified = true;
                tx.cancel_wake(INLINE_NAV_HOVER_WAKE_KEY);
            }
        } else {
            tx.cancel_wake(INLINE_NAV_HOVER_WAKE_KEY);
        }
        let next_visual_armed_key = if self.inline_nav_armed_notified {
            self.hovered_inline_nav.as_ref().map(|(k, _)| k.clone())
        } else {
            None
        };
        if prev_visual_armed_key == next_visual_armed_key {
            tx.live_only();
        } else {
            tx.instant();
        }
    }

    pub fn clear_inline_nav_hover_with_tx(&mut self, tx: &mut Tx) -> bool {
        let was_visually_armed = self.inline_nav_armed_notified;
        self.clear_inline_nav_hover();
        tx.cancel_wake(INLINE_NAV_HOVER_WAKE_KEY);
        was_visually_armed
    }

    pub fn is_track_liked_for(
        &self,
        provider: MusicProvider,
        video_id: &str,
        fallback: bool,
    ) -> bool {
        if self
            .cache(provider)
            .library
            .liked_songs
            .iter()
            .any(|t| t.video_id == video_id)
            || self
                .library
                .liked_songs
                .iter()
                .any(|t| t.provider == provider && t.video_id == video_id)
        {
            return true;
        }
        self.find_known_track_for(provider, video_id)
            .map_or(fallback, |t| t.is_liked)
    }

    #[allow(dead_code)]
    pub fn is_track_liked(&self, video_id: &str, fallback: bool) -> bool {
        self.is_track_liked_for(self.active_provider, video_id, fallback)
    }

    pub fn show_toast(
        &mut self,
        key: impl Into<String>,
        title: impl Into<String>,
        subtitle: Option<String>,
        tone: ToastTone,
        tx: &mut Tx,
    ) {
        const TOAST_DURATION_SECS: f64 = 1.8;
        let _ = self.step_toast_event(
            ToastEvent::Shown {
                key: key.into(),
                options: ToastMessage {
                    title: title.into(),
                    subtitle,
                    tone,
                },
                secs: Some(TOAST_DURATION_SECS),
                now: tx.clock(),
            },
            tx,
        );
    }

    pub fn step_toast_event(&mut self, event: ToastEvent<ToastMessage>, tx: &mut Tx) -> bool {
        let effects = self.toasts.step(event);
        let mut closed_any = false;
        for effect in effects {
            match effect {
                ToastEffect::WakeAt(due) => tx.wake_at(due),
                ToastEffect::Closed(_) => closed_any = true,
                ToastEffect::Pulse(_) => {}
            }
        }
        closed_any
    }

    pub fn copy_share_target(
        &mut self,
        target: &ShareTarget,
        show_title: bool,
        tx: &mut Tx,
    ) -> bool {
        let Some(url) = target.share_url() else {
            return false;
        };
        self.last_self_copied_dedupe_key =
            clipboard_offer::parse_media_url(&url).map(|t| t.dedupe_key());
        tx.copy(url);
        let subtitle = if show_title && !target.title().trim().is_empty() {
            Some(target.title().to_string())
        } else {
            None
        };
        self.show_toast("copy-link", "Link copied", subtitle, ToastTone::Success, tx);
        true
    }

    pub fn check_clipboard_on_hover_or_focus(&mut self, tx: &mut Tx) {
        if self.is_demo_scene
            || self.accounts_modal_open
            || self.theme_picker_open
            || self.eq_panel_open
            || self.speaker_picker_open
            || self.create_playlist_modal.is_some()
            || self.add_to_playlist_modal.is_some()
            || self.clipboard_read_in_flight
        {
            return;
        }
        let rev = rune::clipboard::revision();
        if rev.is_some() && rev == self.last_checked_clipboard_rev {
            return;
        }
        self.clipboard_read_in_flight = true;
        tx.read_clipboard(move |s: &mut AppState, content, tx| {
            s.handle_clipboard_read(content.text(), rev, false, tx);
        });
    }

    pub fn paste_clipboard_shortcut(&mut self, tx: &mut Tx) {
        if self.clipboard_read_in_flight {
            self.pending_explicit_paste = true;
            return;
        }
        self.clipboard_read_in_flight = true;
        let rev = rune::clipboard::revision();
        tx.read_clipboard(move |s: &mut AppState, content, tx| {
            s.handle_clipboard_read(content.text(), rev, true, tx);
        });
    }

    fn handle_clipboard_read(
        &mut self,
        raw_text: &str,
        rev: Option<u64>,
        mut explicit_paste: bool,
        tx: &mut Tx,
    ) {
        self.clipboard_read_in_flight = false;
        if std::mem::take(&mut self.pending_explicit_paste) {
            explicit_paste = true;
        }

        if !explicit_paste
            && (self.is_demo_scene
                || self.accounts_modal_open
                || self.theme_picker_open
                || self.eq_panel_open
                || self.speaker_picker_open
                || self.create_playlist_modal.is_some()
                || self.add_to_playlist_modal.is_some())
        {
            return;
        }

        self.last_checked_clipboard_rev = rune::clipboard::revision().or(rev);

        let Some(target) = clipboard_offer::parse_media_url(raw_text) else {
            self.last_self_copied_dedupe_key = None;
            self.last_dismissed_clipboard_key = None;
            if explicit_paste {
                self.show_toast(
                    "clipboard-none",
                    "No YouTube or Spotify link in clipboard",
                    None,
                    ToastTone::Neutral,
                    tx,
                );
            }
            return;
        };

        let key = target.dedupe_key();
        if self
            .last_self_copied_dedupe_key
            .as_deref()
            .is_some_and(|k| k != key)
        {
            self.last_self_copied_dedupe_key = None;
        }
        if self
            .last_dismissed_clipboard_key
            .as_deref()
            .is_some_and(|k| k != key)
        {
            self.last_dismissed_clipboard_key = None;
        }

        if !explicit_paste {
            if self.last_self_copied_dedupe_key.as_deref() == Some(key.as_str()) {
                return;
            }
            if self.last_dismissed_clipboard_key.as_deref() == Some(key.as_str()) {
                return;
            }
            if self
                .clipboard_offer
                .as_ref()
                .is_some_and(|o| o.target.dedupe_key() == key)
            {
                return;
            }
            if self.current_track().is_some_and(|t| {
                t.provider == target.provider() && target.video_id() == Some(t.video_id.as_str())
            }) {
                return;
            }
        }

        self.open_media_target_offer(target, explicit_paste, tx);
    }

    fn open_media_target_offer(
        &mut self,
        target: ClipboardMediaTarget,
        explicit: bool,
        tx: &mut Tx,
    ) {
        self.context_menu = None;
        let _ = self.clear_inline_nav_hover_with_tx(tx);
        self.compact_sidebar_open = false;
        self.close_create_playlist_modal();
        self.close_add_to_playlist_modal();
        if self.theme_picker_open {
            self.close_theme_picker();
        }
        if self.accounts_modal_open {
            self.close_accounts_modal();
        }
        self.eq_panel_open = false;
        self.speaker_picker_open = false;

        if explicit {
            tx.instant();
        }

        self.clipboard_offer_seq = self.clipboard_offer_seq.wrapping_add(1);
        let seq = self.clipboard_offer_seq;
        self.clipboard_offer = Some(ClipboardOfferState {
            target: target.clone(),
            status: ClipboardOfferStatus::Loading,
            track: None,
            playlist: None,
            seq,
        });

        match target {
            ClipboardMediaTarget::Track {
                provider: MusicProvider::YouTubeMusic,
                video_id,
                playlist_id,
                ..
            } => {
                self.prewarm_clipboard_track(&video_id, tx);
                let bg_tx = self.bg_tx.clone();
                let waker = self.waker.clone();
                let vid = video_id.clone();
                let spawn_res = thread::Builder::new()
                    .name("ytm-clip-track".to_string())
                    .spawn(move || {
                        let mut result = crate::audio::fetch_track_metadata_fast(&vid);
                        if let Ok(ref mut track) = result
                            && track.playlist_id.is_none()
                        {
                            track.playlist_id = playlist_id;
                        }
                        let _ = bg_tx.send(BgEvent::ClipboardTrackLoaded {
                            seq,
                            provider: MusicProvider::YouTubeMusic,
                            video_id: vid,
                            result,
                        });
                        wake_ui(&waker);
                    });
                if let Err(err) = spawn_res {
                    let _ = self.bg_tx.send(BgEvent::ClipboardTrackLoaded {
                        seq,
                        provider: MusicProvider::YouTubeMusic,
                        video_id,
                        result: Err(format!("Failed to load track metadata: {err}")),
                    });
                    wake_ui(&self.waker);
                }
            }
            ClipboardMediaTarget::Track {
                provider: MusicProvider::Spotify,
                video_id,
                ..
            } => {
                let spotify = self.spotify.clone();
                let bg_tx = self.bg_tx.clone();
                let waker = self.waker.clone();
                let vid = video_id.clone();
                let spawn_res = thread::Builder::new()
                    .name("spotify-clip-track".to_string())
                    .spawn(move || {
                        let result = spotify.fetch_track_metadata(&vid);
                        let _ = bg_tx.send(BgEvent::ClipboardTrackLoaded {
                            seq,
                            provider: MusicProvider::Spotify,
                            video_id: vid,
                            result,
                        });
                        wake_ui(&waker);
                    });
                if let Err(err) = spawn_res {
                    let _ = self.bg_tx.send(BgEvent::ClipboardTrackLoaded {
                        seq,
                        provider: MusicProvider::Spotify,
                        video_id,
                        result: Err(format!("Failed to load Spotify track metadata: {err}")),
                    });
                    wake_ui(&self.waker);
                }
            }
            ClipboardMediaTarget::Playlist {
                provider: MusicProvider::YouTubeMusic,
                playlist_id,
                ..
            } => {
                let creds = self.auth.clone();
                let bg_tx = self.bg_tx.clone();
                let waker = self.waker.clone();
                let pid = playlist_id.clone();
                let browse_id = if playlist_id.starts_with("VL") {
                    playlist_id.clone()
                } else {
                    format!("VL{playlist_id}")
                };
                let spawn_res = thread::Builder::new()
                    .name("ytm-clip-playlist".to_string())
                    .spawn(move || {
                        let client = InnerTubeClient::new(creds);
                        let result = client.browse_collection(&browse_id);
                        let _ = bg_tx.send(BgEvent::ClipboardPlaylistLoaded {
                            seq,
                            provider: MusicProvider::YouTubeMusic,
                            playlist_id: pid,
                            result,
                        });
                        wake_ui(&waker);
                    });
                if let Err(err) = spawn_res {
                    let _ = self.bg_tx.send(BgEvent::ClipboardPlaylistLoaded {
                        seq,
                        provider: MusicProvider::YouTubeMusic,
                        playlist_id,
                        result: Err(format!("Failed to load playlist metadata: {err}")),
                    });
                    wake_ui(&self.waker);
                }
            }
            ClipboardMediaTarget::Playlist {
                provider: MusicProvider::Spotify,
                playlist_id,
                kind,
                ..
            } => {
                let spotify = self.spotify.clone();
                let bg_tx = self.bg_tx.clone();
                let waker = self.waker.clone();
                let pid = playlist_id.clone();
                let spawn_res = thread::Builder::new()
                    .name("spotify-clip-collection".to_string())
                    .spawn(move || {
                        let result = spotify.browse_collection(&pid, kind);
                        let _ = bg_tx.send(BgEvent::ClipboardPlaylistLoaded {
                            seq,
                            provider: MusicProvider::Spotify,
                            playlist_id: pid,
                            result,
                        });
                        wake_ui(&waker);
                    });
                if let Err(err) = spawn_res {
                    let _ = self.bg_tx.send(BgEvent::ClipboardPlaylistLoaded {
                        seq,
                        provider: MusicProvider::Spotify,
                        playlist_id,
                        result: Err(format!("Failed to load Spotify collection metadata: {err}")),
                    });
                    wake_ui(&self.waker);
                }
            }
        }
    }

    pub fn dismiss_clipboard_offer(&mut self) {
        if let Some(offer) = self.clipboard_offer.take() {
            self.last_dismissed_clipboard_key = Some(offer.target.dedupe_key());
        }
    }

    fn clipboard_offer_track(offer: &ClipboardOfferState) -> Option<Track> {
        if let Some(ref track) = offer.track {
            return Some(track.clone());
        }
        match &offer.target {
            ClipboardMediaTarget::Track {
                provider,
                video_id,
                playlist_id,
                ..
            } => {
                let (title, artist) = match provider {
                    MusicProvider::YouTubeMusic => (
                        format!("YouTube Track ({video_id})"),
                        "YouTube Music".to_string(),
                    ),
                    MusicProvider::Spotify => {
                        (format!("Spotify Track ({video_id})"), "Spotify".to_string())
                    }
                };
                Some(Track {
                    provider: *provider,
                    video_id: video_id.clone(),
                    title,
                    artist,
                    artist_browse_id: None,
                    album: None,
                    album_browse_id: None,
                    duration_text: None,
                    duration_secs: None,
                    thumbnail_url: None,
                    playlist_id: playlist_id.clone(),
                    set_video_id: None,
                    is_liked: false,
                })
            }
            ClipboardMediaTarget::Playlist { .. } => None,
        }
    }

    pub fn accept_clipboard_offer_play_now(&mut self, tx: &mut Tx) {
        let Some(offer) = self.clipboard_offer.take() else {
            return;
        };
        self.last_dismissed_clipboard_key = Some(offer.target.dedupe_key());
        tx.instant();
        match &offer.target {
            ClipboardMediaTarget::Track { .. } => {
                if let Some(track) = Self::clipboard_offer_track(&offer) {
                    self.play_track_with_options_and_source(track, true, QueueOrigin::Clipboard);
                }
            }
            ClipboardMediaTarget::Playlist {
                provider,
                playlist_id,
                kind,
                ..
            } => {
                if let Some(playlist) = offer.playlist
                    && !playlist.tracks.is_empty()
                {
                    self.play_tracks_from_with_source(
                        playlist.tracks,
                        0,
                        QueueOrigin::Clipboard,
                    );
                } else {
                    let browse_id = match provider {
                        MusicProvider::Spotify => playlist_id.clone(),
                        MusicProvider::YouTubeMusic => {
                            if playlist_id.starts_with("VL") {
                                playlist_id.clone()
                            } else {
                                format!("VL{playlist_id}")
                            }
                        }
                    };
                    self.open_collection_for(*provider, browse_id, *kind);
                }
            }
        }
    }

    pub fn accept_clipboard_offer_play_next(&mut self, tx: &mut Tx) {
        let Some(offer) = self.clipboard_offer.take() else {
            return;
        };
        self.last_dismissed_clipboard_key = Some(offer.target.dedupe_key());
        if let Some(track) = Self::clipboard_offer_track(&offer) {
            let started = self.play_next_with_source(track.clone(), QueueOrigin::Clipboard);
            if !started {
                self.show_toast(
                    "play-next",
                    "Playing next",
                    Some(track.title),
                    ToastTone::Neutral,
                    tx,
                );
            }
        }
    }

    pub fn accept_clipboard_offer_add_queue(&mut self, tx: &mut Tx) {
        let Some(offer) = self.clipboard_offer.take() else {
            return;
        };
        self.last_dismissed_clipboard_key = Some(offer.target.dedupe_key());
        if let Some(track) = Self::clipboard_offer_track(&offer) {
            self.enqueue_track_with_source(track.clone(), QueueOrigin::Clipboard);
            self.show_toast(
                "add-queue",
                "Added to queue",
                Some(track.title),
                ToastTone::Neutral,
                tx,
            );
        }
    }

    pub fn accept_clipboard_offer_open_playlist(&mut self, tx: &mut Tx) {
        let Some(offer) = self.clipboard_offer.take() else {
            return;
        };
        self.last_dismissed_clipboard_key = Some(offer.target.dedupe_key());
        tx.instant();
        if let Some(playlist) = offer.playlist {
            self.context_menu = None;
            self.hovered_share_target = None;
            let _ = self.clear_inline_nav_hover_with_tx(tx);
            self.compact_sidebar_open = false;
            self.push_nav_snapshot();
            if self.active_tab != NavTab::Collection && self.active_tab != NavTab::Queue {
                self.previous_tab = self.active_tab;
            }
            self.collection_seq = self.collection_seq.wrapping_add(1);
            self.active_tab = NavTab::Collection;
            self.active_collection_id = Some(playlist.browse_id.clone());
            self.active_collection_provider = Some(playlist.provider);
            self.active_collection_kind = Some(playlist.kind);
            self.is_loading_collection = false;
            self.collection_error = None;
            self.artist_top_songs_expanded = false;
            self.is_loading_artist_more_tracks = false;
            self.artist_liked_songs_expanded = false;
            self.store_cached_collection(&playlist);
            let urls = collect_collection_artwork(&playlist);
            self.artwork.request_urls_high(urls);
            if playlist.provider == MusicProvider::YouTubeMusic {
                self.prewarm_visible_tracks(playlist.tracks.iter().map(|t| t.video_id.clone()));
            }
            self.collection = Some(playlist);
        } else if let ClipboardMediaTarget::Playlist {
            provider,
            playlist_id,
            kind,
            ..
        } = offer.target
        {
            let browse_id = match provider {
                MusicProvider::Spotify => playlist_id,
                MusicProvider::YouTubeMusic => {
                    if playlist_id.starts_with("VL") {
                        playlist_id
                    } else {
                        format!("VL{playlist_id}")
                    }
                }
            };
            self.open_collection_for(provider, browse_id, kind);
        }
    }

    pub fn copy_quick_link(&mut self, tx: &mut Tx) -> bool {
        let target = if let Some(menu) = self.context_menu.take() {
            menu.target.share_target()
        } else if let Some(hovered) = self.hovered_share_target().cloned() {
            hovered
        } else if let Some(current) = self.current_track() {
            ShareTarget::from_track(current)
        } else {
            return false;
        };
        self.copy_share_target(&target, true, tx)
    }

    pub fn select_tab(&mut self, tab: NavTab) {
        self.context_menu = None;
        self.hovered_track_row_key = None;
        self.hovered_share_target = None;
        self.clear_inline_nav_hover();
        self.compact_sidebar_open = false;
        if tab != NavTab::Collection && tab != NavTab::Queue {
            self.nav_history.clear();
            self.nav_forward.clear();
        }
        if self.active_tab != tab {
            if tab == NavTab::Queue {
                self.push_nav_snapshot();
            }
            if self.active_tab != NavTab::Collection && self.active_tab != NavTab::Queue {
                self.previous_tab = self.active_tab;
            }
            self.active_tab = tab;
            self.search_liked_songs_expanded = false;
            self.artwork.begin_visible_batch();
        }
        if !self.is_demo_scene
            && matches!(
                tab,
                NavTab::LikedSongs | NavTab::Playlists | NavTab::Albums | NavTab::Artists
            )
        {
            for provider in self.connected_providers() {
                if provider == MusicProvider::YouTubeMusic && self.is_resolving_auth {
                    continue;
                }
                let needs_load = !self.is_loading_library_for(provider)
                    && !self.has_loaded_library_for(provider);
                if needs_load {
                    self.load_library_for(provider);
                }
            }
        }
        if !self.is_demo_scene && tab == NavTab::History {
            let urls = collect_history_artwork(&self.history_sections);
            if !urls.is_empty() {
                self.artwork.request_urls(urls);
            }
            for provider in self.connected_providers() {
                if provider == MusicProvider::YouTubeMusic && self.is_resolving_auth {
                    continue;
                }
                let needs_load = {
                    let c = self.cache(provider);
                    !c.is_loading_history && !c.has_loaded_cloud_history
                };
                if needs_load {
                    self.load_history_for(provider);
                }
            }
        }
    }

    pub fn toggle_queue_tab(&mut self) {
        if self.active_tab == NavTab::Queue {
            self.navigate_back();
        } else {
            self.context_menu = None;
            self.hovered_share_target = None;
            self.clear_inline_nav_hover();
            self.compact_sidebar_open = false;
            self.push_nav_snapshot();
            if self.active_tab != NavTab::Collection && self.active_tab != NavTab::Queue {
                self.previous_tab = self.active_tab;
            }
            self.active_tab = NavTab::Queue;
        }
    }

    pub fn load_home(&mut self) {
        self.expanded_home_shelves.clear();
        for provider in self.home_providers() {
            self.load_home_for(provider);
        }
    }

    pub fn load_home_for(&mut self, provider: MusicProvider) {
        if self.is_demo_scene {
            return;
        }
        match provider {
            MusicProvider::YouTubeMusic => {
                if self.is_resolving_auth {
                    return;
                }
            }
            MusicProvider::Spotify => {
                if !self.spotify_authenticated {
                    return;
                }
            }
        }
        let seq = {
            let cache = self.cache_mut(provider);
            cache.home_seq = cache.home_seq.wrapping_add(1);
            cache.is_loading_home = true;
            cache.home_error = None;
            cache.home_seq
        };
        self.rebuild_pooled_home();
        let epoch = self.provider_epoch(provider);
        let tx = self.bg_tx.clone();
        let waker = self.waker.clone();
        match provider {
            MusicProvider::YouTubeMusic => {
                let auth = self.auth.clone();
                thread::spawn(move || {
                    let client = InnerTubeClient::new(auth);
                    let result = client.fetch_home();
                    let _ = tx.send(BgEvent::HomeLoaded {
                        provider,
                        epoch,
                        seq,
                        result,
                    });
                    wake_ui(&waker);
                });
            }
            MusicProvider::Spotify => {
                let spotify = self.spotify.clone();
                thread::spawn(move || {
                    let result = spotify.fetch_home();
                    let _ = tx.send(BgEvent::HomeLoaded {
                        provider,
                        epoch,
                        seq,
                        result,
                    });
                    wake_ui(&waker);
                });
            }
        }
    }

    pub fn load_library(&mut self) {
        for provider in self.connected_providers() {
            self.load_library_for(provider);
        }
    }

    pub fn load_library_for(&mut self, provider: MusicProvider) {
        if self.is_demo_scene || !self.is_provider_authenticated(provider) {
            return;
        }
        if provider == MusicProvider::YouTubeMusic && self.is_resolving_auth {
            return;
        }
        let seq = {
            let cache = self.cache_mut(provider);
            cache.library_seq = cache.library_seq.wrapping_add(1);
            cache.is_loading_library = true;
            cache.library_error = None;
            cache.library_seq
        };
        self.rebuild_pooled_library();
        let epoch = self.provider_epoch(provider);
        #[cfg(test)]
        {
            let _ = (seq, epoch, provider);
        }
        #[cfg(not(test))]
        {
            let tx = self.bg_tx.clone();
            let waker = self.waker.clone();
            match provider {
                MusicProvider::YouTubeMusic => {
                    let auth = self.auth.clone();
                    thread::spawn(move || {
                        let client = InnerTubeClient::new(auth);
                        let result = client.fetch_library();
                        let _ = tx.send(BgEvent::LibraryLoaded {
                            provider,
                            epoch,
                            seq,
                            result,
                        });
                        wake_ui(&waker);
                    });
                }
                MusicProvider::Spotify => {
                    let spotify = self.spotify.clone();
                    thread::spawn(move || {
                        let result = spotify.fetch_library();
                        let _ = tx.send(BgEvent::LibraryLoaded {
                            provider,
                            epoch,
                            seq,
                            result,
                        });
                        wake_ui(&waker);
                    });
                }
            }
        }
    }

    pub fn has_loaded_library_for(&self, provider: MusicProvider) -> bool {
        self.cache(provider).has_loaded_library
    }

    pub fn is_loading_library_for(&self, provider: MusicProvider) -> bool {
        self.cache(provider).is_loading_library
    }

    pub fn history_track_count(&self) -> usize {
        self.history_sections.iter().map(|s| s.tracks.len()).sum()
    }

    #[allow(dead_code)]
    pub fn has_loaded_cloud_history(&self) -> bool {
        self.has_loaded_cloud_history_for(MusicProvider::YouTubeMusic)
    }

    pub fn has_loaded_cloud_history_for(&self, provider: MusicProvider) -> bool {
        self.cache(provider).has_loaded_cloud_history
    }

    pub fn cached_home_for(&self, provider: MusicProvider) -> Option<Vec<HomeShelf>> {
        let shelves = &self.cache(provider).home_shelves;
        (!shelves.is_empty()).then(|| shelves.clone())
    }

    pub fn cached_library_for(&self, provider: MusicProvider) -> LibraryData {
        self.cache(provider).library.clone()
    }

    pub fn history_sections_for(&self, provider: MusicProvider) -> Vec<HistorySection> {
        let filtered_local: Vec<LocalPlayEntry> = self
            .local_history
            .iter()
            .filter(|entry| entry.track.provider == provider)
            .cloned()
            .collect();
        let cloud = &self.cache(provider).cloud_history;
        history::merge_history_sections(&filtered_local, cloud, history::now_epoch_secs())
    }

    fn rebuild_merged_history(&mut self) {
        let ytm_cloud: &[HistorySection] = if self.auth.is_some() {
            &self.ytm_cache.cloud_history
        } else {
            &[]
        };
        let sp_cloud: &[HistorySection] = if self.spotify_authenticated {
            &self.spotify_cache.cloud_history
        } else {
            &[]
        };
        let combined_cloud = merge_cloud_history_sections(ytm_cloud, sp_cloud);
        self.history_sections = history::merge_history_sections(
            &self.local_history,
            &combined_cloud,
            history::now_epoch_secs(),
        );
        let providers = self.connected_providers();
        self.is_loading_history = providers.iter().any(|&p| self.cache(p).is_loading_history);
        self.history_error = if self.history_sections.is_empty() && !self.is_loading_history {
            providers
                .iter()
                .find_map(|&p| self.cache(p).history_error.clone())
        } else {
            None
        };
    }

    fn record_play_to_history(&mut self, track: Track) {
        if self.is_demo_scene {
            return;
        }
        history::record_local_play(&mut self.local_history, track, history::now_epoch_secs());
        self.rebuild_merged_history();
        let _ = history::save_local_history(&self.local_history);
    }

    pub fn load_history(&mut self) {
        for provider in self.connected_providers() {
            self.load_history_for(provider);
        }
    }

    pub fn load_history_for(&mut self, provider: MusicProvider) {
        if self.is_demo_scene || !self.is_provider_authenticated(provider) {
            return;
        }
        if provider == MusicProvider::YouTubeMusic && self.is_resolving_auth {
            return;
        }
        let seq = {
            let cache = self.cache_mut(provider);
            cache.history_seq = cache.history_seq.wrapping_add(1);
            cache.is_loading_history = true;
            cache.history_error = None;
            cache.history_seq
        };
        self.rebuild_merged_history();
        let epoch = self.provider_epoch(provider);
        let tx = self.bg_tx.clone();
        let waker = self.waker.clone();
        match provider {
            MusicProvider::YouTubeMusic => {
                let auth = self.auth.clone();
                thread::spawn(move || {
                    let client = InnerTubeClient::new(auth);
                    let result = client.fetch_history();
                    let _ = tx.send(BgEvent::HistoryLoaded {
                        provider,
                        epoch,
                        seq,
                        result,
                    });
                    wake_ui(&waker);
                });
            }
            MusicProvider::Spotify => {
                let spotify = self.spotify.clone();
                thread::spawn(move || {
                    let result = spotify.fetch_history();
                    let _ = tx.send(BgEvent::HistoryLoaded {
                        provider,
                        epoch,
                        seq,
                        result,
                    });
                    wake_ui(&waker);
                });
            }
        }
    }

    pub fn clear_local_history(&mut self) {
        self.local_history.clear();
        if !self.is_demo_scene {
            let _ = history::clear_local_history();
        }
        self.rebuild_merged_history();
    }

    pub fn submit_search(&mut self) {
        self.search_liked_songs_expanded = false;
        let query = self.search_input.text.trim().to_string();
        if query.is_empty() {
            self.clear_inline_nav_hover();
            self.search_seq = self.search_seq.wrapping_add(1);
            for cache in [&mut self.ytm_cache, &mut self.spotify_cache] {
                cache.search_results = None;
                cache.search_error = None;
                cache.is_searching = false;
            }
            self.search_results = None;
            self.search_error = None;
            self.is_searching = false;
            return;
        }

        self.select_tab(NavTab::Search);
        if self.is_demo_scene {
            return;
        }

        self.search_seq = self.search_seq.wrapping_add(1);
        let seq = self.search_seq;
        let filter = self.search_filter;
        for cache in [&mut self.ytm_cache, &mut self.spotify_cache] {
            cache.search_results = None;
            cache.search_error = None;
            cache.is_searching = false;
        }

        for provider in self.search_providers() {
            {
                let cache = self.cache_mut(provider);
                cache.search_seq = seq;
                cache.is_searching = true;
            }
            let tx = self.bg_tx.clone();
            let waker = self.waker.clone();
            let q = query.clone();
            match provider {
                MusicProvider::YouTubeMusic => {
                    let auth = self.auth.clone();
                    thread::spawn(move || {
                        let client = InnerTubeClient::new(auth);
                        let result = client.search(&q, filter);
                        let _ = tx.send(BgEvent::SearchLoaded {
                            provider,
                            seq,
                            result,
                        });
                        wake_ui(&waker);
                    });
                }
                MusicProvider::Spotify => {
                    let spotify = self.spotify.clone();
                    thread::spawn(move || {
                        let result = spotify.search(&q, filter);
                        let _ = tx.send(BgEvent::SearchLoaded {
                            provider,
                            seq,
                            result,
                        });
                        wake_ui(&waker);
                    });
                }
            }
        }

        self.rebuild_pooled_search();
    }

    pub fn set_search_filter(&mut self, filter: SearchFilter) {
        if self.search_filter == filter {
            return;
        }
        self.clear_inline_nav_hover();
        self.search_filter = filter;
        self.search_liked_songs_expanded = false;
        if !self.search_input.text.trim().is_empty() {
            self.submit_search();
        }
    }

    pub fn run_quick_search(&mut self, query: &str) {
        self.search_input = TextEdit::new(query);
        self.submit_search();
    }

    pub fn clear_search(&mut self) {
        self.clear_inline_nav_hover();
        self.search_input.clear();
        self.search_seq = self.search_seq.wrapping_add(1);
        for cache in [&mut self.ytm_cache, &mut self.spotify_cache] {
            cache.search_results = None;
            cache.search_error = None;
            cache.is_searching = false;
        }
        self.search_results = None;
        self.search_error = None;
        self.is_searching = false;
        self.search_liked_songs_expanded = false;
    }

    pub fn toggle_search_liked_songs_expanded(&mut self) {
        self.clear_inline_nav_hover();
        self.search_liked_songs_expanded = !self.search_liked_songs_expanded;
    }

    pub fn liked_songs_for_artist(
        &self,
        artist_browse_id: Option<(MusicProvider, &str)>,
        artist_name: &str,
    ) -> Vec<Track> {
        artist_match::liked_songs_for_artist(
            &self.library.liked_songs,
            artist_browse_id,
            artist_name,
        )
    }

    pub fn liked_matches_for_search(&self, results: &SearchResults) -> Option<SearchLikedMatches> {
        artist_match::liked_matches_for_search(&self.library.liked_songs, results)
    }

    pub fn is_track_in_list(track: &Track, list: &[Track]) -> bool {
        artist_match::is_track_in_list(track, list)
    }

    fn get_cached_collection(
        &mut self,
        provider: MusicProvider,
        browse_id: &str,
        kind: BrowseKind,
    ) -> Option<CollectionDetail> {
        let key = collection_cache_key(provider, browse_id, kind);
        if key.1.is_empty() {
            return None;
        }
        let pos = self.collection_cache.iter().position(|(k, _)| *k == key)?;
        let entry = self.collection_cache.remove(pos);
        let detail = entry.1.clone();
        self.collection_cache.push(entry);
        Some(detail)
    }

    fn store_cached_collection(&mut self, detail: &CollectionDetail) {
        let key = collection_cache_key(detail.provider, &detail.browse_id, detail.kind);
        if key.1.is_empty() {
            return;
        }
        if let Some(pos) = self.collection_cache.iter().position(|(k, _)| *k == key) {
            self.collection_cache.remove(pos);
        }
        self.collection_cache.push((key, detail.clone()));
        while self.collection_cache.len() > COLLECTION_CACHE_CAPACITY {
            self.collection_cache.remove(0);
        }
    }

    pub fn invalidate_collection_cache_entry(&mut self, provider: MusicProvider, browse_id: &str) {
        let trimmed = browse_id.trim();
        if trimmed.is_empty() {
            return;
        }
        let target_norm = normalized_playlist_id(provider, trimmed);
        let target_playlist_key = collection_cache_key(provider, trimmed, BrowseKind::Playlist);
        self.collection_cache.retain(|((p, key_id), detail)| {
            if *p != provider {
                return true;
            }
            if key_id == trimmed
                || *key_id == target_playlist_key.1
                || detail.browse_id.trim() == trimmed
            {
                return false;
            }
            if detail.kind == BrowseKind::Playlist
                && !target_norm.is_empty()
                && (normalized_playlist_id(provider, key_id) == target_norm
                    || normalized_playlist_id(provider, &detail.browse_id) == target_norm)
            {
                return false;
            }
            true
        });
        for snap in self.nav_history.iter_mut().chain(self.nav_forward.iter_mut()) {
            if snap.collection_provider != Some(provider) {
                continue;
            }
            let id_matches = snap.collection_id.as_deref().is_some_and(|cid| {
                let ctrim = cid.trim();
                ctrim == trimmed
                    || ctrim == target_playlist_key.1
                    || (!target_norm.is_empty()
                        && normalized_playlist_id(provider, ctrim) == target_norm)
            });
            let detail_matches = snap.collection.as_ref().is_some_and(|detail| {
                detail.provider == provider
                    && (detail.browse_id.trim() == trimmed
                        || (detail.kind == BrowseKind::Playlist
                            && !target_norm.is_empty()
                            && normalized_playlist_id(provider, &detail.browse_id)
                                == target_norm))
            });
            if id_matches || detail_matches {
                snap.collection = None;
            }
        }
    }

    fn current_nav_snapshot(&self) -> NavSnapshot {
        if self.active_tab == NavTab::Collection {
            NavSnapshot {
                tab: NavTab::Collection,
                collection_provider: self.active_collection_provider,
                collection_id: self.active_collection_id.clone(),
                collection_kind: self.active_collection_kind,
                collection: self.collection.clone(),
            }
        } else {
            NavSnapshot {
                tab: self.active_tab,
                collection_provider: None,
                collection_id: None,
                collection_kind: None,
                collection: None,
            }
        }
    }

    fn push_nav_snapshot(&mut self) {
        let snap = self.current_nav_snapshot();
        self.nav_forward.clear();
        if let Some(last) = self.nav_history.last()
            && last.tab == snap.tab
            && last.collection_provider == snap.collection_provider
            && last.collection_id == snap.collection_id
        {
            return;
        }
        if self.nav_history.len() >= NAV_HISTORY_CAPACITY {
            self.nav_history.remove(0);
        }
        self.nav_history.push(snap);
    }

    pub fn toggle_artist_top_songs_expanded(&mut self) {
        self.clear_inline_nav_hover();
        if self.artist_top_songs_expanded {
            self.artist_top_songs_expanded = false;
            return;
        }
        self.artist_top_songs_expanded = true;
        let fetch_target = self.collection.as_ref().and_then(|detail| {
            if detail.kind == BrowseKind::Artist
                && detail.provider == MusicProvider::YouTubeMusic
                && let Some(more_id) = detail
                    .more_tracks_browse_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            {
                Some((detail.browse_id.clone(), more_id.to_string()))
            } else {
                None
            }
        });
        if let Some((artist_browse_id, more_id)) = fetch_target
            && !self.is_loading_artist_more_tracks
        {
            self.spawn_artist_more_tracks_fetch(artist_browse_id, more_id);
        }
    }

    fn spawn_artist_more_tracks_fetch(
        &mut self,
        artist_browse_id: String,
        more_tracks_browse_id: String,
    ) {
        self.is_loading_artist_more_tracks = true;
        let seq = self.collection_seq;
        let epoch = self.provider_epoch(MusicProvider::YouTubeMusic);

        #[cfg(test)]
        {
            let _ = (seq, epoch, artist_browse_id, more_tracks_browse_id);
        }

        #[cfg(not(test))]
        {
            let auth = self.auth.clone();
            let tx = self.bg_tx.clone();
            let waker = self.waker.clone();
            thread::spawn(move || {
                let client = InnerTubeClient::new(auth);
                let result = client
                    .browse_collection(&more_tracks_browse_id)
                    .map(|detail| detail.tracks);
                let _ = tx.send(BgEvent::ArtistMoreTracksLoaded {
                    seq,
                    epoch,
                    artist_browse_id,
                    result,
                });
                wake_ui(&waker);
            });
        }
    }

    pub fn toggle_artist_liked_songs_expanded(&mut self) {
        self.clear_inline_nav_hover();
        self.artist_liked_songs_expanded = !self.artist_liked_songs_expanded;
    }

    #[allow(dead_code)]
    pub fn open_collection(&mut self, browse_id: String) {
        self.open_collection_for(self.active_provider, browse_id, BrowseKind::Playlist);
    }

    pub fn open_collection_for(
        &mut self,
        provider: MusicProvider,
        browse_id: String,
        kind: BrowseKind,
    ) {
        self.open_collection_with_hint(provider, browse_id, kind, None);
    }

    pub fn open_browse_summary(&mut self, browse: &BrowseSummary) {
        self.clear_inline_nav_hover();
        let hint = CollectionHint {
            title: browse.title.clone(),
            subtitle: (!browse.subtitle.trim().is_empty()).then(|| browse.subtitle.clone()),
            thumbnail_url: browse.thumbnail_url.clone(),
            artist_name: browse.artist_name.clone(),
            artist_browse_id: browse.artist_browse_id.clone(),
        };
        self.open_collection_with_hint(
            browse.provider,
            browse.browse_id.clone(),
            browse.kind,
            Some(hint),
        );
    }

    pub fn open_artist_for_track(&mut self, track: &Track) {
        self.clear_inline_nav_hover();
        let artist_browse_id = track
            .artist_browse_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let display_name = primary_artist_name(track.artist.trim());
        if let Some(id) = artist_browse_id {
            let hint = (!display_name.is_empty()).then(|| CollectionHint {
                title: display_name.clone(),
                subtitle: None,
                thumbnail_url: None,
                artist_name: Some(display_name),
                artist_browse_id: Some(id.clone()),
            });
            self.open_collection_with_hint(track.provider, id, BrowseKind::Artist, hint);
            return;
        }
        if display_name.is_empty() {
            return;
        }
        let hint = CollectionHint {
            title: display_name.clone(),
            subtitle: None,
            thumbnail_url: None,
            artist_name: Some(display_name.clone()),
            artist_browse_id: None,
        };
        self.resolve_and_open_collection(track.provider, BrowseKind::Artist, display_name, hint);
    }

    pub fn open_album_for_track(&mut self, track: &Track) {
        self.clear_inline_nav_hover();
        let album_browse_id = track
            .album_browse_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let album_title = track
            .album
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let artist_trimmed = track.artist.trim();
        let artist_browse_id = track
            .artist_browse_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);

        if let Some(id) = album_browse_id {
            let hint = album_title.map(|title| CollectionHint {
                title: title.to_string(),
                subtitle: (!artist_trimmed.is_empty()).then(|| artist_trimmed.to_string()),
                thumbnail_url: track.thumbnail_url.clone(),
                artist_name: (!artist_trimmed.is_empty()).then(|| artist_trimmed.to_string()),
                artist_browse_id,
            });
            self.open_collection_with_hint(track.provider, id, BrowseKind::Album, hint);
            return;
        }

        let Some(album_title) = album_title else {
            return;
        };
        let hint = CollectionHint {
            title: album_title.to_string(),
            subtitle: (!artist_trimmed.is_empty()).then(|| artist_trimmed.to_string()),
            thumbnail_url: track.thumbnail_url.clone(),
            artist_name: (!artist_trimmed.is_empty()).then(|| artist_trimmed.to_string()),
            artist_browse_id,
        };
        let query = if !artist_trimmed.is_empty() {
            let primary_artist = primary_artist_name(artist_trimmed);
            if primary_artist.is_empty() {
                album_title.to_string()
            } else {
                format!("{album_title} {primary_artist}")
            }
        } else {
            album_title.to_string()
        };
        self.resolve_and_open_collection(track.provider, BrowseKind::Album, query, hint);
    }

    pub fn open_artist_by_ref(
        &mut self,
        provider: MusicProvider,
        artist_name: String,
        artist_browse_id: Option<String>,
    ) {
        self.clear_inline_nav_hover();
        let trimmed_name = artist_name.trim();
        let trimmed_id = artist_browse_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        if trimmed_name.is_empty() && trimmed_id.is_none() {
            return;
        }
        let display_name = primary_artist_name(trimmed_name);
        let hint = CollectionHint {
            title: display_name.clone(),
            subtitle: None,
            thumbnail_url: None,
            artist_name: (!display_name.is_empty()).then(|| display_name.clone()),
            artist_browse_id: trimmed_id.clone(),
        };
        if let Some(id) = trimmed_id {
            self.open_collection_with_hint(
                provider,
                id,
                BrowseKind::Artist,
                (!display_name.is_empty()).then_some(hint),
            );
        } else if !display_name.is_empty() {
            self.resolve_and_open_collection(provider, BrowseKind::Artist, display_name, hint);
        }
    }

    pub fn has_resolvable_artist_for_browse(browse: &BrowseSummary) -> bool {
        browse
            .artist_browse_id
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
            || browse
                .artist_name
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty())
            || extract_artist_from_browse_subtitle(&browse.subtitle).is_some()
    }

    pub fn open_artist_for_browse(&mut self, browse: &BrowseSummary) {
        if browse.kind == BrowseKind::Artist {
            self.open_browse_summary(browse);
            return;
        }
        let artist_name = browse
            .artist_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| extract_artist_from_browse_subtitle(&browse.subtitle))
            .unwrap_or_default();
        self.open_artist_by_ref(browse.provider, artist_name, browse.artist_browse_id.clone());
    }

    pub fn retry_active_collection(&mut self) {
        let (Some(provider), Some(browse_id), Some(kind)) = (
            self.active_collection_provider,
            self.active_collection_id.clone(),
            self.active_collection_kind,
        ) else {
            return;
        };
        self.context_menu = None;
        self.hovered_share_target = None;
        self.clear_inline_nav_hover();
        self.compact_sidebar_open = false;
        self.collection_seq = self.collection_seq.wrapping_add(1);
        self.collection_error = None;
        self.is_loading_artist_more_tracks = false;

        if provider == MusicProvider::Spotify && !self.spotify_authenticated {
            self.collection = None;
            self.is_loading_collection = false;
            return;
        }

        if self.is_demo_scene {
            let hint = self.collection.as_ref().map(|c| CollectionHint {
                title: c.title.clone(),
                subtitle: (!c.subtitle.is_empty()).then(|| c.subtitle.clone()),
                thumbnail_url: c.thumbnail_url.clone(),
                artist_name: c.artist_name.clone(),
                artist_browse_id: c.artist_browse_id.clone(),
            });
            let detail = demo_collection(
                provider,
                &browse_id,
                kind,
                hint.as_ref(),
                &mut self.artwork,
            );
            if !browse_id.starts_with("resolving:") {
                self.store_cached_collection(&detail);
            }
            self.collection = Some(detail);
            self.is_loading_collection = false;
            return;
        }

        if let Some(query) = browse_id.strip_prefix("resolving:") {
            let query = query.trim();
            if query.is_empty() {
                self.is_loading_collection = false;
                return;
            }
            let hint = self
                .collection
                .as_ref()
                .map(|c| CollectionHint {
                    title: c.title.clone(),
                    subtitle: (!c.subtitle.is_empty()).then(|| c.subtitle.clone()),
                    thumbnail_url: c.thumbnail_url.clone(),
                    artist_name: c.artist_name.clone(),
                    artist_browse_id: c.artist_browse_id.clone(),
                })
                .unwrap_or_else(|| CollectionHint {
                    title: query.to_string(),
                    subtitle: None,
                    thumbnail_url: None,
                    artist_name: None,
                    artist_browse_id: None,
                });
            self.spawn_resolve_and_open_collection(provider, kind, query.to_string(), hint);
        } else {
            let trimmed = browse_id.trim();
            if trimmed.is_empty() {
                self.is_loading_collection = false;
                return;
            }
            self.spawn_collection_fetch(provider, trimmed.to_string(), kind);
        }
    }

    fn open_collection_with_hint(
        &mut self,
        provider: MusicProvider,
        browse_id: String,
        kind: BrowseKind,
        hint: Option<CollectionHint>,
    ) {
        let effective_kind = match provider {
            MusicProvider::Spotify => {
                crate::spotify::parse_spotify_collection_id(&browse_id, kind).0
            }
            MusicProvider::YouTubeMusic => kind,
        };
        let cache_key = collection_cache_key(provider, &browse_id, effective_kind);
        let norm_id = cache_key.1.clone();
        if norm_id.is_empty() {
            return;
        }

        let already_viewing = self.active_tab == NavTab::Collection
            && self.active_collection_provider == Some(provider)
            && self.collection_error.is_none()
            && (self.collection.is_some() || self.is_loading_collection)
            && self
                .active_collection_id
                .as_deref()
                .zip(self.active_collection_kind)
                .is_some_and(|(cur_id, cur_kind)| {
                    collection_cache_key(provider, cur_id, cur_kind) == cache_key
                });
        if already_viewing {
            self.context_menu = None;
            self.hovered_share_target = None;
            self.clear_inline_nav_hover();
            self.compact_sidebar_open = false;
            return;
        }

        self.context_menu = None;
        self.hovered_share_target = None;
        self.clear_inline_nav_hover();
        self.compact_sidebar_open = false;
        self.push_nav_snapshot();
        if self.active_tab != NavTab::Collection && self.active_tab != NavTab::Queue {
            self.previous_tab = self.active_tab;
        }
        self.collection_seq = self.collection_seq.wrapping_add(1);
        self.active_tab = NavTab::Collection;
        self.active_collection_provider = Some(provider);
        self.active_collection_id = Some(norm_id.clone());
        self.active_collection_kind = Some(effective_kind);
        self.collection_error = None;
        self.artist_top_songs_expanded = false;
        self.is_loading_artist_more_tracks = false;
        self.artist_liked_songs_expanded = false;

        if provider == MusicProvider::Spotify && !self.spotify_authenticated {
            self.collection = None;
            self.is_loading_collection = false;
            return;
        }

        if let Some(cached) = self.get_cached_collection(provider, &norm_id, effective_kind) {
            let urls = collect_collection_artwork(&cached);
            self.artwork.request_urls_high(urls);
            self.collection = Some(cached);
            self.is_loading_collection = false;
            return;
        }

        if self.is_demo_scene {
            let detail = demo_collection(
                provider,
                &norm_id,
                effective_kind,
                hint.as_ref(),
                &mut self.artwork,
            );
            self.store_cached_collection(&detail);
            self.collection = Some(detail);
            self.is_loading_collection = false;
            return;
        }

        self.apply_optimistic_collection_hint(provider, &norm_id, effective_kind, hint);
        self.spawn_collection_fetch(provider, norm_id, effective_kind);
    }

    fn resolve_and_open_collection(
        &mut self,
        provider: MusicProvider,
        kind: BrowseKind,
        query: String,
        hint: CollectionHint,
    ) {
        let query = query.trim().to_string();
        if query.is_empty() {
            return;
        }
        let resolving_id = format!("resolving:{query}");
        let hint_title = hint.title.trim();
        let already_viewing = self.active_tab == NavTab::Collection
            && self.active_collection_provider == Some(provider)
            && self.active_collection_kind == Some(kind)
            && self.collection_error.is_none()
            && ((self.active_collection_id.as_deref() == Some(resolving_id.as_str())
                && (self.collection.is_some() || self.is_loading_collection))
                || (!hint_title.is_empty()
                    && self
                        .collection
                        .as_ref()
                        .is_some_and(|c| c.title.trim().eq_ignore_ascii_case(hint_title))));
        if already_viewing {
            self.context_menu = None;
            self.hovered_share_target = None;
            self.clear_inline_nav_hover();
            self.compact_sidebar_open = false;
            return;
        }

        self.context_menu = None;
        self.hovered_share_target = None;
        self.clear_inline_nav_hover();
        self.compact_sidebar_open = false;
        self.push_nav_snapshot();
        if self.active_tab != NavTab::Collection && self.active_tab != NavTab::Queue {
            self.previous_tab = self.active_tab;
        }
        self.collection_seq = self.collection_seq.wrapping_add(1);
        self.active_tab = NavTab::Collection;
        self.active_collection_provider = Some(provider);
        self.active_collection_id = Some(resolving_id.clone());
        self.active_collection_kind = Some(kind);
        self.collection_error = None;
        self.artist_top_songs_expanded = false;
        self.is_loading_artist_more_tracks = false;
        self.artist_liked_songs_expanded = false;

        if provider == MusicProvider::Spotify && !self.spotify_authenticated {
            self.collection = None;
            self.is_loading_collection = false;
            return;
        }

        if self.is_demo_scene {
            let detail = demo_collection(
                provider,
                &resolving_id,
                kind,
                Some(&hint),
                &mut self.artwork,
            );
            self.collection = Some(detail);
            self.is_loading_collection = false;
            return;
        }

        self.apply_optimistic_collection_hint(provider, &resolving_id, kind, Some(hint.clone()));
        self.spawn_resolve_and_open_collection(provider, kind, query, hint);
    }

    fn apply_optimistic_collection_hint(
        &mut self,
        provider: MusicProvider,
        browse_id: &str,
        kind: BrowseKind,
        hint: Option<CollectionHint>,
    ) {
        if let Some(hint) = hint
            && !hint.title.trim().is_empty()
        {
            if let Some(ref url) = hint.thumbnail_url {
                self.artwork.request_url_high(url);
            }
            self.collection = Some(CollectionDetail {
                provider,
                browse_id: browse_id.to_string(),
                title: hint.title,
                subtitle: hint.subtitle.unwrap_or_default(),
                kind,
                thumbnail_url: hint.thumbnail_url,
                artist_browse_id: hint.artist_browse_id,
                artist_name: hint.artist_name,
                tracks: Vec::new(),
                albums: Vec::new(),
                more_tracks_browse_id: None,
            });
        } else {
            self.collection = None;
        }
    }

    fn spawn_collection_fetch(
        &mut self,
        provider: MusicProvider,
        norm_id: String,
        kind: BrowseKind,
    ) {
        if provider == MusicProvider::Spotify && !self.spotify_authenticated {
            self.is_loading_collection = false;
            return;
        }
        self.is_loading_collection = true;
        let seq = self.collection_seq;
        let epoch = self.provider_epoch(provider);

        #[cfg(test)]
        {
            let _ = (seq, epoch, provider, norm_id, kind);
        }

        #[cfg(not(test))]
        {
            let tx = self.bg_tx.clone();
            let waker = self.waker.clone();
            match provider {
                MusicProvider::YouTubeMusic => {
                    let auth = self.auth.clone();
                    thread::spawn(move || {
                        let client = InnerTubeClient::new(auth);
                        let result = client.browse_collection(&norm_id);
                        let _ = tx.send(BgEvent::CollectionLoaded {
                            seq,
                            epoch,
                            provider,
                            browse_id: norm_id,
                            result,
                        });
                        wake_ui(&waker);
                    });
                }
                MusicProvider::Spotify => {
                    let spotify = self.spotify.clone();
                    thread::spawn(move || {
                        let result = spotify.browse_collection(&norm_id, kind);
                        let _ = tx.send(BgEvent::CollectionLoaded {
                            seq,
                            epoch,
                            provider,
                            browse_id: norm_id,
                            result,
                        });
                        wake_ui(&waker);
                    });
                }
            }
        }
    }

    fn spawn_resolve_and_open_collection(
        &mut self,
        provider: MusicProvider,
        kind: BrowseKind,
        query: String,
        hint: CollectionHint,
    ) {
        if provider == MusicProvider::Spotify && !self.spotify_authenticated {
            self.is_loading_collection = false;
            return;
        }
        self.is_loading_collection = true;
        let seq = self.collection_seq;
        let epoch = self.provider_epoch(provider);
        let filter = match kind {
            BrowseKind::Artist => SearchFilter::Artists,
            BrowseKind::Album => SearchFilter::Albums,
            BrowseKind::Playlist => SearchFilter::Playlists,
        };
        let hint_title = if hint.title.trim().is_empty() {
            query.clone()
        } else {
            hint.title
        };

        #[cfg(test)]
        {
            let _ = (seq, epoch, provider, kind, query, filter, hint_title);
        }

        #[cfg(not(test))]
        {
            let tx = self.bg_tx.clone();
            let waker = self.waker.clone();
            match provider {
                MusicProvider::YouTubeMusic => {
                    let auth = self.auth.clone();
                    thread::spawn(move || {
                        let client = InnerTubeClient::new(auth);
                        let (resolved_id, result) = match client.search(&query, filter) {
                            Ok(results) => {
                                if let Some(matched) =
                                    pick_resolved_browse_target(&results, kind, &hint_title)
                                {
                                    let id = matched.browse_id;
                                    let detail_res = client.browse_collection(&id);
                                    (id, detail_res)
                                } else {
                                    (
                                        format!("resolving:{query}"),
                                        Err(format!(
                                            "Could not find {} \"{}\".",
                                            kind.label().to_ascii_lowercase(),
                                            hint_title
                                        )),
                                    )
                                }
                            }
                            Err(err) => (format!("resolving:{query}"), Err(err)),
                        };
                        let _ = tx.send(BgEvent::CollectionLoaded {
                            seq,
                            epoch,
                            provider,
                            browse_id: resolved_id,
                            result,
                        });
                        wake_ui(&waker);
                    });
                }
                MusicProvider::Spotify => {
                    let spotify = self.spotify.clone();
                    thread::spawn(move || {
                        let (resolved_id, result) = match spotify.search(&query, filter) {
                            Ok(results) => {
                                if let Some(matched) =
                                    pick_resolved_browse_target(&results, kind, &hint_title)
                                {
                                    let id = matched.browse_id;
                                    let detail_res = spotify.browse_collection(&id, kind);
                                    (id, detail_res)
                                } else {
                                    (
                                        format!("resolving:{query}"),
                                        Err(format!(
                                            "Could not find {} \"{}\".",
                                            kind.label().to_ascii_lowercase(),
                                            hint_title
                                        )),
                                    )
                                }
                            }
                            Err(err) => (format!("resolving:{query}"), Err(err)),
                        };
                        let _ = tx.send(BgEvent::CollectionLoaded {
                            seq,
                            epoch,
                            provider,
                            browse_id: resolved_id,
                            result,
                        });
                        wake_ui(&waker);
                    });
                }
            }
        }
    }

    fn restore_nav_snapshot(&mut self, snap: NavSnapshot) {
        self.active_tab = snap.tab;
        if snap.tab == NavTab::Collection {
            self.collection_seq = self.collection_seq.wrapping_add(1);
            self.active_collection_provider = snap.collection_provider;
            self.active_collection_id = snap.collection_id.clone();
            self.active_collection_kind = snap.collection_kind;
            self.collection_error = None;
            self.artist_top_songs_expanded = false;
            self.is_loading_artist_more_tracks = false;
            self.artist_liked_songs_expanded = false;

            if snap.collection_provider == Some(MusicProvider::Spotify)
                && !self.spotify_authenticated
            {
                self.collection = None;
                self.is_loading_collection = false;
                return;
            }

            let cached = match (
                snap.collection_provider,
                snap.collection_id.as_deref(),
                snap.collection_kind,
            ) {
                (Some(provider), Some(id), Some(kind)) => {
                    self.get_cached_collection(provider, id, kind)
                }
                _ => None,
            };
            let is_cached = cached.is_some();
            let restored = cached.or(snap.collection);
            let has_content = restored
                .as_ref()
                .is_some_and(|c| !c.tracks.is_empty() || !c.albums.is_empty());
            let has_loaded = is_cached || has_content || self.is_demo_scene;

            if has_loaded {
                if let Some(ref detail) = restored {
                    let urls = collect_collection_artwork(detail);
                    self.artwork.request_urls_high(urls);
                }
                self.collection = restored;
                self.is_loading_collection = false;
            } else {
                self.collection = restored;
                if let (Some(provider), Some(id), Some(kind)) = (
                    snap.collection_provider,
                    snap.collection_id,
                    snap.collection_kind,
                ) {
                    if let Some(query) = id.strip_prefix("resolving:") {
                        let hint = self
                            .collection
                            .as_ref()
                            .map(|c| CollectionHint {
                                title: c.title.clone(),
                                subtitle: (!c.subtitle.is_empty()).then(|| c.subtitle.clone()),
                                thumbnail_url: c.thumbnail_url.clone(),
                                artist_name: c.artist_name.clone(),
                                artist_browse_id: c.artist_browse_id.clone(),
                            })
                            .unwrap_or_else(|| CollectionHint {
                                title: query.to_string(),
                                subtitle: None,
                                thumbnail_url: None,
                                artist_name: None,
                                artist_browse_id: None,
                            });
                        self.spawn_resolve_and_open_collection(
                            provider,
                            kind,
                            query.to_string(),
                            hint,
                        );
                    } else {
                        self.spawn_collection_fetch(provider, id, kind);
                    }
                } else {
                    self.is_loading_collection = false;
                }
            }
        }
    }

    pub fn navigate_back(&mut self) {
        self.context_menu = None;
        self.hovered_track_row_key = None;
        self.hovered_share_target = None;
        self.clear_inline_nav_hover();
        self.compact_sidebar_open = false;

        if let Some(snap) = self.nav_history.pop() {
            let current = self.current_nav_snapshot();
            if self.nav_forward.len() >= NAV_HISTORY_CAPACITY {
                self.nav_forward.remove(0);
            }
            self.nav_forward.push(current);
            self.restore_nav_snapshot(snap);
            return;
        }

        if self.active_tab == NavTab::Collection || self.active_tab == NavTab::Queue {
            let current = self.current_nav_snapshot();
            if self.nav_forward.len() >= NAV_HISTORY_CAPACITY {
                self.nav_forward.remove(0);
            }
            self.nav_forward.push(current);
            self.active_tab = self.previous_tab;
        } else {
            self.active_tab = NavTab::Home;
        }
    }

    pub fn can_navigate_back(&self) -> bool {
        !self.nav_history.is_empty()
            || matches!(self.active_tab, NavTab::Collection | NavTab::Queue)
    }

    pub fn can_navigate_forward(&self) -> bool {
        !self.nav_forward.is_empty()
    }

    pub fn navigate_forward(&mut self) {
        self.context_menu = None;
        self.hovered_track_row_key = None;
        self.hovered_share_target = None;
        self.clear_inline_nav_hover();
        self.compact_sidebar_open = false;

        if let Some(snap) = self.nav_forward.pop() {
            let current = self.current_nav_snapshot();
            if self.nav_history.len() >= NAV_HISTORY_CAPACITY {
                self.nav_history.remove(0);
            }
            self.nav_history.push(current);
            self.restore_nav_snapshot(snap);
        }
    }

    fn sync_current_track_source(&mut self) {
        self.current_track_source = self
            .queue_index
            .and_then(|idx| self.queue_meta.get(idx).map(QueueEntryMeta::source));
        debug_assert_eq!(self.queue.len(), self.queue_meta.len());
    }

    #[cfg(test)]
    pub(crate) fn assert_queue_sources_in_sync(&self) {
        assert_eq!(self.queue.len(), self.queue_meta.len());
        assert_eq!(
            self.current_track_source,
            self.queue_index
                .and_then(|idx| self.queue_meta.get(idx).map(QueueEntryMeta::source))
        );
    }

    #[cfg(test)]
    pub(crate) fn queue_source_kinds(&self) -> Vec<QueueSource> {
        self.queue_meta.iter().map(QueueEntryMeta::source).collect()
    }

    // ----- Queue revision & provenance -------------------------------------
    //
    // Every change to the queue's contents or order goes through one of the
    // `*_queue_entries` helpers below. They keep `queue_meta` parallel to
    // `queue` and bump `queue_revision`. Callers still own `queue_index`
    // and must call `sync_current_track_source` afterwards.

    pub fn queue_revision(&self) -> u64 {
        self.queue_revision
    }

    fn bump_queue_revision(&mut self) {
        self.queue_revision = self.queue_revision.wrapping_add(1);
    }

    /// Replaces every entry; returns the previous queue length.
    fn replace_queue_entries(&mut self, tracks: Vec<Track>, origin: &QueueOrigin) -> usize {
        let prev_len = self.queue.len();
        let meta = QueueEntryMeta::new(origin.clone());
        self.queue_meta = vec![meta; tracks.len()];
        self.queue = tracks;
        self.bump_queue_revision();
        prev_len
    }

    fn insert_queue_entries(&mut self, at: usize, tracks: Vec<Track>, origin: &QueueOrigin) {
        if tracks.is_empty() {
            return;
        }
        let at = at.min(self.queue.len());
        let meta = QueueEntryMeta::new(origin.clone());
        let count = tracks.len();
        self.queue.splice(at..at, tracks);
        self.queue_meta
            .splice(at..at, std::iter::repeat_n(meta, count));
        self.bump_queue_revision();
    }

    fn remove_queue_entry(&mut self, index: usize) -> (Track, QueueEntryMeta) {
        let track = self.queue.remove(index);
        let meta = self.queue_meta.remove(index);
        self.bump_queue_revision();
        (track, meta)
    }

    fn truncate_queue_entries(&mut self, len: usize) {
        if len >= self.queue.len() {
            return;
        }
        self.queue.truncate(len);
        self.queue_meta.truncate(len);
        self.bump_queue_revision();
    }

    /// Where a UI-initiated play or enqueue came from, inferred from the
    /// view the user is on (Liked Songs, history, a playlist or album page...).
    fn ui_queue_origin(&self) -> QueueOrigin {
        match self.active_tab {
            NavTab::LikedSongs => QueueOrigin::Liked,
            NavTab::History => QueueOrigin::History,
            NavTab::Search => QueueOrigin::Search,
            NavTab::Home => QueueOrigin::Home,
            NavTab::Playlists => QueueOrigin::Playlist,
            NavTab::Albums => QueueOrigin::Album,
            NavTab::Artists => QueueOrigin::Artist,
            NavTab::Collection => match self.active_collection_kind {
                Some(BrowseKind::Album) => QueueOrigin::Album,
                Some(BrowseKind::Artist) => QueueOrigin::Artist,
                Some(BrowseKind::Playlist) => QueueOrigin::Playlist,
                None => QueueOrigin::User,
            },
            NavTab::Queue => QueueOrigin::User,
        }
    }

    /// Logs a `queue_replaced` session signal for a whole-queue change.
    fn log_queue_replaced(&mut self, origin: &QueueOrigin, prev_len: usize, reason: &str) {
        let track = self
            .current_track()
            .or_else(|| self.queue.first())
            .cloned();
        let new_len = self.queue.len();
        let revision = self.queue_revision;
        self.session_signals.record_queue_replaced(
            track.as_ref(),
            origin,
            new_len,
            prev_len,
            revision,
            reason,
        );
    }

    /// True when a track is loaded and playing, buffering or paused: the
    /// track agents must not replace or remove without `replace_current`.
    pub fn has_active_current_track(&self) -> bool {
        self.current_track().is_some()
            && matches!(
                self.playback.status,
                PlaybackStatus::Playing | PlaybackStatus::Buffering | PlaybackStatus::Paused
            )
    }

    pub fn play_track_now(&mut self, track: Track) {
        let origin = self.ui_queue_origin();
        self.play_track_with_options_and_source(track, true, origin);
    }

    pub fn play_track_with_options(&mut self, track: Track, populate_radio: bool) {
        let origin = self.ui_queue_origin();
        self.play_track_with_options_and_source(track, populate_radio, origin);
    }

    pub fn play_track_with_options_and_source(
        &mut self,
        track: Track,
        populate_radio: bool,
        source: impl Into<QueueOrigin>,
    ) {
        let origin = source.into();
        self.record_track_switch_or_replay(track.provider, &track.video_id, "track_switch", false);
        if let Some(ref url) = track.thumbnail_url {
            self.artwork.request_url_high(url);
        }
        let seed_provider = track.provider;
        let seed_video_id = track.video_id.clone();
        let seed_playlist_id = track.playlist_id.clone();
        self.queue_seq = self.queue_seq.wrapping_add(1);
        let queue_seq = self.queue_seq;
        let prev_len = self.replace_queue_entries(vec![track], &origin);
        self.queue_index = Some(0);
        self.sync_current_track_source();
        self.log_queue_replaced(&origin, prev_len, "play_track");
        self.start_playback_for_current();

        if populate_radio && !self.is_demo_scene {
            let tx = self.bg_tx.clone();
            let waker = self.waker.clone();
            match seed_provider {
                MusicProvider::YouTubeMusic => {
                    let auth = self.auth.clone();
                    thread::spawn(move || {
                        let client = InnerTubeClient::new(auth);
                        let result =
                            client.fetch_up_next(&seed_video_id, seed_playlist_id.as_deref());
                        let _ = tx.send(BgEvent::UpNextLoaded {
                            queue_seq,
                            seed_provider,
                            seed_video_id,
                            result,
                        });
                        wake_ui(&waker);
                    });
                }
                MusicProvider::Spotify => {
                    if self.spotify_authenticated {
                        let spotify = self.spotify.clone();
                        thread::spawn(move || {
                            let result = spotify.fetch_up_next(&seed_video_id);
                            let _ = tx.send(BgEvent::UpNextLoaded {
                                queue_seq,
                                seed_provider,
                                seed_video_id,
                                result,
                            });
                            wake_ui(&waker);
                        });
                    }
                }
            }
        }
    }

    pub fn enqueue_track(&mut self, track: Track) -> usize {
        let origin = self.ui_queue_origin();
        self.enqueue_track_with_source(track, origin)
    }

    pub fn enqueue_track_with_source(
        &mut self,
        track: Track,
        source: impl Into<QueueOrigin>,
    ) -> usize {
        let origin = source.into();
        if let Some(ref url) = track.thumbnail_url {
            self.artwork.request_url(url);
        }
        let at = self.queue.len();
        self.insert_queue_entries(at, vec![track], &origin);
        self.sync_current_track_source();
        let idx = self.queue.len() - 1;
        if self.queue_index.is_some_and(|cur| cur + 1 == idx) {
            self.prefetch_next_track();
        }
        idx
    }

    pub fn enqueue_tracks_with_source(
        &mut self,
        tracks: Vec<Track>,
        source: impl Into<QueueOrigin>,
    ) -> usize {
        if tracks.is_empty() {
            return 0;
        }
        let origin = source.into();
        let urls: Vec<String> = tracks
            .iter()
            .filter_map(|t| t.thumbnail_url.clone())
            .collect();
        if !urls.is_empty() {
            self.artwork.request_urls(urls);
        }
        let first_added_idx = self.queue.len();
        let added = tracks.len();
        self.insert_queue_entries(first_added_idx, tracks, &origin);
        self.sync_current_track_source();
        if self.queue_index.is_some_and(|cur| cur + 1 == first_added_idx) {
            self.prefetch_next_track();
        }
        added
    }

    pub fn play_next(&mut self, track: Track) -> bool {
        let origin = self.ui_queue_origin();
        self.play_next_with_source(track, origin)
    }

    pub fn play_next_with_source(&mut self, track: Track, source: impl Into<QueueOrigin>) -> bool {
        let origin = source.into();
        let will_play_now = self.queue.is_empty() || self.queue_index.is_none();
        if let Some(ref url) = track.thumbnail_url {
            if will_play_now {
                self.artwork.request_url_high(url);
            } else {
                self.artwork.request_url(url);
            }
        }
        if self.queue.is_empty() {
            self.play_track_with_options_and_source(track, true, origin);
            true
        } else if let Some(cur) = self.queue_index {
            let insert_at = (cur + 1).min(self.queue.len());
            self.insert_queue_entries(insert_at, vec![track], &origin);
            self.sync_current_track_source();
            self.prefetch_next_track();
            false
        } else {
            self.insert_queue_entries(0, vec![track], &origin);
            self.sync_current_track_source();
            self.play_queue_index(0);
            true
        }
    }

    pub fn play_next_many_with_source(
        &mut self,
        tracks: Vec<Track>,
        source: impl Into<QueueOrigin>,
        play_now: bool,
    ) -> usize {
        if tracks.is_empty() {
            return 0;
        }
        let origin = source.into();
        if play_now && let Some(ref url) = tracks[0].thumbnail_url {
            self.artwork.request_url_high(url);
        }
        let rest_start = usize::from(play_now);
        let urls: Vec<String> = tracks[rest_start..]
            .iter()
            .filter_map(|t| t.thumbnail_url.clone())
            .collect();
        if !urls.is_empty() {
            self.artwork.request_urls(urls);
        }
        let count = tracks.len();
        if self.queue.is_empty() {
            self.queue_seq = self.queue_seq.wrapping_add(1);
            self.replace_queue_entries(tracks, &origin);
            if play_now {
                self.queue_index = Some(0);
                self.sync_current_track_source();
                self.start_playback_for_current();
                self.prefetch_next_track();
            } else {
                self.queue_index = None;
                self.sync_current_track_source();
            }
        } else if let Some(cur) = self.queue_index {
            let insert_at = (cur + 1).min(self.queue.len());
            self.insert_queue_entries(insert_at, tracks, &origin);
            self.sync_current_track_source();
            if play_now {
                self.play_queue_index(insert_at);
            } else {
                self.prefetch_next_track();
            }
        } else {
            self.insert_queue_entries(0, tracks, &origin);
            self.sync_current_track_source();
            if play_now {
                self.play_queue_index(0);
            }
        }
        count
    }

    #[allow(dead_code)]
    pub fn valid_upcoming_queue_index(&self, queue_index: usize, video_id: &str) -> bool {
        self.queue
            .get(queue_index)
            .is_some_and(|t| t.video_id == video_id)
            && self.queue_index.is_none_or(|cur| queue_index > cur)
    }

    pub fn valid_upcoming_queue_index_for(
        &self,
        queue_index: usize,
        provider: MusicProvider,
        video_id: &str,
    ) -> bool {
        self.queue
            .get(queue_index)
            .is_some_and(|t| t.provider == provider && t.video_id == video_id)
            && self.queue_index.is_none_or(|cur| queue_index > cur)
    }

    #[allow(dead_code)]
    pub fn remove_upcoming_queue_track(&mut self, queue_index: usize, video_id: &str) -> bool {
        if !self.valid_upcoming_queue_index(queue_index, video_id) {
            return false;
        }
        self.remove_from_queue(queue_index);
        true
    }

    pub fn remove_upcoming_queue_track_for(
        &mut self,
        queue_index: usize,
        provider: MusicProvider,
        video_id: &str,
    ) -> bool {
        if !self.valid_upcoming_queue_index_for(queue_index, provider, video_id) {
            return false;
        }
        self.remove_from_queue(queue_index);
        true
    }

    pub fn play_tracks_from(&mut self, tracks: Vec<Track>, start_index: usize) {
        let origin = self.ui_queue_origin();
        self.play_tracks_from_with_source(tracks, start_index, origin);
    }

    pub fn play_tracks_from_with_source(
        &mut self,
        tracks: Vec<Track>,
        start_index: usize,
        source: impl Into<QueueOrigin>,
    ) {
        self.set_queue_inner(tracks, start_index, true, source.into(), "play_tracks");
    }

    #[allow(dead_code)]
    pub fn set_queue_with_source(
        &mut self,
        tracks: Vec<Track>,
        start_index: usize,
        play_now: bool,
        source: impl Into<QueueOrigin>,
    ) {
        self.set_queue_inner(tracks, start_index, play_now, source.into(), "set");
    }

    fn set_queue_inner(
        &mut self,
        tracks: Vec<Track>,
        start_index: usize,
        play_now: bool,
        origin: QueueOrigin,
        reason: &str,
    ) {
        if tracks.is_empty() {
            return;
        }
        let idx = start_index.min(tracks.len() - 1);
        if let Some(ref url) = tracks[idx].thumbnail_url {
            self.artwork.request_url_high(url);
        }
        let urls: Vec<String> = tracks
            .iter()
            .enumerate()
            .filter(|&(i, _)| i != idx)
            .filter_map(|(_, t)| t.thumbnail_url.clone())
            .collect();
        if !urls.is_empty() {
            self.artwork.request_urls(urls);
        }
        if play_now {
            let next_provider = tracks[idx].provider;
            let next_video_id = tracks[idx].video_id.clone();
            self.record_track_switch_or_replay(
                next_provider,
                &next_video_id,
                "track_switch",
                false,
            );
            self.queue_seq = self.queue_seq.wrapping_add(1);
            let prev_len = self.replace_queue_entries(tracks, &origin);
            self.queue_index = Some(idx);
            self.sync_current_track_source();
            self.log_queue_replaced(&origin, prev_len, reason);
            self.start_playback_for_current();
            self.prefetch_next_track();
        } else {
            self.record_current_track_departure(false, false, "queue_replaced");
            self.queue_seq = self.queue_seq.wrapping_add(1);
            let prev_len = self.replace_queue_entries(tracks, &origin);
            self.queue_index = Some(idx);
            self.sync_current_track_source();
            self.log_queue_replaced(&origin, prev_len, reason);
            self.stop();
        }
    }

    /// Agent-facing `set`. When a track is actively playing (or paused) and
    /// `replace_current` is false, the playing track is kept and not
    /// interrupted: the new queue becomes `tracks[..start_index]`, the
    /// playing track, then `tracks[start_index..]`, with the queue index on
    /// the playing track. If `tracks` contains the playing track, that
    /// duplicate is dropped. `play_now` is ignored in that case. Otherwise
    /// this behaves exactly like `set_queue_with_source`.
    pub fn agent_set_queue(
        &mut self,
        tracks: Vec<Track>,
        start_index: usize,
        play_now: bool,
        origin: QueueOrigin,
        replace_current: bool,
    ) -> QueueSetOutcome {
        if tracks.is_empty() {
            return QueueSetOutcome {
                added: 0,
                kept_current: false,
                deduped_current: false,
            };
        }
        let current = self
            .queue_index
            .filter(|_| !replace_current && self.has_active_current_track())
            .and_then(|idx| Some((self.queue.get(idx)?.clone(), self.queue_meta.get(idx)?.clone())));
        let Some((current_track, current_meta)) = current else {
            let added = tracks.len();
            let clamped = start_index.min(added - 1);
            self.set_queue_inner(tracks, clamped, play_now, origin, "set");
            return QueueSetOutcome {
                added,
                kept_current: false,
                deduped_current: false,
            };
        };

        let mut tracks = tracks;
        let mut insert_at = start_index.min(tracks.len());
        let mut deduped_current = false;
        if let Some(pos) = tracks.iter().position(|t| {
            t.provider == current_track.provider && t.video_id == current_track.video_id
        }) {
            tracks.remove(pos);
            if pos < insert_at {
                insert_at -= 1;
            }
            deduped_current = true;
        }
        let added = tracks.len();
        let urls: Vec<String> = tracks
            .iter()
            .filter_map(|t| t.thumbnail_url.clone())
            .collect();
        if !urls.is_empty() {
            self.artwork.request_urls(urls);
        }

        self.queue_seq = self.queue_seq.wrapping_add(1);
        let prev_len = self.replace_queue_entries(tracks, &origin);
        // Re-insert the playing track with its original provenance.
        self.queue.insert(insert_at, current_track);
        self.queue_meta.insert(insert_at, current_meta);
        self.queue_index = Some(insert_at);
        self.pending_queue_prebuffer = None;
        self.queue_end_rearm_done_for_track = None;
        self.sync_current_track_source();
        self.log_queue_replaced(&origin, prev_len, "set");
        self.prefetch_next_track();
        QueueSetOutcome {
            added,
            kept_current: true,
            deduped_current,
        }
    }

    pub fn play_queue_index(&mut self, index: usize) {
        self.play_queue_index_with_reason(index, "track_switch", false);
    }

    fn play_queue_index_with_reason(&mut self, index: usize, reason: &str, explicit_skip: bool) {
        if index >= self.queue.len() {
            return;
        }
        let next_provider = self.queue[index].provider;
        let next_video_id = self.queue[index].video_id.clone();
        self.record_track_switch_or_replay(next_provider, &next_video_id, reason, explicit_skip);
        self.queue_index = Some(index);
        self.sync_current_track_source();
        self.start_playback_for_current();
        self.prefetch_next_track();
    }

    pub fn remove_from_queue(&mut self, index: usize) {
        self.remove_from_queue_with_reason(index, "user_removed");
    }

    pub fn remove_from_queue_with_reason(&mut self, index: usize, reason: &str) {
        if index >= self.queue.len() {
            return;
        }
        let is_removing_current = self.queue_index == Some(index);
        let played_secs = if is_removing_current {
            Some(self.current_played_secs())
        } else {
            None
        };
        let duration_secs = if is_removing_current {
            self.current_duration_opt()
                .or(self.queue[index].duration_secs)
        } else {
            self.queue[index].duration_secs
        };
        let (removed_track, removed_meta) = self.remove_queue_entry(index);
        self.session_signals.record(
            SessionSignalKind::QueueRemoved,
            removed_track,
            played_secs,
            duration_secs,
            Some(reason),
            Some(removed_meta.source()),
        );
        if is_removing_current {
            self.last_departed_play_seq = self.current_play_seq;
        }
        match self.queue_index {
            Some(cur) if index < cur => {
                self.queue_index = Some(cur - 1);
                self.sync_current_track_source();
            }
            Some(cur) if index == cur => {
                self.queue_seq = self.queue_seq.wrapping_add(1);
                if self.queue.is_empty() {
                    self.queue_index = None;
                    self.sync_current_track_source();
                    self.pending_queue_prebuffer = None;
                    self.queue_end_rearm_done_for_track = None;
                    self.audio.stop();
                    self.playback.status = PlaybackStatus::Stopped;
                    self.playback.position_secs = 0.0;
                    self.playback.duration_secs = 0.0;
                    self.playback.track_id = None;
                    self.playback.error = None;
                    self.playback.codec = None;
                    self.playback.bitrate_kbps = None;
                    self.scrub_preview_secs = None;
                    self.last_poll_position = 0.0;
                    self.sync_now_playing();
                } else {
                    let next = cur.min(self.queue.len() - 1);
                    self.queue_index = Some(next);
                    self.sync_current_track_source();
                    self.start_playback_for_current();
                    self.prefetch_next_track();
                }
            }
            Some(cur) if index == cur + 1 => {
                self.sync_current_track_source();
                self.prefetch_next_track();
            }
            _ => {
                self.sync_current_track_source();
            }
        }
    }

    /// Moves the entry at `from` to position `to` (both indexes in the
    /// current queue). The playing track keeps playing; `queue_index`
    /// follows it. Returns false when either index is out of range.
    pub fn move_queue_entry(&mut self, from: usize, to: usize) -> bool {
        let len = self.queue.len();
        if from >= len || to >= len {
            return false;
        }
        if from == to {
            return true;
        }
        let track = self.queue.remove(from);
        let meta = self.queue_meta.remove(from);
        self.queue.insert(to, track);
        self.queue_meta.insert(to, meta);
        self.bump_queue_revision();
        if let Some(cur) = self.queue_index {
            let new_cur = if cur == from {
                to
            } else if from < cur && to >= cur {
                cur - 1
            } else if from > cur && to <= cur {
                cur + 1
            } else {
                cur
            };
            self.queue_index = Some(new_cur);
        }
        self.queue_seq = self.queue_seq.wrapping_add(1);
        self.pending_queue_prebuffer = None;
        self.queue_end_rearm_done_for_track = None;
        self.sync_current_track_source();
        self.prefetch_next_track();
        true
    }

    pub fn clear_upcoming_queue(&mut self) {
        self.clear_upcoming_queue_with_origin(QueueOrigin::User);
    }

    pub fn clear_upcoming_queue_with_origin(&mut self, origin: impl Into<QueueOrigin>) {
        let origin = origin.into();
        let prev_len = self.queue.len();
        let prev_revision = self.queue_revision;
        self.queue_seq = self.queue_seq.wrapping_add(1);
        let keep = self.queue_index.map_or(0, |cur| cur + 1);
        self.truncate_queue_entries(keep);
        self.pending_queue_prebuffer = None;
        self.queue_end_rearm_done_for_track = None;
        self.sync_current_track_source();
        if self.queue_revision != prev_revision {
            self.log_queue_replaced(&origin, prev_len, "clear_upcoming");
        }
    }

    #[allow(dead_code)]
    pub fn clear_entire_queue(&mut self) {
        self.clear_entire_queue_with_origin(QueueOrigin::User);
    }

    pub fn clear_entire_queue_with_origin(&mut self, origin: impl Into<QueueOrigin>) {
        let origin = origin.into();
        let prev_len = self.queue.len();
        self.queue_seq = self.queue_seq.wrapping_add(1);
        self.truncate_queue_entries(0);
        self.queue_index = None;
        self.current_track_source = None;
        self.pending_queue_prebuffer = None;
        self.queue_end_rearm_done_for_track = None;
        self.stop();
        if prev_len > 0 {
            self.log_queue_replaced(&origin, prev_len, "clear");
        }
    }

    /// Clears every entry except the current one (the queue becomes just the
    /// current track, which keeps playing). Used for agent `clear` with
    /// `include_current` when the current track is protected.
    pub fn clear_queue_keeping_current(&mut self, origin: impl Into<QueueOrigin>) {
        let Some(cur) = self.queue_index.filter(|&cur| cur < self.queue.len()) else {
            self.clear_entire_queue_with_origin(origin);
            return;
        };
        let origin = origin.into();
        let prev_len = self.queue.len();
        if prev_len == 1 {
            return;
        }
        self.queue_seq = self.queue_seq.wrapping_add(1);
        self.queue.truncate(cur + 1);
        self.queue_meta.truncate(cur + 1);
        self.queue.drain(..cur);
        self.queue_meta.drain(..cur);
        self.bump_queue_revision();
        self.queue_index = Some(0);
        self.pending_queue_prebuffer = None;
        self.queue_end_rearm_done_for_track = None;
        self.sync_current_track_source();
        self.log_queue_replaced(&origin, prev_len, "clear");
    }

    pub fn has_next_track(&self) -> bool {
        self.queue_index.is_some_and(|idx| {
            idx + 1 < self.queue.len()
                || (self.repeat_mode == RepeatMode::All && !self.queue.is_empty())
        })
    }

    pub fn next_track(&mut self) {
        if let Some(idx) = self.queue_index
            && idx + 1 < self.queue.len()
        {
            self.play_queue_index_with_reason(idx + 1, "next", true);
        } else if self.repeat_mode == RepeatMode::All && !self.queue.is_empty() {
            self.play_queue_index_with_reason(0, "next", true);
        }
    }

    pub fn toggle_shuffle(&mut self) {
        self.shuffle_enabled = !self.shuffle_enabled;
        if !self.shuffle_enabled {
            self.sync_current_track_source();
            return;
        }
        let start = self.queue_index.map(|idx| idx + 1).unwrap_or(0);
        let len = self.queue.len();
        if len > start + 1 {
            let time_seed = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos() as u64)
                .unwrap_or(0x9E37_79B9_7F4A_7C15);
            let mut rng = time_seed
                ^ self.queue_seq.wrapping_mul(0x517C_C1B7_2722_0A95)
                ^ ((len as u64).wrapping_shl(17))
                ^ 0xA076_1D64_78BD_642F;
            if rng == 0 {
                rng = 0xD1B5_4A32_D192_ED03;
            }
            for i in ((start + 1)..len).rev() {
                rng ^= rng << 13;
                rng ^= rng >> 7;
                rng ^= rng << 17;
                let span = (i - start + 1) as u64;
                let j = start + (rng % span) as usize;
                self.queue.swap(i, j);
                self.queue_meta.swap(i, j);
            }
            self.bump_queue_revision();
            self.queue_seq = self.queue_seq.wrapping_add(1);
            self.prefetch_next_track();
        }
        self.sync_current_track_source();
    }

    pub fn cycle_repeat_mode(&mut self) {
        self.repeat_mode = match self.repeat_mode {
            RepeatMode::Off => RepeatMode::All,
            RepeatMode::All => RepeatMode::One,
            RepeatMode::One => RepeatMode::Off,
        };
    }

    pub fn prev_track(&mut self) {
        if self.current_played_secs() > 3.0 {
            self.seek_to_with_reason(0.0, "restart");
            return;
        }
        if let Some(idx) = self.queue_index {
            if idx > 0 {
                self.play_queue_index_with_reason(idx - 1, "previous", true);
            } else {
                self.seek_to_with_reason(0.0, "restart");
            }
        }
    }

    pub fn play(&mut self) {
        if self.current_track().is_none() {
            if !self.queue.is_empty() {
                self.play_queue_index(0);
            }
            return;
        }
        if matches!(
            self.playback.status,
            PlaybackStatus::Stopped | PlaybackStatus::Error
        ) {
            self.start_playback_for_current();
            return;
        }
        if self.playback.status == PlaybackStatus::Ended {
            let dur = self.current_duration_opt();
            let played = self.current_played_secs();
            let played_for_signal = if played <= 0.0 {
                dur.unwrap_or(0.0)
            } else {
                played
            };
            if let Some(track) = self.current_track().cloned() {
                self.record_replay_signal(track, played_for_signal, dur, "restart");
            }
            self.advance_play_seq();
            self.scrub_preview_secs = None;
            self.playback.position_secs = 0.0;
            self.last_poll_position = 0.0;
            if self.is_demo_scene {
                self.playback.status = PlaybackStatus::Playing;
            } else {
                self.audio.play();
                self.playback.status = self.audio.snapshot().status;
                self.sync_now_playing_forced();
            }
            return;
        }
        if self.is_demo_scene {
            self.playback.status = PlaybackStatus::Playing;
            return;
        }
        self.audio.play();
        self.playback.status = self.audio.snapshot().status;
        self.sync_now_playing();
    }

    pub fn pause(&mut self) {
        if self.current_track().is_none() {
            return;
        }
        if self.is_demo_scene {
            if matches!(
                self.playback.status,
                PlaybackStatus::Playing | PlaybackStatus::Buffering
            ) {
                self.playback.status = PlaybackStatus::Paused;
            }
            return;
        }
        if matches!(
            self.playback.status,
            PlaybackStatus::Playing | PlaybackStatus::Buffering
        ) {
            self.audio.pause();
            self.playback.status = PlaybackStatus::Paused;
        }
        self.sync_now_playing();
    }

    pub fn stop(&mut self) {
        self.pending_queue_prebuffer = None;
        self.queue_end_rearm_done_for_track = None;
        self.scrub_preview_secs = None;
        self.playback.status = PlaybackStatus::Stopped;
        self.playback.position_secs = 0.0;
        self.playback.duration_secs = 0.0;
        self.playback.track_id = None;
        self.playback.error = None;
        self.playback.codec = None;
        self.playback.bitrate_kbps = None;
        self.last_poll_position = 0.0;
        if !self.is_demo_scene {
            self.audio.stop();
        }
        self.sync_now_playing();
    }

    pub fn toggle_play_pause(&mut self) {
        if self.current_track().is_none() {
            if !self.queue.is_empty() {
                self.play_queue_index(0);
            }
            return;
        }
        match self.playback.status {
            PlaybackStatus::Playing => self.pause(),
            PlaybackStatus::Paused
            | PlaybackStatus::Ended
            | PlaybackStatus::Stopped
            | PlaybackStatus::Error => self.play(),
            PlaybackStatus::Buffering => {
                if self.is_demo_scene {
                    self.playback.status = PlaybackStatus::Paused;
                } else {
                    self.audio.toggle_play_pause();
                    self.playback.status = self.audio.snapshot().status;
                }
            }
        }
        self.sync_now_playing();
    }

    pub fn seek_relative(&mut self, delta: f64) {
        let base = self.scrub_preview_secs.unwrap_or(self.playback.position_secs);
        self.seek_to(base + delta);
    }

    pub fn seek_to(&mut self, secs: f64) {
        self.seek_to_with_reason(secs, "seek_back");
    }

    fn seek_to_with_reason(&mut self, secs: f64, reason: &str) {
        let was_ended = self.playback.status == PlaybackStatus::Ended;
        let prev_pos = self.current_played_secs();
        let dur = self.effective_duration();
        let clamped = if dur > 0.0 {
            secs.clamp(0.0, dur)
        } else {
            secs.max(0.0)
        };
        let effective_prev_pos = if was_ended && prev_pos <= 0.0 && dur > 0.0 {
            dur
        } else {
            prev_pos
        };
        if (effective_prev_pos - clamped >= REPLAY_SEEK_BACK_THRESHOLD_SECS
            || (was_ended && clamped < effective_prev_pos))
            && let Some(track) = self.current_track().cloned()
        {
            let duration_secs = (dur.is_finite() && dur > 0.0).then_some(dur);
            self.record_replay_signal(track, effective_prev_pos, duration_secs, reason);
        }
        if was_ended {
            self.advance_play_seq();
        }
        self.scrub_preview_secs = None;
        self.playback.position_secs = clamped;
        self.last_poll_position = clamped;
        if self.is_demo_scene {
            if was_ended {
                self.playback.status = PlaybackStatus::Paused;
            }
        } else {
            self.audio.seek(clamped);
            if was_ended {
                self.playback.status = self.audio.snapshot().status;
            }
        }
        self.sync_now_playing_forced();
    }

    pub fn set_volume(&mut self, vol: f32) {
        let clamped = vol.clamp(0.0, 1.0);
        self.playback.volume = clamped;
        if clamped > 0.0 && self.playback.is_muted {
            self.playback.is_muted = false;
            if !self.is_demo_scene {
                self.audio.set_muted(false);
            }
        }
        if !self.is_demo_scene {
            self.audio.set_volume(clamped);
        }
    }

    pub fn set_muted(&mut self, muted: bool) {
        self.playback.is_muted = muted;
        if !self.is_demo_scene {
            self.audio.set_muted(muted);
        }
    }

    pub fn toggle_mute(&mut self) {
        let next = !self.playback.is_muted;
        self.playback.is_muted = next;
        if !self.is_demo_scene {
            self.audio.set_muted(next);
        }
    }

    pub fn live_playback_snapshot(&self) -> PlaybackSnapshot {
        if self.is_demo_scene {
            return self.playback.clone();
        }
        let mut snap = self.audio.snapshot();
        if snap.duration_secs <= 0.0 {
            snap.duration_secs = self.effective_duration();
        }
        snap
    }

    #[allow(dead_code)]
    pub fn toggle_like_current(&mut self) {
        let Some(track) = self.current_track().cloned() else {
            return;
        };
        let is_liked = self.is_track_liked_for(track.provider, &track.video_id, track.is_liked);
        self.toggle_like_track_for(track.provider, track.video_id, is_liked);
    }

    #[allow(dead_code)]
    pub fn toggle_like_track(&mut self, video_id: String, current_liked: bool) {
        self.toggle_like_track_for(self.active_provider, video_id, current_liked);
    }

    pub fn toggle_like_track_for(
        &mut self,
        provider: MusicProvider,
        video_id: String,
        current_liked: bool,
    ) {
        if !self.is_demo_scene {
            match provider {
                MusicProvider::YouTubeMusic => {
                    if self.auth.is_none() {
                        self.auth_status_notice = Some(
                            "Sign in with your YouTube Music cookie to save likes.".to_string(),
                        );
                        self.open_accounts_modal_for_ytm_cookie();
                        return;
                    }
                    if self.is_resolving_auth {
                        self.auth_status_notice =
                            Some("Connecting your YouTube Music account...".to_string());
                        return;
                    }
                }
                MusicProvider::Spotify => {
                    if !self.spotify_authenticated {
                        self.start_spotify_sign_in();
                        return;
                    }
                }
            }
        }

        let next_liked = !current_liked;
        let sample_track = self.find_known_track_for(provider, &video_id);
        let previous_track = sample_track.clone();
        self.apply_like_locally(provider, &video_id, next_liked, sample_track);
        self.record_like_signal(
            provider,
            &video_id,
            next_liked,
            previous_track.clone(),
            "ui",
        );

        if !self.is_demo_scene {
            let epoch = self.provider_epoch(provider);
            let tx = self.bg_tx.clone();
            let waker = self.waker.clone();
            match provider {
                MusicProvider::YouTubeMusic => {
                    let auth = self.auth.clone();
                    thread::spawn(move || {
                        let client = InnerTubeClient::new(auth);
                        let result = client.set_like(&video_id, next_liked);
                        let _ = tx.send(BgEvent::LikeUpdated {
                            provider,
                            epoch,
                            video_id,
                            liked: next_liked,
                            previous_track,
                            result,
                        });
                        wake_ui(&waker);
                    });
                }
                MusicProvider::Spotify => {
                    let spotify = self.spotify.clone();
                    thread::spawn(move || {
                        let result = spotify.set_like(&video_id, next_liked);
                        let _ = tx.send(BgEvent::LikeUpdated {
                            provider,
                            epoch,
                            video_id,
                            liked: next_liked,
                            previous_track,
                            result,
                        });
                        wake_ui(&waker);
                    });
                }
            }
        }
    }

    pub fn default_playlist_provider(&self) -> MusicProvider {
        if self.auth.is_some() {
            MusicProvider::YouTubeMusic
        } else if self.spotify_authenticated {
            MusicProvider::Spotify
        } else {
            self.active_provider
        }
    }

    pub fn open_create_playlist_modal(&mut self, seed_track: Option<Track>, tx: &mut Tx) {
        self.context_menu = None;
        let _ = self.clear_inline_nav_hover_with_tx(tx);
        self.add_to_playlist_modal = None;
        self.add_to_playlist_filter_input.clear();
        self.compact_sidebar_open = false;
        self.eq_panel_open = false;
        self.speaker_picker_open = false;
        self.clipboard_offer = None;
        if self.theme_picker_open {
            self.close_theme_picker();
        }
        if self.accounts_modal_open {
            self.close_accounts_modal();
        }
        self.playlist_op_seq = self.playlist_op_seq.wrapping_add(1);
        let provider = seed_track
            .as_ref()
            .map(|t| t.provider)
            .unwrap_or_else(|| self.default_playlist_provider());
        self.create_playlist_title_input = TextEdit::new("");
        self.create_playlist_description_input = TextEdit::new("");
        self.create_playlist_modal = Some(CreatePlaylistModalState {
            privacy: PlaylistPrivacy::Private,
            provider,
            seed_track,
            is_submitting: false,
            error: None,
        });
        tx.focus(ui::playlist_modals::CREATE_PLAYLIST_TITLE_KEY, false);
    }

    pub fn close_create_playlist_modal(&mut self) {
        self.playlist_op_seq = self.playlist_op_seq.wrapping_add(1);
        self.create_playlist_modal = None;
        self.create_playlist_title_input.clear();
        self.create_playlist_description_input.clear();
    }

    pub fn set_create_playlist_privacy(&mut self, privacy: PlaylistPrivacy) {
        if let Some(ref mut modal) = self.create_playlist_modal {
            modal.privacy = if modal.provider == MusicProvider::Spotify
                && privacy == PlaylistPrivacy::Unlisted
            {
                PlaylistPrivacy::Private
            } else {
                privacy
            };
            modal.error = None;
        }
    }

    pub fn set_create_playlist_provider(&mut self, provider: MusicProvider) {
        if let Some(ref mut modal) = self.create_playlist_modal {
            modal.provider = provider;
            if provider == MusicProvider::Spotify && modal.privacy == PlaylistPrivacy::Unlisted {
                modal.privacy = PlaylistPrivacy::Private;
            }
            modal.error = None;
        }
    }

    pub fn submit_create_playlist(&mut self, tx: &mut Tx) {
        let title_raw = self.create_playlist_title_input.text.trim().to_string();
        let desc_raw = self.create_playlist_description_input.text.trim().to_string();
        let (title, description, privacy, provider, seed_track) = {
            let Some(ref mut modal) = self.create_playlist_modal else {
                return;
            };
            if modal.is_submitting {
                return;
            }
            if title_raw.is_empty() {
                modal.error = Some("Enter a playlist name.".to_string());
                return;
            }
            let privacy = if modal.provider == MusicProvider::Spotify
                && modal.privacy == PlaylistPrivacy::Unlisted
            {
                PlaylistPrivacy::Private
            } else {
                modal.privacy
            };
            if let Some(ref track) = modal.seed_track
                && track.provider != modal.provider
            {
                modal.error = Some(format!(
                    "Cannot add a {} track to a {} playlist.",
                    track.provider.label(),
                    modal.provider.label()
                ));
                return;
            }
            (
                title_raw,
                desc_raw,
                privacy,
                modal.provider,
                modal.seed_track.clone(),
            )
        };

        if self.is_demo_scene {
            self.playlist_op_seq = self.playlist_op_seq.wrapping_add(1);
            let seq = self.playlist_op_seq;
            let slug = demo_slug(&title);
            let suffix = if slug.is_empty() {
                seq.to_string()
            } else {
                format!("{slug}_{seq}")
            };
            let (browse_id, playlist_id) = match provider {
                MusicProvider::YouTubeMusic => {
                    let raw = format!("PL_demo_{suffix}");
                    (format!("VL{raw}"), Some(raw))
                }
                MusicProvider::Spotify => {
                    let raw = format!("demo_{suffix}");
                    (format!("spotify:playlist:{raw}"), Some(raw))
                }
            };
            let subtitle = if seed_track.is_some() {
                format!("{} · 1 song", provider.label())
            } else {
                format!("{} · 0 songs", provider.label())
            };
            let thumbnail_url = seed_track.as_ref().and_then(|t| t.thumbnail_url.clone());
            let summary = BrowseSummary {
                provider,
                browse_id: browse_id.clone(),
                title: title.clone(),
                subtitle: subtitle.clone(),
                kind: BrowseKind::Playlist,
                thumbnail_url: thumbnail_url.clone(),
                playlist_id,
                artist_browse_id: None,
                artist_name: None,
            };
            let detail = CollectionDetail {
                provider,
                browse_id,
                title: title.clone(),
                subtitle: if description.is_empty() {
                    subtitle
                } else {
                    description
                },
                kind: BrowseKind::Playlist,
                thumbnail_url,
                artist_browse_id: None,
                artist_name: None,
                tracks: seed_track.clone().into_iter().collect(),
                albums: Vec::new(),
                more_tracks_browse_id: None,
            };
            self.create_playlist_modal = None;
            self.create_playlist_title_input.clear();
            self.create_playlist_description_input.clear();
            tx.blur();
            self.upsert_playlist_front(provider, summary.clone());
            self.store_cached_collection(&detail);
            self.show_toast(
                "playlist-created",
                format!("Created playlist \"{title}\""),
                seed_track
                    .as_ref()
                    .map(|t| format!("Added \"{}\"", t.title)),
                ToastTone::Success,
                tx,
            );
            if seed_track.is_none() {
                self.open_browse_summary(&summary);
            }
            return;
        }

        if !self.is_provider_authenticated(provider) {
            if let Some(ref mut modal) = self.create_playlist_modal {
                modal.error = Some(format!(
                    "Sign in to {} in Accounts to create playlists.",
                    provider.label()
                ));
            }
            return;
        }
        if provider == MusicProvider::YouTubeMusic && self.is_resolving_auth {
            if let Some(ref mut modal) = self.create_playlist_modal {
                modal.error = Some("Connecting your YouTube Music account...".to_string());
            }
            return;
        }

        self.playlist_op_seq = self.playlist_op_seq.wrapping_add(1);
        let seq = self.playlist_op_seq;
        if let Some(ref mut modal) = self.create_playlist_modal {
            modal.is_submitting = true;
            modal.error = None;
        }
        let epoch = self.provider_epoch(provider);
        let open_after = seed_track.is_none();
        let video_ids: Vec<String> = seed_track
            .as_ref()
            .map(|t| vec![t.video_id.clone()])
            .unwrap_or_default();

        #[cfg(test)]
        {
            let _ = (
                seq,
                epoch,
                open_after,
                title,
                description,
                privacy,
                provider,
                video_ids,
            );
        }

        #[cfg(not(test))]
        {
            let bg_tx = self.bg_tx.clone();
            let waker = self.waker.clone();
            match provider {
                MusicProvider::YouTubeMusic => {
                    let auth = self.auth.clone();
                    thread::spawn(move || {
                        let client = InnerTubeClient::new(auth);
                        let result =
                            client.create_playlist(&title, &description, privacy, &video_ids);
                        let _ = bg_tx.send(BgEvent::PlaylistCreated {
                            seq,
                            provider,
                            epoch,
                            seed_track,
                            open_after,
                            result,
                        });
                        wake_ui(&waker);
                    });
                }
                MusicProvider::Spotify => {
                    let spotify = self.spotify.clone();
                    let is_public = privacy.is_spotify_public();
                    thread::spawn(move || {
                        let result =
                            spotify.create_playlist(&title, &description, is_public, &video_ids);
                        let _ = bg_tx.send(BgEvent::PlaylistCreated {
                            seq,
                            provider,
                            epoch,
                            seed_track,
                            open_after,
                            result,
                        });
                        wake_ui(&waker);
                    });
                }
            }
        }
    }

    pub fn open_add_to_playlist_modal(&mut self, track: Track, tx: &mut Tx) {
        self.context_menu = None;
        let _ = self.clear_inline_nav_hover_with_tx(tx);
        self.create_playlist_modal = None;
        self.create_playlist_title_input.clear();
        self.create_playlist_description_input.clear();
        self.compact_sidebar_open = false;
        self.eq_panel_open = false;
        self.speaker_picker_open = false;
        self.clipboard_offer = None;
        if self.theme_picker_open {
            self.close_theme_picker();
        }
        if self.accounts_modal_open {
            self.close_accounts_modal();
        }
        self.playlist_op_seq = self.playlist_op_seq.wrapping_add(1);
        let provider = track.provider;
        self.add_to_playlist_filter_input = TextEdit::new("");
        self.add_to_playlist_modal = Some(AddToPlaylistModalState {
            track,
            submitting_playlist_id: None,
            error: None,
        });
        if !self.is_demo_scene
            && self.is_provider_authenticated(provider)
            && !self.has_loaded_library_for(provider)
            && !self.is_loading_library_for(provider)
        {
            self.load_library_for(provider);
        }
        tx.focus(ui::playlist_modals::ADD_TO_PLAYLIST_FILTER_KEY, false);
    }

    pub fn close_add_to_playlist_modal(&mut self) {
        self.playlist_op_seq = self.playlist_op_seq.wrapping_add(1);
        self.add_to_playlist_modal = None;
        self.add_to_playlist_filter_input.clear();
    }

    pub fn transition_add_to_create_playlist(&mut self, tx: &mut Tx) {
        let seed_track = self.add_to_playlist_modal.take().map(|m| m.track);
        self.open_create_playlist_modal(seed_track, tx);
    }

    pub fn compatible_playlists_for_track(
        &self,
        track: &Track,
        filter_query: &str,
    ) -> Vec<BrowseSummary> {
        let cached = &self.cache(track.provider).library.playlists;
        let source: Vec<&BrowseSummary> = if !cached.is_empty() {
            cached
                .iter()
                .filter(|p| p.provider == track.provider)
                .collect()
        } else if self.is_demo_scene {
            self.library
                .playlists
                .iter()
                .filter(|p| p.provider == track.provider)
                .collect()
        } else {
            Vec::new()
        };

        let needle = filter_query.trim().to_ascii_lowercase();
        source
            .into_iter()
            .filter(|p| !is_liked_songs_browse_summary(p))
            .filter(|p| {
                needle.is_empty()
                    || p.title.to_ascii_lowercase().contains(&needle)
                    || p.subtitle.to_ascii_lowercase().contains(&needle)
            })
            .cloned()
            .collect()
    }

    pub fn add_track_to_playlist(&mut self, playlist: BrowseSummary, track: Track, tx: &mut Tx) {
        if self
            .add_to_playlist_modal
            .as_ref()
            .is_some_and(|m| m.submitting_playlist_id.is_some())
        {
            return;
        }
        if playlist.provider != track.provider {
            let msg = format!(
                "Cannot add a {} track to a {} playlist.",
                track.provider.label(),
                playlist.provider.label()
            );
            if let Some(ref mut modal) = self.add_to_playlist_modal {
                modal.error = Some(msg);
            } else {
                self.show_toast(
                    "playlist-add-error",
                    "Failed to add to playlist",
                    Some(msg),
                    ToastTone::Danger,
                    tx,
                );
            }
            return;
        }

        let provider = playlist.provider;
        if self.is_demo_scene {
            if let Some(ref mut detail) = self.collection
                && detail.provider == provider
                && playlist_ids_match(provider, &detail.browse_id, &playlist.browse_id)
            {
                detail.tracks.push(track.clone());
                let updated = detail.clone();
                self.store_cached_collection(&updated);
            }
            self.add_to_playlist_modal = None;
            self.add_to_playlist_filter_input.clear();
            tx.blur();
            self.show_toast(
                "playlist-track-added",
                format!("Added to \"{}\"", playlist.title),
                Some(track.title),
                ToastTone::Success,
                tx,
            );
            return;
        }

        if !self.is_provider_authenticated(provider) {
            let msg = format!(
                "Sign in to {} in Accounts to edit playlists.",
                provider.label()
            );
            if let Some(ref mut modal) = self.add_to_playlist_modal {
                modal.error = Some(msg);
            } else {
                self.show_toast(
                    "playlist-add-error",
                    "Sign in required",
                    Some(msg),
                    ToastTone::Danger,
                    tx,
                );
            }
            return;
        }
        if provider == MusicProvider::YouTubeMusic && self.is_resolving_auth {
            let msg = "Connecting your YouTube Music account...".to_string();
            if let Some(ref mut modal) = self.add_to_playlist_modal {
                modal.error = Some(msg);
            } else {
                self.show_toast("playlist-add-error", msg, None, ToastTone::Neutral, tx);
            }
            return;
        }

        self.playlist_op_seq = self.playlist_op_seq.wrapping_add(1);
        let seq = self.playlist_op_seq;
        if let Some(ref mut modal) = self.add_to_playlist_modal {
            modal.submitting_playlist_id = Some(playlist.browse_id.clone());
            modal.error = None;
        }

        let epoch = self.provider_epoch(provider);
        let playlist_browse_id = playlist.browse_id.clone();
        let api_playlist_id = playlist
            .playlist_id
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| playlist.browse_id.clone());
        let playlist_title = playlist.title.clone();
        let track_title = track.title.clone();
        let video_id = track.video_id.clone();

        #[cfg(test)]
        {
            let _ = (
                seq,
                epoch,
                playlist_browse_id,
                api_playlist_id,
                playlist_title,
                track_title,
                video_id,
            );
        }

        #[cfg(not(test))]
        {
            let bg_tx = self.bg_tx.clone();
            let waker = self.waker.clone();
            match provider {
                MusicProvider::YouTubeMusic => {
                    let auth = self.auth.clone();
                    thread::spawn(move || {
                        let client = InnerTubeClient::new(auth);
                        let result = client.add_to_playlist(&api_playlist_id, &[video_id]);
                        let _ = bg_tx.send(BgEvent::PlaylistTracksAdded {
                            seq,
                            provider,
                            epoch,
                            playlist_browse_id,
                            playlist_title,
                            track_title,
                            result,
                        });
                        wake_ui(&waker);
                    });
                }
                MusicProvider::Spotify => {
                    let spotify = self.spotify.clone();
                    thread::spawn(move || {
                        let result = spotify.add_to_playlist(&api_playlist_id, &[video_id]);
                        let _ = bg_tx.send(BgEvent::PlaylistTracksAdded {
                            seq,
                            provider,
                            epoch,
                            playlist_browse_id,
                            playlist_title,
                            track_title,
                            result,
                        });
                        wake_ui(&waker);
                    });
                }
            }
        }
    }

    pub fn is_editable_playlist(&self, provider: MusicProvider, browse_id: &str) -> bool {
        let trimmed = browse_id.trim();
        if trimmed.is_empty() || is_liked_songs_playlist_id(provider, trimmed) {
            return false;
        }
        let cached = &self.cache(provider).library.playlists;
        if !cached.is_empty() {
            return cached.iter().any(|p| {
                !is_liked_songs_browse_summary(p)
                    && browse_summary_matches_playlist_id(p, provider, trimmed)
            });
        }
        if self.is_demo_scene {
            return self.library.playlists.iter().any(|p| {
                !is_liked_songs_browse_summary(p)
                    && browse_summary_matches_playlist_id(p, provider, trimmed)
            });
        }
        false
    }

    pub fn remove_track_from_playlist(
        &mut self,
        playlist_browse_id: String,
        track: Track,
        tx: &mut Tx,
    ) {
        self.context_menu = None;
        let provider = track.provider;
        if !self.is_demo_scene {
            if !self.is_provider_authenticated(provider) {
                self.show_toast(
                    "playlist-remove-error",
                    "Sign in required",
                    Some(format!(
                        "Sign in to {} in Accounts to edit playlists.",
                        provider.label()
                    )),
                    ToastTone::Danger,
                    tx,
                );
                return;
            }
            if provider == MusicProvider::YouTubeMusic && self.is_resolving_auth {
                self.show_toast(
                    "playlist-remove-error",
                    "Connecting your YouTube Music account...",
                    None,
                    ToastTone::Neutral,
                    tx,
                );
                return;
            }
        }

        let mut previous_detail = None;
        let mut updated_demo_detail = None;
        if let Some(ref mut detail) = self.collection
            && detail.provider == provider
            && playlist_ids_match(provider, &detail.browse_id, &playlist_browse_id)
        {
            previous_detail = Some(detail.clone());
            if provider == MusicProvider::Spotify {
                detail.tracks.retain(|t| t.video_id != track.video_id);
            } else {
                let remove_idx = if let Some(ref target_set_vid) = track.set_video_id {
                    detail
                        .tracks
                        .iter()
                        .position(|t| t.set_video_id.as_deref() == Some(target_set_vid.as_str()))
                        .or_else(|| detail.tracks.iter().position(|t| t.video_id == track.video_id))
                } else {
                    detail.tracks.iter().position(|t| t.video_id == track.video_id)
                };
                if let Some(idx) = remove_idx {
                    detail.tracks.remove(idx);
                }
            }
            if self.is_demo_scene {
                updated_demo_detail = Some(detail.clone());
            }
        }

        self.invalidate_collection_cache_entry(provider, &playlist_browse_id);
        if let Some(detail) = updated_demo_detail {
            self.store_cached_collection(&detail);
        }

        if self.is_demo_scene {
            self.show_toast(
                "playlist-track-removed",
                "Removed from playlist",
                Some(track.title),
                ToastTone::Neutral,
                tx,
            );
            return;
        }

        self.playlist_op_seq = self.playlist_op_seq.wrapping_add(1);
        let seq = self.playlist_op_seq;
        let epoch = self.provider_epoch(provider);
        let track_title = track.title.clone();
        let video_id = track.video_id.clone();
        let set_video_id = track.set_video_id.clone().filter(|s| !s.trim().is_empty());

        #[cfg(test)]
        {
            let _ = (
                seq,
                epoch,
                playlist_browse_id,
                track_title,
                video_id,
                set_video_id,
                previous_detail,
            );
        }

        #[cfg(not(test))]
        {
            let bg_tx = self.bg_tx.clone();
            let waker = self.waker.clone();
            match provider {
                MusicProvider::YouTubeMusic => {
                    let auth = self.auth.clone();
                    thread::spawn(move || {
                        let client = InnerTubeClient::new(auth);
                        let resolved_set_vid = match set_video_id {
                            Some(id) => Ok(id),
                            None => {
                                let browse_id_for_lookup =
                                    crate::innertube::playlist_browse_id(&playlist_browse_id);
                                client.browse_collection(&browse_id_for_lookup).and_then(|detail| {
                                    detail
                                        .tracks
                                        .into_iter()
                                        .find_map(|t| {
                                            if t.video_id == video_id {
                                                t.set_video_id.filter(|s| !s.trim().is_empty())
                                            } else {
                                                None
                                            }
                                        })
                                        .ok_or_else(|| {
                                            "Could not locate playlist entry to remove.".to_string()
                                        })
                                })
                            }
                        };
                        let result = resolved_set_vid.and_then(|set_vid| {
                            client.remove_from_playlist(&playlist_browse_id, &[(video_id, set_vid)])
                        });
                        let _ = bg_tx.send(BgEvent::PlaylistTrackRemoved {
                            seq,
                            provider,
                            epoch,
                            playlist_browse_id,
                            track_title,
                            previous_detail,
                            result,
                        });
                        wake_ui(&waker);
                    });
                }
                MusicProvider::Spotify => {
                    let spotify = self.spotify.clone();
                    thread::spawn(move || {
                        let result = spotify.remove_from_playlist(&playlist_browse_id, &[video_id]);
                        let _ = bg_tx.send(BgEvent::PlaylistTrackRemoved {
                            seq,
                            provider,
                            epoch,
                            playlist_browse_id,
                            track_title,
                            previous_detail,
                            result,
                        });
                        wake_ui(&waker);
                    });
                }
            }
        }
    }

    fn upsert_playlist_front(&mut self, provider: MusicProvider, mut summary: BrowseSummary) {
        summary.provider = provider;
        summary.kind = BrowseKind::Playlist;
        if let Some(ref url) = summary.thumbnail_url {
            self.artwork.request_url(url);
        }
        let target_browse_id = summary.browse_id.clone();
        let target_playlist_id = summary.playlist_id.clone();
        let playlists = &mut self.cache_mut(provider).library.playlists;
        playlists.retain(|existing| {
            if browse_summary_matches_playlist_id(existing, provider, &target_browse_id) {
                return false;
            }
            if let Some(ref pid) = target_playlist_id
                && browse_summary_matches_playlist_id(existing, provider, pid)
            {
                return false;
            }
            true
        });
        playlists.insert(0, summary);
        self.rebuild_pooled_library();
    }

    fn active_playlist_id_if_matches(
        &self,
        provider: MusicProvider,
        browse_id: &str,
    ) -> Option<String> {
        if self.active_tab != NavTab::Collection || self.active_collection_provider != Some(provider)
        {
            return None;
        }
        if let Some(cur_id) = self.active_collection_id.as_deref()
            && playlist_ids_match(provider, cur_id, browse_id)
        {
            return Some(cur_id.to_string());
        }
        if let Some(col) = self.collection.as_ref()
            && col.provider == provider
            && playlist_ids_match(provider, &col.browse_id, browse_id)
        {
            return Some(col.browse_id.clone());
        }
        None
    }

    pub fn open_accounts_modal(&mut self) {
        self.context_menu = None;
        self.clear_inline_nav_hover();
        self.compact_sidebar_open = false;
        self.eq_panel_open = false;
        self.speaker_picker_open = false;
        self.clipboard_offer = None;
        self.close_create_playlist_modal();
        self.close_add_to_playlist_modal();
        if self.theme_picker_open {
            self.close_theme_picker();
        }
        self.accounts_modal_open = true;
        self.ytm_cookie_editor_open = false;
        self.auth_error = None;
    }

    pub fn open_accounts_modal_for_ytm_cookie(&mut self) {
        self.open_accounts_modal();
        self.ytm_cookie_editor_open = true;
    }

    pub fn close_accounts_modal(&mut self) {
        self.accounts_modal_open = false;
        self.ytm_cookie_editor_open = false;
        self.auth_error = None;
        self.auth_status_notice = None;
        self.cookie_input.clear();
    }

    pub fn open_ytm_cookie_editor(&mut self, tx: &mut Tx) {
        self.ytm_cookie_editor_open = true;
        self.auth_error = None;
        tx.focus(ui::COOKIE_INPUT_KEY, false);
    }

    pub fn close_ytm_cookie_editor(&mut self) {
        self.ytm_cookie_editor_open = false;
        self.auth_error = None;
        self.cookie_input.clear();
    }

    pub fn start_spotify_sign_in(&mut self) {
        if self.is_demo_scene || self.is_signing_in_spotify {
            return;
        }
        self.spotify_sign_in_seq = self.spotify_sign_in_seq.wrapping_add(1);
        let seq = self.spotify_sign_in_seq;
        self.is_signing_in_spotify = true;
        self.spotify_auth_error = None;
        let spotify = self.spotify.clone();
        let tx = self.bg_tx.clone();
        let waker = self.waker.clone();
        let spawn_res = thread::Builder::new()
            .name("spotify-sign-in".to_string())
            .spawn(move || {
                let result = spotify.sign_in_spotify();
                let _ = tx.send(BgEvent::SpotifySignInFinished { seq, result });
                wake_ui(&waker);
            });
        if let Err(err) = spawn_res {
            self.is_signing_in_spotify = false;
            self.spotify_auth_error = Some(format!("Failed to start Spotify sign-in: {err}"));
        }
    }

    pub fn cancel_spotify_sign_in(&mut self) {
        self.spotify_sign_in_seq = self.spotify_sign_in_seq.wrapping_add(1);
        self.spotify.cancel_sign_in();
        self.is_signing_in_spotify = false;
        self.spotify_auth_error = None;
    }

    pub fn sign_out_spotify(&mut self) {
        self.clear_inline_nav_hover();
        if !self.is_demo_scene {
            let _ = self.spotify.sign_out_spotify();
        }
        self.spotify_sign_in_seq = self.spotify_sign_in_seq.wrapping_add(1);
        self.spotify_auth_epoch = self.spotify_auth_epoch.wrapping_add(1);
        self.spotify_authenticated = false;
        self.spotify_account_label = None;
        self.is_signing_in_spotify = false;
        self.spotify_auth_error = None;
        {
            let cache = &mut self.spotify_cache;
            cache.home_shelves.clear();
            cache.is_loading_home = false;
            cache.home_error = None;
            cache.home_seq = cache.home_seq.wrapping_add(1);
            cache.search_results = None;
            cache.is_searching = false;
            cache.search_error = None;
            cache.search_seq = cache.search_seq.wrapping_add(1);
            cache.library = LibraryData::default();
            cache.has_loaded_library = false;
            cache.is_loading_library = false;
            cache.library_error = None;
            cache.library_seq = cache.library_seq.wrapping_add(1);
            cache.cloud_history.clear();
            cache.has_loaded_cloud_history = false;
            cache.is_loading_history = false;
            cache.history_error = None;
            cache.history_seq = cache.history_seq.wrapping_add(1);
        }
        self.collection_cache
            .retain(|((p, _), _)| *p != MusicProvider::Spotify);
        if self
            .add_to_playlist_modal
            .as_ref()
            .is_some_and(|m| m.track.provider == MusicProvider::Spotify)
        {
            self.close_add_to_playlist_modal();
        } else if self.add_to_playlist_modal.is_none() {
            self.add_to_playlist_filter_input.clear();
        }
        if self
            .create_playlist_modal
            .as_ref()
            .is_some_and(|m| m.provider == MusicProvider::Spotify)
        {
            if !self.has_any_connected_provider() {
                self.close_create_playlist_modal();
            } else if let Some(ref mut modal) = self.create_playlist_modal {
                modal.is_submitting = false;
            }
        } else if self.create_playlist_modal.is_none() {
            self.create_playlist_title_input.clear();
            self.create_playlist_description_input.clear();
        }
        self.nav_history
            .retain(|snap| snap.collection_provider != Some(MusicProvider::Spotify));
        self.nav_forward
            .retain(|snap| snap.collection_provider != Some(MusicProvider::Spotify));
        if self
            .collection
            .as_ref()
            .is_some_and(|c| c.provider == MusicProvider::Spotify)
            || self.active_collection_provider == Some(MusicProvider::Spotify)
        {
            self.collection_seq = self.collection_seq.wrapping_add(1);
            self.collection = None;
            self.active_collection_id = None;
            self.active_collection_provider = None;
            self.active_collection_kind = None;
            self.is_loading_collection = false;
            self.collection_error = None;
            self.artist_top_songs_expanded = false;
            self.is_loading_artist_more_tracks = false;
            self.artist_liked_songs_expanded = false;
            if self.active_tab == NavTab::Collection {
                self.active_tab = NavTab::Home;
            }
        }
        self.expanded_home_shelves.clear();
        self.search_liked_songs_expanded = false;
        self.rebuild_pooled_home();
        self.rebuild_pooled_search();
        self.rebuild_pooled_library();
        self.rebuild_merged_history();
        if !self.is_demo_scene && !cfg!(test) && self.home_shelves.is_empty() {
            self.load_home();
        }
    }

    fn resolve_and_load_authenticated(&mut self) {
        if self.is_demo_scene || self.is_resolving_auth {
            return;
        }
        let Some(creds) = self.auth.clone() else {
            return;
        };
        self.is_resolving_auth = true;
        self.has_attempted_auth_resolve = true;
        {
            let cache = &mut self.ytm_cache;
            cache.is_loading_home = true;
            cache.is_loading_library = true;
            cache.is_loading_history = true;
            cache.home_error = None;
            cache.library_error = None;
            cache.history_error = None;
        }
        self.rebuild_pooled_home();
        self.rebuild_pooled_library();
        self.rebuild_merged_history();
        let epoch = self.auth_epoch;
        let tx = self.bg_tx.clone();
        let waker = self.waker.clone();
        thread::spawn(move || {
            let client = InnerTubeClient::new(Some(creds));
            let resolved = client.resolve_auth_user();
            let _ = tx.send(BgEvent::AuthResolved {
                epoch,
                auth_user: resolved,
            });
            wake_ui(&waker);
        });
    }

    fn refresh_ytm_session_expired_on_success(&mut self) {
        let still_expired = self
            .ytm_cache
            .home_error
            .as_deref()
            .is_some_and(innertube::is_session_expired_error)
            || self
                .ytm_cache
                .library_error
                .as_deref()
                .is_some_and(innertube::is_session_expired_error)
            || self
                .ytm_cache
                .history_error
                .as_deref()
                .is_some_and(innertube::is_session_expired_error);
        if !still_expired {
            self.ytm_session_expired = false;
        }
    }

    pub(crate) fn apply_webkit_synced_cookies(
        &mut self,
        synced: crate::audio::webkit_player::WebKitSyncedCookies,
        tx: &mut Tx,
    ) -> bool {
        if self.is_demo_scene {
            return false;
        }
        if !synced.from_login && self.auth.is_none() && self.should_ignore_passive_webkit_cookies {
            return false;
        }
        let Ok(cleaned_cookie) = auth::validate_cookie(&synced.cookie_header) else {
            return false;
        };
        if synced.from_login {
            self.should_ignore_passive_webkit_cookies = false;
        }
        if self
            .auth
            .as_ref()
            .is_some_and(|c| c.cookie == cleaned_cookie)
        {
            if !synced.from_login {
                return false;
            }
            self.auth_error = None;
            self.ytm_cookie_editor_open = false;
            self.cookie_input.clear();
            self.auth_status_notice = Some("Signed in to YouTube Music.".to_string());
            if self.ytm_session_expired
                || !self.ytm_cache.has_loaded_library
                || self.ytm_cache.library_error.is_some()
                || self.ytm_cache.home_error.is_some()
                || self.ytm_cache.history_error.is_some()
            {
                self.ytm_session_expired = false;
                {
                    let cache = &mut self.ytm_cache;
                    cache.home_error = None;
                    cache.library_error = None;
                    cache.history_error = None;
                    cache.has_loaded_library = false;
                    cache.has_loaded_cloud_history = false;
                }
                self.rebuild_pooled_home();
                self.rebuild_pooled_library();
                self.rebuild_merged_history();
                if !self.is_resolving_auth
                    && self.auth.as_ref().is_some_and(|c| c.auth_user.is_none())
                {
                    self.has_attempted_auth_resolve = false;
                    self.resolve_and_load_authenticated();
                } else {
                    self.load_home_for(MusicProvider::YouTubeMusic);
                    self.load_library_for(MusicProvider::YouTubeMusic);
                    self.load_history_for(MusicProvider::YouTubeMusic);
                }
            }
            if self.accounts_modal_open {
                self.close_accounts_modal();
            }
            self.show_toast(
                "ytm-webkit-signin",
                "Signed in to YouTube Music",
                None,
                ToastTone::Success,
                tx,
            );
            return true;
        }

        let was_unauthenticated = self.auth.is_none();
        let was_session_expired = self.ytm_session_expired;
        let should_reload = synced.from_login
            || was_unauthenticated
            || was_session_expired
            || self.is_resolving_auth
            || !self.ytm_cache.has_loaded_library
            || self.ytm_cache.library_error.is_some()
            || self.ytm_cache.home_error.is_some()
            || self.ytm_cache.history_error.is_some();
        let creds = if synced.from_login {
            AuthCredentials {
                cookie: cleaned_cookie,
                account_label: Some("YouTube Music".to_string()),
                auth_user: None,
            }
        } else {
            AuthCredentials {
                cookie: cleaned_cookie,
                account_label: self
                    .auth
                    .as_ref()
                    .and_then(|c| c.account_label.clone())
                    .or_else(|| Some("YouTube Music".to_string())),
                auth_user: self.auth.as_ref().and_then(|c| c.auth_user.clone()),
            }
        };
        if !cfg!(test) {
            let _ = auth::save_credentials(&creds);
        }
        if should_reload {
            self.auth_epoch = self.auth_epoch.wrapping_add(1);
        }
        self.auth = Some(creds.clone());
        self.audio.sync_youtube_auth_from_webkit(&creds);
        self.ytm_session_expired = false;
        self.auth_error = None;
        self.ytm_cookie_editor_open = false;
        self.cookie_input.clear();

        if should_reload {
            self.is_resolving_auth = false;
            {
                let cache = &mut self.ytm_cache;
                cache.home_error = None;
                cache.library_error = None;
                cache.history_error = None;
                cache.has_loaded_library = false;
                cache.has_loaded_cloud_history = false;
            }
            self.rebuild_pooled_home();
            self.rebuild_pooled_library();
            self.rebuild_merged_history();
            if creds.auth_user.is_none() {
                self.has_attempted_auth_resolve = false;
                self.resolve_and_load_authenticated();
            } else {
                self.load_home_for(MusicProvider::YouTubeMusic);
                self.load_library_for(MusicProvider::YouTubeMusic);
                self.load_history_for(MusicProvider::YouTubeMusic);
            }
        }
        if synced.from_login {
            self.auth_status_notice = Some("Signed in to YouTube Music.".to_string());
            if self.accounts_modal_open {
                self.close_accounts_modal();
            }
            self.show_toast(
                "ytm-webkit-signin",
                "Signed in to YouTube Music",
                None,
                ToastTone::Success,
                tx,
            );
        }
        true
    }

    pub fn save_auth_cookie(&mut self) {
        let raw = self.cookie_input.text.trim().to_string();
        if raw.is_empty() {
            self.auth_error = Some("Paste your YouTube Music Cookie header first.".to_string());
            return;
        }

        match auth::validate_cookie(&raw) {
            Ok(cleaned_cookie) => {
                let creds = AuthCredentials {
                    cookie: cleaned_cookie,
                    account_label: Some("YouTube Music".to_string()),
                    auth_user: None,
                };
                let save_res = if self.is_demo_scene || cfg!(test) {
                    Ok(())
                } else {
                    auth::save_credentials(&creds)
                };
                match save_res {
                    Ok(()) => {
                        self.auth_epoch = self.auth_epoch.wrapping_add(1);
                        self.auth = Some(creds);
                        self.ytm_session_expired = false;
                        self.should_ignore_passive_webkit_cookies = false;
                        if !self.is_demo_scene
                            && let Some(ref c) = self.auth
                        {
                            self.audio.set_youtube_auth_forced(c);
                        }
                        self.last_webkit_prebuffer_video_id = None;
                        self.queue_end_rearm_done_for_track = None;
                        {
                            let cache = &mut self.ytm_cache;
                            cache.library = LibraryData::default();
                            cache.has_loaded_library = false;
                            cache.library_error = None;
                            cache.is_loading_library = false;
                            cache.cloud_history.clear();
                            cache.history_error = None;
                            cache.is_loading_history = false;
                            cache.has_loaded_cloud_history = false;
                        }
                        self.is_resolving_auth = false;
                        self.has_attempted_auth_resolve = false;
                        self.auth_error = None;
                        self.auth_status_notice = Some("Connected to YouTube Music.".to_string());
                        self.ytm_cookie_editor_open = false;
                        self.cookie_input.clear();
                        self.rebuild_pooled_home();
                        self.rebuild_pooled_library();
                        self.rebuild_merged_history();
                        if !self.is_demo_scene {
                            self.resolve_and_load_authenticated();
                        }
                    }
                    Err(err) => {
                        self.auth_error = Some(err);
                    }
                }
            }
            Err(err) => {
                self.auth_error = Some(err);
            }
        }
    }

    pub fn sign_out(&mut self) {
        self.clear_inline_nav_hover();
        if !self.is_demo_scene && !cfg!(test) {
            let _ = auth::clear_credentials();
        }
        self.auth_epoch = self.auth_epoch.wrapping_add(1);
        self.auth = None;
        self.ytm_session_expired = false;
        self.should_ignore_passive_webkit_cookies = true;
        if !self.is_demo_scene && !cfg!(test) {
            self.audio.clear_youtube_auth();
        }
        self.last_webkit_prebuffer_video_id = None;
        self.queue_end_rearm_done_for_track = None;
        {
            let cache = &mut self.ytm_cache;
            cache.home_shelves.clear();
            cache.is_loading_home = false;
            cache.home_error = None;
            cache.home_seq = cache.home_seq.wrapping_add(1);
            cache.search_results = None;
            cache.is_searching = false;
            cache.search_error = None;
            cache.search_seq = cache.search_seq.wrapping_add(1);
            cache.library = LibraryData::default();
            cache.has_loaded_library = false;
            cache.library_error = None;
            cache.is_loading_library = false;
            cache.library_seq = cache.library_seq.wrapping_add(1);
            cache.cloud_history.clear();
            cache.history_error = None;
            cache.is_loading_history = false;
            cache.has_loaded_cloud_history = false;
            cache.history_seq = cache.history_seq.wrapping_add(1);
        }
        self.collection_cache
            .retain(|((p, _), _)| *p != MusicProvider::YouTubeMusic);
        if self
            .add_to_playlist_modal
            .as_ref()
            .is_some_and(|m| m.track.provider == MusicProvider::YouTubeMusic)
        {
            self.close_add_to_playlist_modal();
        } else if self.add_to_playlist_modal.is_none() {
            self.add_to_playlist_filter_input.clear();
        }
        if self
            .create_playlist_modal
            .as_ref()
            .is_some_and(|m| m.provider == MusicProvider::YouTubeMusic)
        {
            if !self.has_any_connected_provider() {
                self.close_create_playlist_modal();
            } else if let Some(ref mut modal) = self.create_playlist_modal {
                modal.is_submitting = false;
            }
        } else if self.create_playlist_modal.is_none() {
            self.create_playlist_title_input.clear();
            self.create_playlist_description_input.clear();
        }
        self.nav_history
            .retain(|snap| snap.collection_provider != Some(MusicProvider::YouTubeMusic));
        self.nav_forward
            .retain(|snap| snap.collection_provider != Some(MusicProvider::YouTubeMusic));
        if self
            .collection
            .as_ref()
            .is_some_and(|c| c.provider == MusicProvider::YouTubeMusic)
            || self.active_collection_provider == Some(MusicProvider::YouTubeMusic)
        {
            self.collection_seq = self.collection_seq.wrapping_add(1);
            self.collection = None;
            self.active_collection_id = None;
            self.active_collection_provider = None;
            self.active_collection_kind = None;
            self.is_loading_collection = false;
            self.collection_error = None;
            self.artist_top_songs_expanded = false;
            self.is_loading_artist_more_tracks = false;
            self.artist_liked_songs_expanded = false;
            if self.active_tab == NavTab::Collection {
                self.active_tab = NavTab::Home;
            }
        }
        self.is_resolving_auth = false;
        self.has_attempted_auth_resolve = false;
        self.auth_error = None;
        self.auth_status_notice = Some("Signed out.".to_string());
        self.cookie_input.clear();
        self.ytm_cookie_editor_open = false;
        self.expanded_home_shelves.clear();
        self.search_liked_songs_expanded = false;
        self.rebuild_pooled_home();
        self.rebuild_pooled_search();
        self.rebuild_pooled_library();
        self.rebuild_merged_history();
        if !self.is_demo_scene && !cfg!(test) && self.home_shelves.is_empty() {
            self.load_home();
        }
    }

    pub fn current_track(&self) -> Option<&Track> {
        self.queue_index.and_then(|idx| self.queue.get(idx))
    }

    pub fn effective_duration(&self) -> f64 {
        if self.playback.duration_secs > 0.0 {
            self.playback.duration_secs
        } else {
            self.current_track()
                .and_then(|t| t.duration_secs)
                .unwrap_or(0.0)
        }
    }

    #[allow(dead_code)]
    pub fn is_track_current(&self, video_id: &str) -> bool {
        self.current_track()
            .is_some_and(|t| t.video_id == video_id)
    }

    pub fn is_track_current_for(&self, provider: MusicProvider, video_id: &str) -> bool {
        self.current_track()
            .is_some_and(|t| t.provider == provider && t.video_id == video_id)
    }

    #[allow(dead_code)]
    pub fn find_known_track(&self, video_id: &str) -> Option<Track> {
        self.find_known_track_for(MusicProvider::YouTubeMusic, video_id)
            .or_else(|| self.find_known_track_for(MusicProvider::Spotify, video_id))
    }

    pub fn find_known_track_for(&self, provider: MusicProvider, video_id: &str) -> Option<Track> {
        self.find_track_by_id(provider, video_id)
    }

    #[allow(dead_code)]
    pub fn apply_external_search_results(
        &mut self,
        query: &str,
        filter: SearchFilter,
        results: SearchResults,
    ) {
        self.apply_external_search_results_for(MusicProvider::YouTubeMusic, query, filter, results);
    }

    pub fn apply_external_search_results_for(
        &mut self,
        provider: MusicProvider,
        query: &str,
        filter: SearchFilter,
        results: SearchResults,
    ) {
        self.context_menu = None;
        self.hovered_share_target = None;
        self.clear_inline_nav_hover();
        self.close_theme_picker();
        self.close_accounts_modal();
        self.close_create_playlist_modal();
        self.close_add_to_playlist_modal();
        self.search_input = TextEdit::new(query);
        self.search_filter = filter;
        self.search_liked_songs_expanded = false;
        self.search_seq = self.search_seq.wrapping_add(1);
        let seq = self.search_seq;
        for cache in [&mut self.ytm_cache, &mut self.spotify_cache] {
            cache.search_results = None;
            cache.search_error = None;
            cache.is_searching = false;
        }
        let urls = collect_search_artwork(&results);
        self.artwork.request_urls_high(urls);
        if provider == MusicProvider::YouTubeMusic {
            let prewarm_ids = collect_search_track_ids(&results);
            self.prewarm_visible_tracks(prewarm_ids);
        }
        {
            let cache = self.cache_mut(provider);
            cache.search_seq = seq;
            cache.search_results = Some(results);
        }
        self.rebuild_pooled_search();
        self.select_tab(NavTab::Search);
    }

    pub fn apply_external_pooled_search(
        &mut self,
        query: &str,
        filter: SearchFilter,
        ytm: Option<SearchResults>,
        spotify: Option<SearchResults>,
    ) {
        self.context_menu = None;
        self.hovered_share_target = None;
        self.clear_inline_nav_hover();
        self.close_theme_picker();
        self.close_accounts_modal();
        self.close_create_playlist_modal();
        self.close_add_to_playlist_modal();
        self.search_input = TextEdit::new(query);
        self.search_filter = filter;
        self.search_liked_songs_expanded = false;
        self.search_seq = self.search_seq.wrapping_add(1);
        let seq = self.search_seq;
        for cache in [&mut self.ytm_cache, &mut self.spotify_cache] {
            cache.search_results = None;
            cache.search_error = None;
            cache.is_searching = false;
        }
        if let Some(results) = ytm {
            let urls = collect_search_artwork(&results);
            self.artwork.request_urls_high(urls);
            let prewarm_ids = collect_search_track_ids(&results);
            self.prewarm_visible_tracks(prewarm_ids);
            self.ytm_cache.search_seq = seq;
            self.ytm_cache.search_results = Some(results);
        }
        if let Some(results) = spotify {
            let urls = collect_search_artwork(&results);
            self.artwork.request_urls_high(urls);
            self.spotify_cache.search_seq = seq;
            self.spotify_cache.search_results = Some(results);
        }
        self.rebuild_pooled_search();
        self.select_tab(NavTab::Search);
    }

    pub fn auth_epoch(&self) -> u64 {
        self.auth_epoch
    }

    #[allow(dead_code)]
    pub fn apply_external_home(&mut self, epoch: u64, shelves: Vec<HomeShelf>, show_in_ui: bool) {
        self.apply_external_home_for(MusicProvider::YouTubeMusic, epoch, shelves, show_in_ui);
    }

    pub fn apply_external_home_for(
        &mut self,
        provider: MusicProvider,
        epoch: u64,
        shelves: Vec<HomeShelf>,
        show_in_ui: bool,
    ) {
        self.context_menu = None;
        self.hovered_share_target = None;
        self.clear_inline_nav_hover();
        if epoch == self.provider_epoch(provider) {
            let urls = collect_shelf_artwork(&shelves);
            self.artwork.request_urls(urls);
            if provider == MusicProvider::YouTubeMusic {
                let prewarm_ids = collect_shelf_track_ids(&shelves);
                self.prewarm_visible_tracks(prewarm_ids);
            }
            {
                let cache = self.cache_mut(provider);
                cache.home_seq = cache.home_seq.wrapping_add(1);
                cache.is_loading_home = false;
                cache.home_error = None;
                cache.home_shelves = shelves;
            }
            self.rebuild_pooled_home();
        }
        if show_in_ui {
            self.close_theme_picker();
            self.close_accounts_modal();
            self.close_create_playlist_modal();
            self.close_add_to_playlist_modal();
            self.select_tab(NavTab::Home);
        }
    }

    #[allow(dead_code)]
    pub fn apply_external_library(&mut self, epoch: u64, library: LibraryData) {
        self.apply_external_library_for(MusicProvider::YouTubeMusic, epoch, library);
    }

    pub fn apply_external_library_for(
        &mut self,
        provider: MusicProvider,
        epoch: u64,
        library: LibraryData,
    ) {
        if epoch != self.provider_epoch(provider) || !self.is_provider_authenticated(provider) {
            return;
        }
        let urls = collect_library_artwork(&library);
        self.artwork.request_urls(urls);
        if provider == MusicProvider::YouTubeMusic {
            self.prewarm_visible_tracks(library.liked_songs.iter().map(|t| t.video_id.clone()));
        }
        {
            let cache = self.cache_mut(provider);
            cache.library_seq = cache.library_seq.wrapping_add(1);
            cache.is_loading_library = false;
            cache.library_error = None;
            cache.has_loaded_library = true;
            cache.library = library;
        }
        self.rebuild_pooled_library();
    }

    #[allow(dead_code)]
    pub fn apply_external_history(&mut self, epoch: u64, sections: Vec<HistorySection>) {
        self.apply_external_history_for(MusicProvider::YouTubeMusic, epoch, sections);
    }

    pub fn apply_external_history_for(
        &mut self,
        provider: MusicProvider,
        epoch: u64,
        sections: Vec<HistorySection>,
    ) {
        if epoch != self.provider_epoch(provider) || !self.is_provider_authenticated(provider) {
            return;
        }
        let urls = collect_history_artwork(&sections);
        self.artwork.request_urls(urls);
        if provider == MusicProvider::YouTubeMusic {
            let prewarm_ids = collect_history_track_ids(&sections);
            self.prewarm_visible_tracks(prewarm_ids);
        }
        {
            let cache = self.cache_mut(provider);
            cache.history_seq = cache.history_seq.wrapping_add(1);
            cache.is_loading_history = false;
            cache.history_error = None;
            cache.has_loaded_cloud_history = true;
            cache.cloud_history = sections;
        }
        self.rebuild_merged_history();
    }

    #[allow(dead_code)]
    pub fn apply_external_collection(
        &mut self,
        detail: CollectionDetail,
        play: bool,
        start_index: usize,
    ) {
        self.apply_external_collection_with_origin(
            detail,
            play,
            start_index,
            QueueOrigin::Agent(None),
        );
    }

    pub fn apply_external_collection_with_origin(
        &mut self,
        detail: CollectionDetail,
        play: bool,
        start_index: usize,
        origin: QueueOrigin,
    ) {
        self.context_menu = None;
        self.hovered_share_target = None;
        self.clear_inline_nav_hover();
        self.close_theme_picker();
        self.close_accounts_modal();
        self.close_create_playlist_modal();
        self.close_add_to_playlist_modal();
        self.push_nav_snapshot();
        if self.active_tab != NavTab::Collection && self.active_tab != NavTab::Queue {
            self.previous_tab = self.active_tab;
        }
        self.collection_seq = self.collection_seq.wrapping_add(1);
        self.active_tab = NavTab::Collection;
        self.active_collection_id = Some(detail.browse_id.clone());
        self.active_collection_provider = Some(detail.provider);
        self.active_collection_kind = Some(detail.kind);
        self.is_loading_collection = false;
        self.collection_error = None;
        self.artist_top_songs_expanded = false;
        self.is_loading_artist_more_tracks = false;
        self.artist_liked_songs_expanded = false;
        self.store_cached_collection(&detail);
        let urls = collect_collection_artwork(&detail);
        self.artwork.request_urls_high(urls);
        if play && !detail.tracks.is_empty() {
            self.play_tracks_from_with_source(detail.tracks.clone(), start_index, origin);
        } else if !play && detail.provider == MusicProvider::YouTubeMusic {
            self.prewarm_visible_tracks(detail.tracks.iter().map(|t| t.video_id.clone()));
        }
        self.collection = Some(detail);
    }

    #[allow(dead_code)]
    pub fn apply_external_like(&mut self, epoch: u64, video_id: &str, liked: bool) {
        self.apply_external_like_for(MusicProvider::YouTubeMusic, epoch, video_id, liked);
    }

    pub fn apply_external_like_for(
        &mut self,
        provider: MusicProvider,
        epoch: u64,
        video_id: &str,
        liked: bool,
    ) {
        if epoch != self.provider_epoch(provider) || !self.is_provider_authenticated(provider) {
            return;
        }
        let sample = self.find_known_track_for(provider, video_id);
        let sample_for_signal = sample.clone();
        self.apply_like_locally(provider, video_id, liked, sample);
        self.record_like_signal(provider, video_id, liked, sample_for_signal, "ipc");
    }

    pub fn apply_external_playlist_created(
        &mut self,
        provider: MusicProvider,
        epoch: u64,
        summary: BrowseSummary,
    ) {
        if epoch != self.provider_epoch(provider) || !self.is_provider_authenticated(provider) {
            return;
        }
        let browse_id = summary.browse_id.clone();
        self.upsert_playlist_front(provider, summary);
        self.invalidate_collection_cache_entry(provider, &browse_id);
        self.load_library_for(provider);
    }

    pub fn apply_external_playlist_modified(
        &mut self,
        provider: MusicProvider,
        epoch: u64,
        browse_id: &str,
    ) {
        if epoch != self.provider_epoch(provider) || !self.is_provider_authenticated(provider) {
            return;
        }
        self.invalidate_collection_cache_entry(provider, browse_id);
        if let Some(active_id) = self.active_playlist_id_if_matches(provider, browse_id) {
            self.collection_seq = self.collection_seq.wrapping_add(1);
            self.spawn_collection_fetch(provider, active_id, BrowseKind::Playlist);
        }
        self.load_library_for(provider);
    }

    pub fn update_resolved_auth_user(&mut self, epoch: u64, user: String) {
        if epoch != self.auth_epoch {
            return;
        }
        if let Some(creds) = self.auth.as_mut() {
            creds.auth_user = Some(user);
            if !self.is_demo_scene {
                let _ = auth::save_credentials(creds);
            }
        }
        if !self.is_demo_scene {
            self.audio.set_youtube_auth(self.auth.as_ref());
        }
    }

    pub fn load_demo_home(&mut self) {
        self.is_demo_scene = true;
        self.clear_inline_nav_hover();
        self.active_provider = MusicProvider::YouTubeMusic;
        self.active_tab = NavTab::Home;
        self.previous_tab = NavTab::Home;
        self.nav_history.clear();
        self.nav_forward.clear();
        self.hovered_track_row_key = None;
        self.window_focused = true;
        self.shuffle_enabled = false;
        self.repeat_mode = RepeatMode::Off;
        self.collection_cache.clear();
        self.collection = None;
        self.active_collection_id = None;
        self.active_collection_provider = None;
        self.active_collection_kind = None;
        self.is_loading_collection = false;
        self.collection_error = None;
        self.artist_top_songs_expanded = false;
        self.is_loading_artist_more_tracks = false;
        self.artist_liked_songs_expanded = false;
        self.search_liked_songs_expanded = false;
        self.accounts_modal_open = false;
        self.ytm_cookie_editor_open = false;
        self.create_playlist_modal = None;
        self.create_playlist_title_input.clear();
        self.create_playlist_description_input.clear();
        self.add_to_playlist_modal = None;
        self.add_to_playlist_filter_input.clear();
        self.expanded_home_shelves.clear();
        self.auth = Some(AuthCredentials {
            cookie: "demo".to_string(),
            account_label: Some("Alex Rivera".to_string()),
            auth_user: None,
        });
        self.ytm_session_expired = false;
        self.should_ignore_passive_webkit_cookies = false;
        self.spotify_authenticated = false;
        self.spotify_account_label = None;
        self.is_signing_in_spotify = false;
        self.spotify_auth_error = None;
        self.ytm_cache = ProviderViewCache::default();
        self.spotify_cache = ProviderViewCache::default();
        self.local_history.clear();
        self.history_sections.clear();
        self.is_loading_history = false;
        self.history_error = None;
        self.session_signals = SessionSignalsLog::in_memory();
        self.current_play_seq = 0;
        self.last_departed_play_seq = 0;
        self.last_replay_signal_at = None;

        for seed in 1..=20 {
            self.artwork
                .insert_procedural_cover(&format!("demo://cover-{seed}"), seed);
        }

        let quick_picks = vec![
            demo_track(
                "demo-instant-crush",
                "Instant Crush (feat. Julian Casablancas)",
                "Daft Punk",
                Some("Random Access Memories"),
                "5:37",
                337.0,
                "demo://cover-1",
                true,
            ),
            demo_track(
                "demo-let-it-happen",
                "Let It Happen",
                "Tame Impala",
                Some("Currents"),
                "7:46",
                466.0,
                "demo://cover-2",
                true,
            ),
            demo_track(
                "demo-feather",
                "Feather (feat. Cise Starr & Akin)",
                "Nujabes",
                Some("Modal Soul"),
                "2:55",
                175.0,
                "demo://cover-3",
                false,
            ),
            demo_track(
                "demo-time-you-and-i",
                "Time (You and I)",
                "Khruangbin",
                Some("Mordechai"),
                "5:42",
                342.0,
                "demo://cover-4",
                false,
            ),
            demo_track(
                "demo-weird-fishes",
                "Weird Fishes / Arpeggi",
                "Radiohead",
                Some("In Rainbows"),
                "5:18",
                318.0,
                "demo://cover-5",
                true,
            ),
            demo_track(
                "demo-nights",
                "Nights",
                "Frank Ocean",
                Some("Blonde"),
                "5:07",
                307.0,
                "demo://cover-6",
                false,
            ),
            demo_track(
                "demo-kerala",
                "Kerala",
                "Bonobo",
                Some("Migration"),
                "3:57",
                237.0,
                "demo://cover-7",
                true,
            ),
            demo_track(
                "demo-veridis-quo",
                "Veridis Quo",
                "Daft Punk",
                Some("Discovery"),
                "5:45",
                345.0,
                "demo://cover-13",
                true,
            ),
            demo_track(
                "demo-tieduprightnow",
                "Tieduprightnow",
                "Parcels",
                Some("Parcels"),
                "4:10",
                250.0,
                "demo://cover-9",
                false,
            ),
            demo_track(
                "demo-la-femme-dargent",
                "La femme d'argent",
                "Air",
                Some("Moon Safari"),
                "7:11",
                431.0,
                "demo://cover-11",
                true,
            ),
            demo_track(
                "demo-digital-love",
                "Digital Love",
                "Daft Punk",
                Some("Discovery"),
                "4:58",
                298.0,
                "demo://cover-13",
                false,
            ),
            demo_track(
                "demo-something-about-us",
                "Something About Us",
                "Daft Punk",
                Some("Discovery"),
                "3:51",
                231.0,
                "demo://cover-13",
                true,
            ),
            demo_track(
                "demo-less-i-know",
                "The Less I Know the Better",
                "Tame Impala",
                Some("Currents"),
                "3:36",
                216.0,
                "demo://cover-2",
                true,
            ),
            demo_track(
                "demo-reckoner",
                "Reckoner",
                "Radiohead",
                Some("In Rainbows"),
                "4:50",
                290.0,
                "demo://cover-5",
                false,
            ),
            demo_track(
                "demo-genesis",
                "Genesis",
                "Justice",
                Some("Cross"),
                "3:54",
                234.0,
                "demo://cover-16",
                true,
            ),
            demo_track(
                "demo-luv-sic",
                "Luv(sic.) pt3 (feat. Shing02)",
                "Nujabes",
                Some("Modal Soul"),
                "5:36",
                336.0,
                "demo://cover-3",
                true,
            ),
            demo_track(
                "demo-maria-tambien",
                "Maria También",
                "Khruangbin",
                Some("Con Todo El Mundo"),
                "3:10",
                190.0,
                "demo://cover-10",
                false,
            ),
            demo_track(
                "demo-space-song",
                "Space Song",
                "Beach House",
                Some("Depression Cherry"),
                "5:20",
                320.0,
                "demo://cover-12",
                false,
            ),
            demo_track(
                "demo-chamber-of-reflection",
                "Chamber of Reflection",
                "Mac DeMarco",
                Some("Salad Days"),
                "3:51",
                231.0,
                "demo://cover-14",
                false,
            ),
            demo_track(
                "demo-giorgio",
                "Giorgio by Moroder",
                "Daft Punk",
                Some("Random Access Memories"),
                "9:04",
                544.0,
                "demo://cover-1",
                false,
            ),
        ];

        let listen_again = vec![
            ShelfItem::Browse(BrowseSummary {
                provider: MusicProvider::YouTubeMusic,
                browse_id: "MPREb_demo_ram".to_string(),
                title: "Random Access Memories".to_string(),
                subtitle: "Album · Daft Punk".to_string(),
                kind: BrowseKind::Album,
                thumbnail_url: Some("demo://cover-1".to_string()),
                playlist_id: Some("OLAK5uy_demo_ram".to_string()),
                artist_browse_id: Some("UC_demo_daft_punk".to_string()),
                artist_name: Some("Daft Punk".to_string()),
            }),
            ShelfItem::Browse(BrowseSummary {
                provider: MusicProvider::YouTubeMusic,
                browse_id: "MPREb_demo_currents".to_string(),
                title: "Currents".to_string(),
                subtitle: "Album · Tame Impala".to_string(),
                kind: BrowseKind::Album,
                thumbnail_url: Some("demo://cover-2".to_string()),
                playlist_id: Some("OLAK5uy_demo_currents".to_string()),
                artist_browse_id: Some("UC_demo_tame_impala".to_string()),
                artist_name: Some("Tame Impala".to_string()),
            }),
            ShelfItem::Browse(BrowseSummary {
                provider: MusicProvider::YouTubeMusic,
                browse_id: "MPREb_demo_modal_soul".to_string(),
                title: "Modal Soul".to_string(),
                subtitle: "Album · Nujabes".to_string(),
                kind: BrowseKind::Album,
                thumbnail_url: Some("demo://cover-3".to_string()),
                playlist_id: None,
                artist_browse_id: Some("UC_demo_nujabes".to_string()),
                artist_name: Some("Nujabes".to_string()),
            }),
            ShelfItem::Browse(BrowseSummary {
                provider: MusicProvider::YouTubeMusic,
                browse_id: "MPREb_demo_mordechai".to_string(),
                title: "Mordechai".to_string(),
                subtitle: "Album · Khruangbin".to_string(),
                kind: BrowseKind::Album,
                thumbnail_url: Some("demo://cover-4".to_string()),
                playlist_id: None,
                artist_browse_id: Some("UC_demo_khruangbin".to_string()),
                artist_name: Some("Khruangbin".to_string()),
            }),
            ShelfItem::Browse(BrowseSummary {
                provider: MusicProvider::YouTubeMusic,
                browse_id: "MPREb_demo_in_rainbows".to_string(),
                title: "In Rainbows".to_string(),
                subtitle: "Album · Radiohead".to_string(),
                kind: BrowseKind::Album,
                thumbnail_url: Some("demo://cover-5".to_string()),
                playlist_id: None,
                artist_browse_id: Some("UC_demo_radiohead".to_string()),
                artist_name: Some("Radiohead".to_string()),
            }),
            ShelfItem::Browse(BrowseSummary {
                provider: MusicProvider::YouTubeMusic,
                browse_id: "MPREb_demo_blonde".to_string(),
                title: "Blonde".to_string(),
                subtitle: "Album · Frank Ocean".to_string(),
                kind: BrowseKind::Album,
                thumbnail_url: Some("demo://cover-6".to_string()),
                playlist_id: None,
                artist_browse_id: Some("UC_demo_frank_ocean".to_string()),
                artist_name: Some("Frank Ocean".to_string()),
            }),
            ShelfItem::Browse(BrowseSummary {
                provider: MusicProvider::YouTubeMusic,
                browse_id: "MPREb_demo_migration".to_string(),
                title: "Migration".to_string(),
                subtitle: "Album · Bonobo".to_string(),
                kind: BrowseKind::Album,
                thumbnail_url: Some("demo://cover-7".to_string()),
                playlist_id: None,
                artist_browse_id: Some("UC_demo_bonobo".to_string()),
                artist_name: Some("Bonobo".to_string()),
            }),
            ShelfItem::Browse(BrowseSummary {
                provider: MusicProvider::YouTubeMusic,
                browse_id: "MPREb_demo_discovery".to_string(),
                title: "Discovery".to_string(),
                subtitle: "Album · Daft Punk".to_string(),
                kind: BrowseKind::Album,
                thumbnail_url: Some("demo://cover-13".to_string()),
                playlist_id: None,
                artist_browse_id: Some("UC_demo_daft_punk".to_string()),
                artist_name: Some("Daft Punk".to_string()),
            }),
            ShelfItem::Browse(BrowseSummary {
                provider: MusicProvider::YouTubeMusic,
                browse_id: "MPREb_demo_moon_safari".to_string(),
                title: "Moon Safari".to_string(),
                subtitle: "Album · Air".to_string(),
                kind: BrowseKind::Album,
                thumbnail_url: Some("demo://cover-11".to_string()),
                playlist_id: None,
                artist_browse_id: Some("UC_demo_air".to_string()),
                artist_name: Some("Air".to_string()),
            }),
            ShelfItem::Browse(BrowseSummary {
                provider: MusicProvider::YouTubeMusic,
                browse_id: "MPREb_demo_cross".to_string(),
                title: "Cross".to_string(),
                subtitle: "Album · Justice".to_string(),
                kind: BrowseKind::Album,
                thumbnail_url: Some("demo://cover-16".to_string()),
                playlist_id: None,
                artist_browse_id: Some("UC_demo_justice".to_string()),
                artist_name: Some("Justice".to_string()),
            }),
            ShelfItem::Browse(BrowseSummary {
                provider: MusicProvider::YouTubeMusic,
                browse_id: "MPREb_demo_parcels".to_string(),
                title: "Parcels".to_string(),
                subtitle: "Album · Parcels".to_string(),
                kind: BrowseKind::Album,
                thumbnail_url: Some("demo://cover-9".to_string()),
                playlist_id: None,
                artist_browse_id: Some("UC_demo_parcels".to_string()),
                artist_name: Some("Parcels".to_string()),
            }),
            ShelfItem::Browse(BrowseSummary {
                provider: MusicProvider::YouTubeMusic,
                browse_id: "MPREb_demo_depression_cherry".to_string(),
                title: "Depression Cherry".to_string(),
                subtitle: "Album · Beach House".to_string(),
                kind: BrowseKind::Album,
                thumbnail_url: Some("demo://cover-12".to_string()),
                playlist_id: None,
                artist_browse_id: Some("UC_demo_beach_house".to_string()),
                artist_name: Some("Beach House".to_string()),
            }),
            ShelfItem::Browse(BrowseSummary {
                provider: MusicProvider::YouTubeMusic,
                browse_id: "MPREb_demo_salad_days".to_string(),
                title: "Salad Days".to_string(),
                subtitle: "Album · Mac DeMarco".to_string(),
                kind: BrowseKind::Album,
                thumbnail_url: Some("demo://cover-14".to_string()),
                playlist_id: None,
                artist_browse_id: Some("UC_demo_mac_demarco".to_string()),
                artist_name: Some("Mac DeMarco".to_string()),
            }),
            ShelfItem::Browse(BrowseSummary {
                provider: MusicProvider::YouTubeMusic,
                browse_id: "MPREb_demo_alive_2007".to_string(),
                title: "Alive 2007".to_string(),
                subtitle: "Live Album · Daft Punk".to_string(),
                kind: BrowseKind::Album,
                thumbnail_url: Some("demo://cover-15".to_string()),
                playlist_id: None,
                artist_browse_id: Some("UC_demo_daft_punk".to_string()),
                artist_name: Some("Daft Punk".to_string()),
            }),
            ShelfItem::Browse(BrowseSummary {
                provider: MusicProvider::YouTubeMusic,
                browse_id: "MPREb_demo_lonerism".to_string(),
                title: "Lonerism".to_string(),
                subtitle: "Album · Tame Impala".to_string(),
                kind: BrowseKind::Album,
                thumbnail_url: Some("demo://cover-17".to_string()),
                playlist_id: None,
                artist_browse_id: Some("UC_demo_tame_impala".to_string()),
                artist_name: Some("Tame Impala".to_string()),
            }),
            ShelfItem::Browse(BrowseSummary {
                provider: MusicProvider::YouTubeMusic,
                browse_id: "MPREb_demo_black_sands".to_string(),
                title: "Black Sands".to_string(),
                subtitle: "Album · Bonobo".to_string(),
                kind: BrowseKind::Album,
                thumbnail_url: Some("demo://cover-18".to_string()),
                playlist_id: None,
                artist_browse_id: Some("UC_demo_bonobo".to_string()),
                artist_name: Some("Bonobo".to_string()),
            }),
        ];

        let playlist_summaries = vec![
            BrowseSummary {
                provider: MusicProvider::YouTubeMusic,
                browse_id: "VLPL_demo_late_night".to_string(),
                title: "Late Night Electronica".to_string(),
                subtitle: "YouTube Music · 48 songs".to_string(),
                kind: BrowseKind::Playlist,
                thumbnail_url: Some("demo://cover-8".to_string()),
                playlist_id: Some("PL_demo_late_night".to_string()),
                artist_browse_id: None,
                artist_name: None,
            },
            BrowseSummary {
                provider: MusicProvider::YouTubeMusic,
                browse_id: "VLPL_demo_analog".to_string(),
                title: "Analog Synth & Groove".to_string(),
                subtitle: "YouTube Music · 36 songs".to_string(),
                kind: BrowseKind::Playlist,
                thumbnail_url: Some("demo://cover-9".to_string()),
                playlist_id: Some("PL_demo_analog".to_string()),
                artist_browse_id: None,
                artist_name: None,
            },
            BrowseSummary {
                provider: MusicProvider::YouTubeMusic,
                browse_id: "VLPL_demo_focus".to_string(),
                title: "Deep Focus Beats".to_string(),
                subtitle: "YouTube Music · 62 songs".to_string(),
                kind: BrowseKind::Playlist,
                thumbnail_url: Some("demo://cover-10".to_string()),
                playlist_id: None,
                artist_browse_id: None,
                artist_name: None,
            },
            BrowseSummary {
                provider: MusicProvider::YouTubeMusic,
                browse_id: "VLPL_demo_indie".to_string(),
                title: "Indie Essentials".to_string(),
                subtitle: "YouTube Music · 50 songs".to_string(),
                kind: BrowseKind::Playlist,
                thumbnail_url: Some("demo://cover-11".to_string()),
                playlist_id: None,
                artist_browse_id: None,
                artist_name: None,
            },
            BrowseSummary {
                provider: MusicProvider::YouTubeMusic,
                browse_id: "VLPL_demo_ambient".to_string(),
                title: "Ambient Horizons".to_string(),
                subtitle: "YouTube Music · 40 songs".to_string(),
                kind: BrowseKind::Playlist,
                thumbnail_url: Some("demo://cover-12".to_string()),
                playlist_id: None,
                artist_browse_id: None,
                artist_name: None,
            },
            BrowseSummary {
                provider: MusicProvider::YouTubeMusic,
                browse_id: "VLPL_demo_french_touch".to_string(),
                title: "French Touch Classics".to_string(),
                subtitle: "YouTube Music · 45 songs".to_string(),
                kind: BrowseKind::Playlist,
                thumbnail_url: Some("demo://cover-20".to_string()),
                playlist_id: None,
                artist_browse_id: None,
                artist_name: None,
            },
            BrowseSummary {
                provider: MusicProvider::YouTubeMusic,
                browse_id: "VLPL_demo_jazz_hop".to_string(),
                title: "Jazz Hop & Instrumental".to_string(),
                subtitle: "YouTube Music · 54 songs".to_string(),
                kind: BrowseKind::Playlist,
                thumbnail_url: Some("demo://cover-19".to_string()),
                playlist_id: None,
                artist_browse_id: None,
                artist_name: None,
            },
            BrowseSummary {
                provider: MusicProvider::YouTubeMusic,
                browse_id: "VLPL_demo_psychedelic".to_string(),
                title: "Modern Psychedelia".to_string(),
                subtitle: "YouTube Music · 38 songs".to_string(),
                kind: BrowseKind::Playlist,
                thumbnail_url: Some("demo://cover-17".to_string()),
                playlist_id: None,
                artist_browse_id: None,
                artist_name: None,
            },
            BrowseSummary {
                provider: MusicProvider::YouTubeMusic,
                browse_id: "VLPL_demo_downtempo".to_string(),
                title: "Downtempo Sessions".to_string(),
                subtitle: "YouTube Music · 42 songs".to_string(),
                kind: BrowseKind::Playlist,
                thumbnail_url: Some("demo://cover-18".to_string()),
                playlist_id: None,
                artist_browse_id: None,
                artist_name: None,
            },
            BrowseSummary {
                provider: MusicProvider::YouTubeMusic,
                browse_id: "VLPL_demo_after_hours".to_string(),
                title: "After Hours Drive".to_string(),
                subtitle: "YouTube Music · 33 songs".to_string(),
                kind: BrowseKind::Playlist,
                thumbnail_url: Some("demo://cover-15".to_string()),
                playlist_id: None,
                artist_browse_id: None,
                artist_name: None,
            },
        ];

        let ytm_albums: Vec<BrowseSummary> = listen_again
            .iter()
            .filter_map(|item| match item {
                ShelfItem::Browse(b) if b.kind == BrowseKind::Album => Some(b.clone()),
                _ => None,
            })
            .collect();

        self.ytm_cache.home_shelves = vec![
            HomeShelf {
                title: "Quick picks".to_string(),
                layout: ShelfLayout::TrackList,
                items: quick_picks.iter().cloned().map(ShelfItem::Track).collect(),
            },
            HomeShelf {
                title: "Listen again".to_string(),
                layout: ShelfLayout::CardGrid,
                items: listen_again,
            },
            HomeShelf {
                title: "Recommended playlists".to_string(),
                layout: ShelfLayout::CardGrid,
                items: playlist_summaries
                    .iter()
                    .cloned()
                    .map(ShelfItem::Browse)
                    .collect(),
            },
        ];

        self.ytm_cache.library = LibraryData {
            liked_songs: quick_picks
                .iter()
                .filter(|t| t.is_liked)
                .cloned()
                .collect(),
            playlists: playlist_summaries,
            albums: ytm_albums,
            artists: demo_ytm_artists(),
        };
        self.ytm_cache.has_loaded_library = true;

        self.rebuild_pooled_home();
        self.rebuild_pooled_library();
        self.seed_demo_playback(quick_picks.into_iter().take(8).collect());
    }

    pub fn open_accounts_modal_demo(&mut self) {
        self.load_demo_home();
        self.clear_inline_nav_hover();
        self.accounts_modal_open = true;
        self.ytm_cookie_editor_open = false;
        self.audio_quality = AudioQuality::Best;
        self.auth = Some(AuthCredentials {
            cookie: "demo".to_string(),
            account_label: Some("YouTube Music".to_string()),
            auth_user: None,
        });
        self.spotify_authenticated = false;
        self.spotify_account_label = None;
    }

    pub fn load_demo_unified_home(&mut self) {
        self.load_demo_home();
        self.spotify_authenticated = true;
        self.spotify_account_label = Some("Alex Rivera".to_string());
        self.is_signing_in_spotify = false;
        self.spotify_auth_error = None;

        for seed in 1..=16 {
            self.artwork
                .insert_procedural_cover(&format!("demo://sp-cover-{seed}"), seed + 5);
        }

        let sp_tracks = demo_spotify_tracks();
        let sp_playlists = demo_spotify_playlists();
        let sp_artists = demo_spotify_artists();
        let sp_artist_summaries: Vec<BrowseSummary> = sp_artists
            .iter()
            .filter_map(|item| match item {
                ShelfItem::Browse(b) if b.kind == BrowseKind::Artist => Some(b.clone()),
                _ => None,
            })
            .collect();

        self.spotify_cache.home_shelves = vec![
            HomeShelf {
                title: "Recently played".to_string(),
                layout: ShelfLayout::TrackList,
                items: sp_tracks.iter().cloned().map(ShelfItem::Track).collect(),
            },
            HomeShelf {
                title: "Your playlists".to_string(),
                layout: ShelfLayout::CardGrid,
                items: sp_playlists
                    .iter()
                    .cloned()
                    .map(ShelfItem::Browse)
                    .collect(),
            },
            HomeShelf {
                title: "Top artists".to_string(),
                layout: ShelfLayout::CardGrid,
                items: sp_artists,
            },
        ];
        self.spotify_cache.library = LibraryData {
            liked_songs: sp_tracks.iter().filter(|t| t.is_liked).cloned().collect(),
            playlists: sp_playlists,
            albums: demo_spotify_albums(),
            artists: sp_artist_summaries,
        };
        self.spotify_cache.has_loaded_library = true;

        self.rebuild_pooled_home();
        self.rebuild_pooled_library();

        let mixed_queue = vec![
            demo_track(
                "demo-instant-crush",
                "Instant Crush (feat. Julian Casablancas)",
                "Daft Punk",
                Some("Random Access Memories"),
                "5:37",
                337.0,
                "demo://cover-1",
                true,
            ),
            sp_tracks[0].clone(),
            demo_track(
                "demo-let-it-happen",
                "Let It Happen",
                "Tame Impala",
                Some("Currents"),
                "7:46",
                466.0,
                "demo://cover-2",
                true,
            ),
            sp_tracks[1].clone(),
            sp_tracks[2].clone(),
            demo_track(
                "demo-feather",
                "Feather (feat. Cise Starr & Akin)",
                "Nujabes",
                Some("Modal Soul"),
                "2:55",
                175.0,
                "demo://cover-3",
                false,
            ),
        ];
        self.seed_demo_playback(mixed_queue);
    }

    pub fn load_demo_spotify_home(&mut self) {
        self.is_demo_scene = true;
        self.clear_inline_nav_hover();
        self.active_provider = MusicProvider::Spotify;
        self.active_tab = NavTab::Home;
        self.previous_tab = NavTab::Home;
        self.nav_history.clear();
        self.nav_forward.clear();
        self.hovered_track_row_key = None;
        self.window_focused = true;
        self.shuffle_enabled = false;
        self.repeat_mode = RepeatMode::Off;
        self.collection_cache.clear();
        self.collection = None;
        self.active_collection_id = None;
        self.active_collection_provider = None;
        self.active_collection_kind = None;
        self.is_loading_collection = false;
        self.collection_error = None;
        self.artist_top_songs_expanded = false;
        self.is_loading_artist_more_tracks = false;
        self.artist_liked_songs_expanded = false;
        self.search_liked_songs_expanded = false;
        self.auth = None;
        self.ytm_session_expired = false;
        self.should_ignore_passive_webkit_cookies = false;
        self.spotify_authenticated = true;
        self.spotify_account_label = Some("Alex Rivera".to_string());
        self.is_signing_in_spotify = false;
        self.spotify_auth_error = None;
        self.accounts_modal_open = false;
        self.ytm_cookie_editor_open = false;
        self.create_playlist_modal = None;
        self.create_playlist_title_input.clear();
        self.create_playlist_description_input.clear();
        self.add_to_playlist_modal = None;
        self.add_to_playlist_filter_input.clear();
        self.expanded_home_shelves.clear();
        self.ytm_cache = ProviderViewCache::default();
        self.spotify_cache = ProviderViewCache::default();
        self.local_history.clear();
        self.history_sections.clear();
        self.is_loading_history = false;
        self.history_error = None;
        self.session_signals = SessionSignalsLog::in_memory();
        self.current_play_seq = 0;
        self.last_departed_play_seq = 0;
        self.last_replay_signal_at = None;

        for seed in 1..=16 {
            self.artwork
                .insert_procedural_cover(&format!("demo://sp-cover-{seed}"), seed + 20);
        }
        for seed in 1..=4 {
            self.artwork
                .insert_procedural_cover(&format!("demo://cover-{seed}"), seed);
        }

        let recently_played = demo_spotify_tracks();
        let spotify_playlists = demo_spotify_playlists();
        let top_artists = demo_spotify_artists();
        let spotify_artist_summaries: Vec<BrowseSummary> = top_artists
            .iter()
            .filter_map(|item| match item {
                ShelfItem::Browse(b) if b.kind == BrowseKind::Artist => Some(b.clone()),
                _ => None,
            })
            .collect();

        self.spotify_cache.library = LibraryData {
            liked_songs: recently_played
                .iter()
                .filter(|t| t.is_liked)
                .cloned()
                .collect(),
            playlists: spotify_playlists.clone(),
            albums: demo_spotify_albums(),
            artists: spotify_artist_summaries,
        };
        self.spotify_cache.has_loaded_library = true;

        self.spotify_cache.home_shelves = vec![
            HomeShelf {
                title: "Recently played".to_string(),
                layout: ShelfLayout::TrackList,
                items: recently_played
                    .iter()
                    .cloned()
                    .map(ShelfItem::Track)
                    .collect(),
            },
            HomeShelf {
                title: "Your playlists".to_string(),
                layout: ShelfLayout::CardGrid,
                items: spotify_playlists
                    .into_iter()
                    .map(ShelfItem::Browse)
                    .collect(),
            },
            HomeShelf {
                title: "Top artists".to_string(),
                layout: ShelfLayout::CardGrid,
                items: top_artists,
            },
        ];

        self.rebuild_pooled_home();
        self.rebuild_pooled_library();

        // Mixed-provider demo queue showcasing active Spotify playback with unified YT Music + Spotify queue.
        let mixed_queue = vec![
            recently_played[0].clone(),
            recently_played[1].clone(),
            demo_track(
                "demo-instant-crush",
                "Instant Crush (feat. Julian Casablancas)",
                "Daft Punk",
                Some("Random Access Memories"),
                "5:37",
                337.0,
                "demo://cover-1",
                true,
            ),
            recently_played[2].clone(),
            demo_track(
                "demo-let-it-happen",
                "Let It Happen",
                "Tame Impala",
                Some("Currents"),
                "7:46",
                466.0,
                "demo://cover-2",
                true,
            ),
            recently_played[3].clone(),
        ];

        self.replace_queue_entries(mixed_queue, &QueueOrigin::User);
        self.queue_index = Some(0);
        self.sync_current_track_source();
        self.playback = PlaybackSnapshot {
            provider: MusicProvider::Spotify,
            track_id: Some("6GyFP1nfCDB8lbD2bG0Hq9".to_string()),
            status: PlaybackStatus::Playing,
            position_secs: 98.0,
            duration_secs: 243.0,
            volume: 0.78,
            is_muted: false,
            error: None,
            codec: None,
            bitrate_kbps: None,
        };
        self.last_poll_position = 98.0;
    }

    pub fn open_eq_panel_demo(&mut self) {
        self.load_demo_home();
        self.context_menu = None;
        self.clear_inline_nav_hover();
        self.compact_sidebar_open = false;
        self.accounts_modal_open = false;
        self.ytm_cookie_editor_open = false;
        self.theme_picker_open = false;
        self.speaker_picker_open = false;
        self.clipboard_offer = None;
        self.eq = EqSettings::default();
        self.eq.apply_preset(EqPreset::Electronic);
        self.eq_panel_open = true;
    }

    pub fn open_clipboard_offer_demo(&mut self) {
        self.load_demo_home();
        self.context_menu = None;
        self.compact_sidebar_open = false;
        self.accounts_modal_open = false;
        self.ytm_cookie_editor_open = false;
        self.theme_picker_open = false;
        self.eq_panel_open = false;
        self.speaker_picker_open = false;
        if let Some(track) = self.queue.get(1).or_else(|| self.queue.first()).cloned() {
            let raw_url = format!("https://music.youtube.com/watch?v={}", track.video_id);
            self.clipboard_offer = Some(ClipboardOfferState {
                target: ClipboardMediaTarget::Track {
                    provider: MusicProvider::YouTubeMusic,
                    video_id: track.video_id.clone(),
                    playlist_id: None,
                    raw_url,
                },
                status: ClipboardOfferStatus::Ready,
                track: Some(track),
                playlist: None,
                seq: 1,
            });
        }
    }

    pub fn open_context_menu_demo(&mut self) {
        self.load_demo_home();
        self.context_menu = None;
        self.clear_inline_nav_hover();
        self.toasts = ToastStack::default();
        if let Some(track) = self.queue.get(1).or_else(|| self.queue.first()).cloned() {
            self.context_menu = Some(ContextMenuState {
                target: ContextMenuTarget::Track {
                    track,
                    queue_index: None,
                    playlist_browse_id: None,
                },
                point: PointerPress { x: 840.0, y: 180.0 },
            });
        }
        let _ = self.toasts.step(ToastEvent::Shown {
            key: "demo-copy-link".to_string(),
            options: ToastMessage {
                title: "Link copied".to_string(),
                subtitle: Some("Instant Crush (feat. Julian Casablancas)".to_string()),
                tone: ToastTone::Success,
            },
            secs: None,
            now: 0.0,
        });
    }

    pub fn open_create_playlist_modal_demo(&mut self) {
        self.load_demo_unified_home();
        self.context_menu = None;
        self.clear_inline_nav_hover();
        self.compact_sidebar_open = false;
        self.accounts_modal_open = false;
        self.ytm_cookie_editor_open = false;
        self.theme_picker_open = false;
        self.eq_panel_open = false;
        self.speaker_picker_open = false;
        self.clipboard_offer = None;
        self.add_to_playlist_modal = None;
        self.add_to_playlist_filter_input.clear();
        self.select_tab(NavTab::Playlists);
        self.create_playlist_title_input = TextEdit::new("Late Night Synth");
        self.create_playlist_description_input = TextEdit::new("Driving beats and analog grooves");
        self.create_playlist_modal = Some(CreatePlaylistModalState {
            privacy: PlaylistPrivacy::Private,
            provider: MusicProvider::YouTubeMusic,
            seed_track: None,
            is_submitting: false,
            error: None,
        });
    }

    pub fn open_add_to_playlist_modal_demo(&mut self) {
        self.load_demo_unified_home();
        self.context_menu = None;
        self.clear_inline_nav_hover();
        self.compact_sidebar_open = false;
        self.accounts_modal_open = false;
        self.ytm_cookie_editor_open = false;
        self.theme_picker_open = false;
        self.eq_panel_open = false;
        self.speaker_picker_open = false;
        self.clipboard_offer = None;
        self.create_playlist_modal = None;
        self.create_playlist_title_input.clear();
        self.create_playlist_description_input.clear();
        let track = self
            .queue
            .iter()
            .find(|t| t.provider == MusicProvider::YouTubeMusic)
            .cloned()
            .or_else(|| self.ytm_cache.library.liked_songs.first().cloned())
            .unwrap_or_else(|| {
                demo_track(
                    "demo-instant-crush",
                    "Instant Crush (feat. Julian Casablancas)",
                    "Daft Punk",
                    Some("Random Access Memories"),
                    "5:37",
                    337.0,
                    "demo://cover-1",
                    true,
                )
            });
        self.add_to_playlist_filter_input = TextEdit::new("");
        self.add_to_playlist_modal = Some(AddToPlaylistModalState {
            track,
            submitting_playlist_id: None,
            error: None,
        });
    }

    pub fn load_demo_artist(&mut self) {
        self.load_demo_home();
        self.push_nav_snapshot();
        let detail = demo_daft_punk_artist(
            MusicProvider::YouTubeMusic,
            "UC_demo_daft_punk",
            &mut self.artwork,
        );
        self.active_tab = NavTab::Collection;
        self.previous_tab = NavTab::Home;
        self.active_collection_provider = Some(detail.provider);
        self.active_collection_id = Some(detail.browse_id.clone());
        self.active_collection_kind = Some(detail.kind);
        self.is_loading_collection = false;
        self.collection_error = None;
        self.artist_top_songs_expanded = false;
        self.is_loading_artist_more_tracks = false;
        self.artist_liked_songs_expanded = false;
        self.store_cached_collection(&detail);
        self.collection = Some(detail);
    }

    pub fn load_demo_search(&mut self) {
        self.load_demo_home();
        self.active_tab = NavTab::Search;
        self.previous_tab = NavTab::Home;
        self.search_input = TextEdit::new("Daft Punk");
        self.search_filter = SearchFilter::All;
        self.search_liked_songs_expanded = false;
        self.is_searching = false;
        self.search_error = None;

        let songs = vec![
            demo_track(
                "demo-instant-crush",
                "Instant Crush (feat. Julian Casablancas)",
                "Daft Punk",
                Some("Random Access Memories"),
                "5:37",
                337.0,
                "demo://cover-1",
                true,
            ),
            demo_track(
                "demo-veridis-quo",
                "Veridis Quo",
                "Daft Punk",
                Some("Discovery"),
                "5:45",
                345.0,
                "demo://cover-13",
                true,
            ),
            demo_track(
                "demo-digital-love",
                "Digital Love",
                "Daft Punk",
                Some("Discovery"),
                "4:58",
                298.0,
                "demo://cover-13",
                false,
            ),
            demo_track(
                "demo-something-about-us",
                "Something About Us",
                "Daft Punk",
                Some("Discovery"),
                "3:51",
                231.0,
                "demo://cover-13",
                true,
            ),
            demo_track(
                "demo-giorgio",
                "Giorgio by Moroder",
                "Daft Punk",
                Some("Random Access Memories"),
                "9:04",
                544.0,
                "demo://cover-1",
                false,
            ),
        ];

        let albums = vec![
            BrowseSummary {
                provider: MusicProvider::YouTubeMusic,
                browse_id: "MPREb_demo_ram".to_string(),
                title: "Random Access Memories".to_string(),
                subtitle: "2013 · Album".to_string(),
                kind: BrowseKind::Album,
                thumbnail_url: Some("demo://cover-1".to_string()),
                playlist_id: None,
                artist_browse_id: Some("UC_demo_daft_punk".to_string()),
                artist_name: Some("Daft Punk".to_string()),
            },
            BrowseSummary {
                provider: MusicProvider::YouTubeMusic,
                browse_id: "MPREb_demo_discovery".to_string(),
                title: "Discovery".to_string(),
                subtitle: "2001 · Album".to_string(),
                kind: BrowseKind::Album,
                thumbnail_url: Some("demo://cover-13".to_string()),
                playlist_id: None,
                artist_browse_id: Some("UC_demo_daft_punk".to_string()),
                artist_name: Some("Daft Punk".to_string()),
            },
            BrowseSummary {
                provider: MusicProvider::YouTubeMusic,
                browse_id: "MPREb_demo_homework".to_string(),
                title: "Homework".to_string(),
                subtitle: "1997 · Album".to_string(),
                kind: BrowseKind::Album,
                thumbnail_url: Some("demo://cover-14".to_string()),
                playlist_id: None,
                artist_browse_id: Some("UC_demo_daft_punk".to_string()),
                artist_name: Some("Daft Punk".to_string()),
            },
            BrowseSummary {
                provider: MusicProvider::YouTubeMusic,
                browse_id: "MPREb_demo_alive_2007".to_string(),
                title: "Alive 2007".to_string(),
                subtitle: "2007 · Live Album".to_string(),
                kind: BrowseKind::Album,
                thumbnail_url: Some("demo://cover-15".to_string()),
                playlist_id: None,
                artist_browse_id: Some("UC_demo_daft_punk".to_string()),
                artist_name: Some("Daft Punk".to_string()),
            },
        ];

        let artists = vec![
            BrowseSummary {
                provider: MusicProvider::YouTubeMusic,
                browse_id: "UC_demo_justice".to_string(),
                title: "Justice".to_string(),
                subtitle: "Artist · 7.2M monthly listeners".to_string(),
                kind: BrowseKind::Artist,
                thumbnail_url: Some("demo://cover-16".to_string()),
                playlist_id: None,
                artist_browse_id: None,
                artist_name: None,
            },
            BrowseSummary {
                provider: MusicProvider::YouTubeMusic,
                browse_id: "UC_demo_parcels".to_string(),
                title: "Parcels".to_string(),
                subtitle: "Artist · 4.8M monthly listeners".to_string(),
                kind: BrowseKind::Artist,
                thumbnail_url: Some("demo://cover-17".to_string()),
                playlist_id: None,
                artist_browse_id: None,
                artist_name: None,
            },
            BrowseSummary {
                provider: MusicProvider::YouTubeMusic,
                browse_id: "UC_demo_air".to_string(),
                title: "Air".to_string(),
                subtitle: "Artist · 5.6M monthly listeners".to_string(),
                kind: BrowseKind::Artist,
                thumbnail_url: Some("demo://cover-18".to_string()),
                playlist_id: None,
                artist_browse_id: None,
                artist_name: None,
            },
        ];

        let playlists = vec![
            BrowseSummary {
                provider: MusicProvider::YouTubeMusic,
                browse_id: "VLPL_demo_dp_essentials".to_string(),
                title: "Presenting Daft Punk".to_string(),
                subtitle: "YouTube Music · 30 songs".to_string(),
                kind: BrowseKind::Playlist,
                thumbnail_url: Some("demo://cover-19".to_string()),
                playlist_id: None,
                artist_browse_id: None,
                artist_name: None,
            },
            BrowseSummary {
                provider: MusicProvider::YouTubeMusic,
                browse_id: "VLPL_demo_french_touch".to_string(),
                title: "French Touch Classics".to_string(),
                subtitle: "YouTube Music · 45 songs".to_string(),
                kind: BrowseKind::Playlist,
                thumbnail_url: Some("demo://cover-20".to_string()),
                playlist_id: None,
                artist_browse_id: None,
                artist_name: None,
            },
        ];

        self.search_seq = self.search_seq.wrapping_add(1);
        self.ytm_cache.search_seq = self.search_seq;
        self.ytm_cache.search_results = Some(SearchResults {
            query: "Daft Punk".to_string(),
            filter: SearchFilter::All,
            top_result: Some(ShelfItem::Browse(BrowseSummary {
                provider: MusicProvider::YouTubeMusic,
                browse_id: "UC_demo_daft_punk".to_string(),
                title: "Daft Punk".to_string(),
                subtitle: "Artist · 28.4M monthly listeners".to_string(),
                kind: BrowseKind::Artist,
                thumbnail_url: Some("demo://cover-1".to_string()),
                playlist_id: None,
                artist_browse_id: None,
                artist_name: None,
            })),
            songs,
            albums,
            artists,
            playlists,
        });
        self.spotify_cache.search_results = None;
        self.rebuild_pooled_search();
    }

    pub fn load_demo_history(&mut self) {
        self.load_demo_home();
        self.active_tab = NavTab::History;
        self.previous_tab = NavTab::Home;
        self.auth = Some(AuthCredentials {
            cookie: "demo".to_string(),
            account_label: Some("Alex Rivera".to_string()),
            auth_user: Some("0".to_string()),
        });
        self.local_history.clear();
        self.session_signals = SessionSignalsLog::in_memory();
        self.current_play_seq = 0;
        self.last_departed_play_seq = 0;
        self.last_replay_signal_at = None;
        self.ytm_cache.has_loaded_cloud_history = true;
        self.ytm_cache.is_loading_history = false;
        self.ytm_cache.history_error = None;
        self.ytm_cache.cloud_history = vec![
            HistorySection {
                title: "Today".to_string(),
                tracks: vec![
                    demo_track(
                        "demo-instant-crush",
                        "Instant Crush (feat. Julian Casablancas)",
                        "Daft Punk",
                        Some("Random Access Memories"),
                        "5:37",
                        337.0,
                        "demo://cover-1",
                        true,
                    ),
                    demo_track(
                        "demo-let-it-happen",
                        "Let It Happen",
                        "Tame Impala",
                        Some("Currents"),
                        "7:46",
                        466.0,
                        "demo://cover-2",
                        true,
                    ),
                    demo_track(
                        "demo-time-you-and-i",
                        "Time (You and I)",
                        "Khruangbin",
                        Some("Mordechai"),
                        "5:42",
                        342.0,
                        "demo://cover-4",
                        false,
                    ),
                    demo_track(
                        "demo-feather",
                        "Feather (feat. Cise Starr & Akin)",
                        "Nujabes",
                        Some("Modal Soul"),
                        "2:55",
                        175.0,
                        "demo://cover-3",
                        false,
                    ),
                ],
            },
            HistorySection {
                title: "Yesterday".to_string(),
                tracks: vec![
                    demo_track(
                        "demo-weird-fishes",
                        "Weird Fishes / Arpeggi",
                        "Radiohead",
                        Some("In Rainbows"),
                        "5:18",
                        318.0,
                        "demo://cover-5",
                        true,
                    ),
                    demo_track(
                        "demo-nights",
                        "Nights",
                        "Frank Ocean",
                        Some("Blonde"),
                        "5:07",
                        307.0,
                        "demo://cover-6",
                        false,
                    ),
                    demo_track(
                        "demo-kerala",
                        "Kerala",
                        "Bonobo",
                        Some("Migration"),
                        "3:57",
                        237.0,
                        "demo://cover-7",
                        true,
                    ),
                    demo_track(
                        "demo-veridis-quo",
                        "Veridis Quo",
                        "Daft Punk",
                        Some("Discovery"),
                        "5:45",
                        345.0,
                        "demo://cover-13",
                        true,
                    ),
                ],
            },
            HistorySection {
                title: "Last week".to_string(),
                tracks: vec![
                    demo_track(
                        "demo-tieduprightnow",
                        "Tieduprightnow",
                        "Parcels",
                        Some("Parcels"),
                        "4:10",
                        250.0,
                        "demo://cover-9",
                        false,
                    ),
                    demo_track(
                        "demo-la-femme-dargent",
                        "La femme d'argent",
                        "Air",
                        Some("Moon Safari"),
                        "7:11",
                        431.0,
                        "demo://cover-11",
                        true,
                    ),
                    demo_track(
                        "demo-around-the-world",
                        "Around the World",
                        "Daft Punk",
                        Some("Homework"),
                        "7:09",
                        429.0,
                        "demo://cover-14",
                        false,
                    ),
                ],
            },
        ];
        self.rebuild_merged_history();
    }

    fn seed_demo_playback(&mut self, tracks: Vec<Track>) {
        self.replace_queue_entries(tracks, &QueueOrigin::User);
        self.queue_index = Some(0);
        self.sync_current_track_source();
        self.playback = PlaybackSnapshot {
            provider: MusicProvider::YouTubeMusic,
            track_id: Some("demo-instant-crush".to_string()),
            status: PlaybackStatus::Playing,
            position_secs: 142.0,
            duration_secs: 337.0,
            volume: 0.78,
            is_muted: false,
            error: None,
            codec: None,
            bitrate_kbps: None,
        };
        self.last_poll_position = 142.0;
    }

    fn advance_play_seq(&mut self) {
        self.current_play_seq = self.current_play_seq.wrapping_add(1);
        if self.current_play_seq == 0 {
            self.current_play_seq = 1;
        }
    }

    fn current_played_secs(&self) -> f64 {
        if !self.is_demo_scene {
            let live = self.audio.snapshot();
            if live.track_id == self.playback.track_id && live.position_secs > 0.0 {
                return live.position_secs;
            }
        }
        self.playback.position_secs
    }

    fn current_duration_opt(&self) -> Option<f64> {
        let dur = self.effective_duration();
        (dur.is_finite() && dur > 0.0).then_some(dur)
    }

    fn can_record_replay_signal(&self) -> bool {
        self.last_replay_signal_at
            .is_none_or(|t| t.elapsed() >= REPLAY_COOLDOWN)
    }

    fn record_replay_signal(
        &mut self,
        track: Track,
        played_secs: f64,
        duration_secs: Option<f64>,
        reason: &str,
    ) -> bool {
        if !self.can_record_replay_signal() {
            return false;
        }
        self.session_signals.record(
            SessionSignalKind::Replayed,
            track,
            Some(played_secs),
            duration_secs,
            Some(reason),
            self.current_track_source,
        );
        self.last_replay_signal_at = Some(Instant::now());
        true
    }

    fn record_current_track_departure(
        &mut self,
        ended_naturally: bool,
        explicit_skip: bool,
        reason: &str,
    ) {
        if self.current_play_seq == 0 || self.last_departed_play_seq == self.current_play_seq {
            return;
        }
        let Some(track) = self.current_track().cloned() else {
            return;
        };
        if !ended_naturally && self.playback.status == PlaybackStatus::Error {
            self.last_departed_play_seq = self.current_play_seq;
            return;
        }
        let duration_secs = self.current_duration_opt();
        let mut played_secs = self.current_played_secs();
        if ended_naturally
            && played_secs <= 0.0
            && let Some(dur) = duration_secs
        {
            played_secs = dur;
        }
        if !ended_naturally && self.playback.status == PlaybackStatus::Stopped && played_secs < 1.5
        {
            return;
        }
        self.last_departed_play_seq = self.current_play_seq;
        if let Some(kind) =
            classify_track_departure(played_secs, duration_secs, ended_naturally, explicit_skip)
        {
            self.session_signals.record(
                kind,
                track,
                Some(played_secs),
                duration_secs,
                Some(reason),
                self.current_track_source,
            );
        }
    }

    fn record_track_switch_or_replay(
        &mut self,
        next_provider: MusicProvider,
        next_video_id: &str,
        reason: &str,
        explicit_skip: bool,
    ) {
        let Some(cur) = self.current_track().cloned() else {
            return;
        };
        if cur.provider == next_provider && cur.video_id == next_video_id {
            let was_ended = self.playback.status == PlaybackStatus::Ended;
            if !was_ended
                && self.current_play_seq != 0
                && self.last_departed_play_seq == self.current_play_seq
            {
                return;
            }
            let dur = self.current_duration_opt();
            let played = self.current_played_secs();
            let played_for_signal = if was_ended && played <= 0.0 {
                dur.unwrap_or(0.0)
            } else {
                played
            };
            if was_ended || played_for_signal >= REPLAY_RESTART_THRESHOLD_SECS {
                self.record_replay_signal(cur, played_for_signal, dur, "same_track");
            }
            self.last_departed_play_seq = self.current_play_seq;
        } else {
            self.record_current_track_departure(false, explicit_skip, reason);
        }
    }

    fn record_like_signal(
        &mut self,
        provider: MusicProvider,
        video_id: &str,
        liked: bool,
        sample_track: Option<Track>,
        reason: &str,
    ) {
        let mut track = sample_track
            .or_else(|| self.find_known_track_for(provider, video_id))
            .unwrap_or_else(|| Track {
                provider,
                video_id: video_id.to_string(),
                title: video_id.to_string(),
                artist: String::new(),
                artist_browse_id: None,
                album: None,
                album_browse_id: None,
                duration_text: None,
                duration_secs: None,
                thumbnail_url: None,
                playlist_id: None,
                set_video_id: None,
                is_liked: liked,
            });
        track.is_liked = liked;
        let (played_secs, duration_secs) = if self.is_track_current_for(provider, video_id) {
            (
                Some(self.current_played_secs()),
                self.current_duration_opt().or(track.duration_secs),
            )
        } else {
            (None, track.duration_secs)
        };
        let queued_by = if self.is_track_current_for(provider, video_id) {
            self.current_track_source
        } else {
            self.queue
                .iter()
                .position(|t| t.provider == provider && t.video_id == video_id)
                .and_then(|idx| self.queue_meta.get(idx).map(QueueEntryMeta::source))
        };
        let kind = if liked {
            SessionSignalKind::Liked
        } else {
            SessionSignalKind::Unliked
        };
        self.session_signals.record(
            kind,
            track,
            played_secs,
            duration_secs,
            Some(reason),
            queued_by,
        );
    }

    pub(crate) fn handle_track_ended(&mut self, ended_id: &str) -> bool {
        let is_current = self
            .current_track()
            .is_some_and(|t| t.video_id == ended_id);
        if !is_current {
            return false;
        }
        self.record_current_track_departure(true, false, "ended");
        if self.repeat_mode == RepeatMode::One {
            self.start_playback_for_current();
            self.prefetch_next_track();
        } else if let Some(idx) = self.queue_index
            && idx + 1 < self.queue.len()
        {
            self.queue_index = Some(idx + 1);
            self.sync_current_track_source();
            self.start_playback_for_current();
            self.prefetch_next_track();
        } else if self.repeat_mode == RepeatMode::All && !self.queue.is_empty() {
            self.queue_index = Some(0);
            self.sync_current_track_source();
            self.start_playback_for_current();
            self.prefetch_next_track();
        } else {
            self.playback.status = PlaybackStatus::Ended;
        }
        true
    }

    fn start_playback_for_current(&mut self) {
        let Some(track) = self.current_track().cloned() else {
            return;
        };
        let is_same_track = self.playback.provider == track.provider
            && self.playback.track_id.as_deref() == Some(track.video_id.as_str());
        self.advance_play_seq();
        if !is_same_track {
            self.last_replay_signal_at = None;
        }
        self.queue_end_rearm_done_for_track = None;
        if self.last_webkit_prebuffer_video_id.as_deref() == Some(track.video_id.as_str()) {
            self.last_webkit_prebuffer_video_id = None;
        }
        if self
            .pending_hover_prebuffer
            .as_ref()
            .is_some_and(|p| p.provider == track.provider && p.video_id == track.video_id)
        {
            self.pending_hover_prebuffer = None;
        }
        self.scrub_preview_secs = None;
        self.playback.provider = track.provider;
        self.playback.track_id = Some(track.video_id.clone());
        self.playback.position_secs = 0.0;
        self.playback.duration_secs = track.duration_secs.unwrap_or(0.0);
        self.playback.error = None;
        self.playback.codec = None;
        self.playback.bitrate_kbps = None;
        self.last_poll_position = 0.0;

        if self.is_demo_scene {
            self.playback.status = PlaybackStatus::Playing;
            return;
        }

        if let Some(ref url) = track.thumbnail_url {
            self.artwork.request_url_high(url);
        }
        self.record_play_to_history(track.clone());
        self.playback.status = PlaybackStatus::Buffering;
        self.audio
            .play_track_for_provider(track.video_id, track.provider, track.duration_secs);
        self.sync_now_playing();
        if self.has_next_track() {
            self.prefetch_next_track();
        } else {
            self.pending_queue_prebuffer = None;
        }
    }

    pub fn handle_track_hover_prebuffer(
        &mut self,
        provider: MusicProvider,
        video_id: &str,
        inside: bool,
        tx: &mut Tx,
    ) {
        if self.is_demo_scene || provider != MusicProvider::YouTubeMusic {
            return;
        }
        let trimmed = video_id.trim();
        if trimmed.is_empty() {
            return;
        }
        self.set_hover_prebuffer_state(provider, trimmed, inside, Instant::now(), Some(tx));
    }

    fn set_hover_prebuffer_state(
        &mut self,
        provider: MusicProvider,
        video_id: &str,
        inside: bool,
        now: Instant,
        tx: Option<&mut Tx>,
    ) {
        let delay = TRACK_HOVER_PREBUFFER_DELAY;
        if inside {
            if self.is_track_current_for(provider, video_id) {
                self.pending_hover_prebuffer = None;
                if let Some(tx) = tx {
                    tx.cancel_wake(TRACK_HOVER_PREBUFFER_WAKE_KEY);
                }
                return;
            }
            if let Some(pending) = &self.pending_hover_prebuffer
                && pending.provider == provider
                && pending.video_id == video_id
            {
                if !pending.triggered
                    && let Some(tx) = tx
                {
                    let elapsed = now.saturating_duration_since(pending.started_at);
                    let remaining = delay
                        .saturating_sub(elapsed)
                        .max(Duration::from_millis(1));
                    tx.wake_after_key(TRACK_HOVER_PREBUFFER_WAKE_KEY, remaining);
                }
                return;
            }
            self.pending_hover_prebuffer = Some(PendingHoverPrebuffer {
                provider,
                video_id: video_id.to_string(),
                started_at: now,
                triggered: false,
            });
            if let Some(tx) = tx {
                tx.wake_after_key(TRACK_HOVER_PREBUFFER_WAKE_KEY, delay);
            }
        } else if self
            .pending_hover_prebuffer
            .as_ref()
            .is_some_and(|p| p.provider == provider && p.video_id == video_id)
        {
            self.pending_hover_prebuffer = None;
            if let Some(tx) = tx {
                tx.cancel_wake(TRACK_HOVER_PREBUFFER_WAKE_KEY);
            }
        }
    }

    fn prewarm_clipboard_track(&mut self, video_id: &str, tx: &mut Tx) {
        self.prewarm_clipboard_track_at(video_id, Instant::now(), Some(tx));
    }

    fn prewarm_clipboard_track_at(
        &mut self,
        video_id: &str,
        now: Instant,
        tx: Option<&mut Tx>,
    ) {
        if self.is_demo_scene {
            return;
        }
        let trimmed = video_id.trim();
        if trimmed.is_empty()
            || self.is_track_current_for(MusicProvider::YouTubeMusic, trimmed)
        {
            return;
        }
        if self.last_webkit_prebuffer_video_id.as_deref() != Some(trimmed) {
            self.audio.prewarm_head(trimmed.to_string(), true);
            self.last_webkit_prebuffer_at = Some(now);
            self.last_webkit_prebuffer_video_id = Some(trimmed.to_string());
        }
        self.pending_queue_prebuffer = None;
        if let Some(tx) = tx {
            tx.cancel_wake(WEBKIT_QUEUE_NEXT_WAKE_KEY);
        }
    }

    fn next_queue_youtube_video_id(&self) -> Option<String> {
        let cur = self.queue_index?;
        let next = self.queue.get(cur + 1)?;
        if next.provider != MusicProvider::YouTubeMusic {
            return None;
        }
        let trimmed = next.video_id.trim();
        if trimmed.is_empty() {
            return None;
        }
        Some(trimmed.to_string())
    }

    fn poll_webkit_prebuffers(&mut self, now: Instant, mut tx: Option<&mut Tx>) {
        if self.is_demo_scene {
            return;
        }

        if let Some(pending) = self.pending_hover_prebuffer.as_ref()
            && !pending.triggered
        {
            if self.is_track_current_for(pending.provider, &pending.video_id) {
                self.pending_hover_prebuffer = None;
                if let Some(tx) = tx.as_deref_mut() {
                    tx.cancel_wake(TRACK_HOVER_PREBUFFER_WAKE_KEY);
                }
            } else {
                let delay = TRACK_HOVER_PREBUFFER_DELAY;
                let elapsed = now.saturating_duration_since(pending.started_at);
                if elapsed < delay {
                    let remaining = (delay - elapsed).max(Duration::from_millis(1));
                    if let Some(tx) = tx.as_deref_mut() {
                        tx.wake_after_key(TRACK_HOVER_PREBUFFER_WAKE_KEY, remaining);
                    }
                } else if self.last_webkit_prebuffer_video_id.as_deref()
                    == Some(pending.video_id.as_str())
                {
                    if let Some(p) = self.pending_hover_prebuffer.as_mut() {
                        p.triggered = true;
                    }
                    if let Some(tx) = tx.as_deref_mut() {
                        tx.cancel_wake(TRACK_HOVER_PREBUFFER_WAKE_KEY);
                    }
                } else if let Some(last_at) = self.last_webkit_prebuffer_at
                    && now.saturating_duration_since(last_at) < WEBKIT_PREBUFFER_COOLDOWN
                {
                    let cooldown_elapsed = now.saturating_duration_since(last_at);
                    let remaining = (WEBKIT_PREBUFFER_COOLDOWN - cooldown_elapsed)
                        .max(Duration::from_millis(1));
                    if let Some(tx) = tx.as_deref_mut() {
                        tx.wake_after_key(TRACK_HOVER_PREBUFFER_WAKE_KEY, remaining);
                    }
                } else {
                    let vid = pending.video_id.clone();
                    if let Some(p) = self.pending_hover_prebuffer.as_mut() {
                        p.triggered = true;
                    }
                    self.audio.prewarm_head(vid.clone(), true);
                    self.last_webkit_prebuffer_at = Some(now);
                    self.last_webkit_prebuffer_video_id = Some(vid);
                    self.pending_queue_prebuffer = None;
                    if let Some(tx) = tx.as_deref_mut() {
                        tx.cancel_wake(TRACK_HOVER_PREBUFFER_WAKE_KEY);
                        tx.cancel_wake(WEBKIT_QUEUE_NEXT_WAKE_KEY);
                    }
                }
            }
        }

        if let Some(pending) = self.pending_queue_prebuffer.as_ref() {
            if now < pending.ready_at {
                let remaining = pending
                    .ready_at
                    .saturating_duration_since(now)
                    .max(Duration::from_millis(1));
                if let Some(tx) = tx.as_deref_mut() {
                    tx.wake_after_key(WEBKIT_QUEUE_NEXT_WAKE_KEY, remaining);
                }
            } else if let Some(last_at) = self.last_webkit_prebuffer_at
                && now.saturating_duration_since(last_at) < WEBKIT_PREBUFFER_COOLDOWN
            {
                let cooldown_elapsed = now.saturating_duration_since(last_at);
                let remaining = (WEBKIT_PREBUFFER_COOLDOWN - cooldown_elapsed)
                    .max(Duration::from_millis(1));
                if let Some(tx) = tx.as_deref_mut() {
                    tx.wake_after_key(WEBKIT_QUEUE_NEXT_WAKE_KEY, remaining);
                }
            } else if let Some(pending) = self.pending_queue_prebuffer.take() {
                if let Some(tx) = tx {
                    tx.cancel_wake(WEBKIT_QUEUE_NEXT_WAKE_KEY);
                }
                let still_next = self.next_queue_youtube_video_id().as_deref()
                    == Some(pending.video_id.as_str());
                if still_next
                    && !self.is_track_current_for(MusicProvider::YouTubeMusic, &pending.video_id)
                    && self.last_webkit_prebuffer_video_id.as_deref()
                        != Some(pending.video_id.as_str())
                {
                    self.audio.prefetch_for_provider(
                        pending.video_id.clone(),
                        MusicProvider::YouTubeMusic,
                    );
                    self.last_webkit_prebuffer_at = Some(now);
                    self.last_webkit_prebuffer_video_id = Some(pending.video_id);
                }
            }
        }

        if self.playback.status == PlaybackStatus::Playing
            && self.playback.duration_secs > 0.0
        {
            let remaining = self.playback.duration_secs - self.playback.position_secs;
            if remaining <= WEBKIT_QUEUE_REARM_REMAINING_SECS && remaining > 0.5 {
                let has_active_hover = self.pending_hover_prebuffer.as_ref().is_some_and(|p| {
                    !p.triggered
                        || now.saturating_duration_since(p.started_at) < Duration::from_secs(2)
                });
                let cooldown_elapsed = self.last_webkit_prebuffer_at.is_none_or(|t| {
                    now.saturating_duration_since(t) >= WEBKIT_PREBUFFER_COOLDOWN
                });
                if self.pending_queue_prebuffer.is_none()
                    && !has_active_hover
                    && cooldown_elapsed
                    && let (Some(cur_id), Some(next_id)) = (
                        self.playback.track_id.clone(),
                        self.next_queue_youtube_video_id(),
                    )
                    && cur_id != next_id
                    && self.last_webkit_prebuffer_video_id.as_deref() != Some(next_id.as_str())
                    && self
                        .queue_end_rearm_done_for_track
                        .as_ref()
                        .is_none_or(|(c, n)| c != &cur_id || n != &next_id)
                {
                    self.audio
                        .prefetch_for_provider(next_id.clone(), MusicProvider::YouTubeMusic);
                    self.last_webkit_prebuffer_at = Some(now);
                    self.last_webkit_prebuffer_video_id = Some(next_id.clone());
                    self.queue_end_rearm_done_for_track = Some((cur_id, next_id));
                }
            }
        }
    }

    #[allow(dead_code)]
    pub fn prewarm_track_head(&self, provider: MusicProvider, video_id: &str) {
        if self.is_demo_scene || provider != MusicProvider::YouTubeMusic {
            return;
        }
        let trimmed = video_id.trim();
        if !trimmed.is_empty() && !self.is_track_current_for(provider, trimmed) {
            self.audio.prewarm_head(trimmed.to_string(), true);
        }
    }

    fn prewarm_visible_tracks<I>(&self, video_ids: I)
    where
        I: IntoIterator<Item = String>,
    {
        if self.is_demo_scene {
            return;
        }
        let mut seen = HashSet::new();
        for id in video_ids {
            let trimmed = id.trim();
            if trimmed.is_empty() || !seen.insert(trimmed.to_string()) {
                continue;
            }
            self.audio.prewarm_head(trimmed.to_string(), false);
            if seen.len() >= 4 {
                break;
            }
        }
    }

    fn prefetch_next_track(&mut self) {
        self.prefetch_next_track_at(Instant::now());
    }

    fn prefetch_next_track_at(&mut self, now: Instant) {
        if self.is_demo_scene {
            return;
        }
        if let Some(next_id) = self.next_queue_youtube_video_id()
            && !self.is_track_current_for(MusicProvider::YouTubeMusic, &next_id)
        {
            if self
                .queue_end_rearm_done_for_track
                .as_ref()
                .is_some_and(|(_, done_next)| done_next != &next_id)
            {
                self.queue_end_rearm_done_for_track = None;
            }
            self.pending_queue_prebuffer = Some(PendingQueuePrebuffer {
                video_id: next_id,
                ready_at: now + WEBKIT_QUEUE_NEXT_DELAY,
            });
            wake_ui(&self.waker);
        } else {
            self.pending_queue_prebuffer = None;
            self.queue_end_rearm_done_for_track = None;
        }
    }

    fn find_track_by_id(&self, provider: MusicProvider, video_id: &str) -> Option<Track> {
        if let Some(t) = self
            .queue
            .iter()
            .find(|t| t.provider == provider && t.video_id == video_id)
        {
            return Some(t.clone());
        }
        let cache = self.cache(provider);
        for shelf in &cache.home_shelves {
            for item in &shelf.items {
                if let ShelfItem::Track(t) = item
                    && t.provider == provider
                    && t.video_id == video_id
                {
                    return Some(t.clone());
                }
            }
        }
        if let Some(ref res) = cache.search_results {
            if let Some(ShelfItem::Track(t)) = &res.top_result
                && t.provider == provider
                && t.video_id == video_id
            {
                return Some(t.clone());
            }
            if let Some(t) = res
                .songs
                .iter()
                .find(|t| t.provider == provider && t.video_id == video_id)
            {
                return Some(t.clone());
            }
        }
        if let Some(ref col) = self.collection
            && col.provider == provider
            && let Some(t) = col
                .tracks
                .iter()
                .find(|t| t.provider == provider && t.video_id == video_id)
        {
            return Some(t.clone());
        }
        if let Some(t) = cache
            .library
            .liked_songs
            .iter()
            .find(|t| t.provider == provider && t.video_id == video_id)
        {
            return Some(t.clone());
        }
        for section in &cache.cloud_history {
            if let Some(t) = section
                .tracks
                .iter()
                .find(|t| t.provider == provider && t.video_id == video_id)
            {
                return Some(t.clone());
            }
        }
        for entry in &self.local_history {
            if entry.track.provider == provider && entry.track.video_id == video_id {
                return Some(entry.track.clone());
            }
        }
        for shelf in &self.home_shelves {
            for item in &shelf.items {
                if let ShelfItem::Track(t) = item
                    && t.provider == provider
                    && t.video_id == video_id
                {
                    return Some(t.clone());
                }
            }
        }
        if let Some(ref res) = self.search_results {
            if let Some(ShelfItem::Track(t)) = &res.top_result
                && t.provider == provider
                && t.video_id == video_id
            {
                return Some(t.clone());
            }
            if let Some(t) = res
                .songs
                .iter()
                .find(|t| t.provider == provider && t.video_id == video_id)
            {
                return Some(t.clone());
            }
        }
        if let Some(t) = self
            .library
            .liked_songs
            .iter()
            .find(|t| t.provider == provider && t.video_id == video_id)
        {
            return Some(t.clone());
        }
        for section in &self.history_sections {
            if let Some(t) = section
                .tracks
                .iter()
                .find(|t| t.provider == provider && t.video_id == video_id)
            {
                return Some(t.clone());
            }
        }
        None
    }

    fn apply_like_locally(
        &mut self,
        provider: MusicProvider,
        video_id: &str,
        liked: bool,
        sample: Option<Track>,
    ) {
        for track in &mut self.queue {
            if track.provider == provider && track.video_id == video_id {
                track.is_liked = liked;
            }
        }
        if let Some(ref mut collection) = self.collection
            && collection.provider == provider
        {
            for track in &mut collection.tracks {
                if track.provider == provider && track.video_id == video_id {
                    track.is_liked = liked;
                }
            }
        }
        for (_, cached) in &mut self.collection_cache {
            if cached.provider == provider {
                for track in &mut cached.tracks {
                    if track.provider == provider && track.video_id == video_id {
                        track.is_liked = liked;
                    }
                }
            }
        }
        for snap in self.nav_history.iter_mut().chain(self.nav_forward.iter_mut()) {
            if let Some(ref mut cached) = snap.collection
                && cached.provider == provider
            {
                for track in &mut cached.tracks {
                    if track.provider == provider && track.video_id == video_id {
                        track.is_liked = liked;
                    }
                }
            }
        }
        {
            let cache = self.cache_mut(provider);
            for shelf in &mut cache.home_shelves {
                for item in &mut shelf.items {
                    if let ShelfItem::Track(track) = item
                        && track.provider == provider
                        && track.video_id == video_id
                    {
                        track.is_liked = liked;
                    }
                }
            }
            if let Some(ref mut results) = cache.search_results {
                if let Some(ShelfItem::Track(track)) = &mut results.top_result
                    && track.provider == provider
                    && track.video_id == video_id
                {
                    track.is_liked = liked;
                }
                for track in &mut results.songs {
                    if track.provider == provider && track.video_id == video_id {
                        track.is_liked = liked;
                    }
                }
            }
            if liked {
                if let Some(existing) = cache
                    .library
                    .liked_songs
                    .iter_mut()
                    .find(|t| t.provider == provider && t.video_id == video_id)
                {
                    existing.is_liked = true;
                } else if let Some(mut track) = sample.clone() {
                    track.provider = provider;
                    track.is_liked = true;
                    cache.library.liked_songs.insert(0, track);
                }
            } else {
                cache
                    .library
                    .liked_songs
                    .retain(|t| !(t.provider == provider && t.video_id == video_id));
            }
            for section in &mut cache.cloud_history {
                for track in &mut section.tracks {
                    if track.provider == provider && track.video_id == video_id {
                        track.is_liked = liked;
                    }
                }
            }
        }
        for shelf in &mut self.home_shelves {
            for item in &mut shelf.items {
                if let ShelfItem::Track(track) = item
                    && track.provider == provider
                    && track.video_id == video_id
                {
                    track.is_liked = liked;
                }
            }
        }
        if let Some(ref mut results) = self.search_results {
            if let Some(ShelfItem::Track(track)) = &mut results.top_result
                && track.provider == provider
                && track.video_id == video_id
            {
                track.is_liked = liked;
            }
            for track in &mut results.songs {
                if track.provider == provider && track.video_id == video_id {
                    track.is_liked = liked;
                }
            }
        }
        if self.connected_providers().contains(&provider) {
            self.rebuild_pooled_library();
        } else if liked {
            if let Some(existing) = self
                .library
                .liked_songs
                .iter_mut()
                .find(|t| t.provider == provider && t.video_id == video_id)
            {
                existing.is_liked = true;
            } else if let Some(mut track) = sample {
                track.provider = provider;
                track.is_liked = true;
                self.library.liked_songs.insert(0, track);
            }
        } else {
            self.library
                .liked_songs
                .retain(|t| !(t.provider == provider && t.video_id == video_id));
        }
        for section in &mut self.history_sections {
            for track in &mut section.tracks {
                if track.provider == provider && track.video_id == video_id {
                    track.is_liked = liked;
                }
            }
        }
        if history::sync_like_in_local_history(&mut self.local_history, provider, video_id, liked)
            && !self.is_demo_scene
        {
            let _ = history::save_local_history(&self.local_history);
        }
    }
}

fn cache_contains_track(cache: &ProviderViewCache, video_id: &str) -> bool {
    if cache.home_shelves.iter().any(|shelf| {
        shelf
            .items
            .iter()
            .any(|item| matches!(item, ShelfItem::Track(t) if t.video_id == video_id))
    }) {
        return true;
    }
    if let Some(ref res) = cache.search_results {
        if matches!(&res.top_result, Some(ShelfItem::Track(t)) if t.video_id == video_id) {
            return true;
        }
        if res.songs.iter().any(|t| t.video_id == video_id) {
            return true;
        }
    }
    if cache
        .library
        .liked_songs
        .iter()
        .any(|t| t.video_id == video_id)
    {
        return true;
    }
    cache
        .cloud_history
        .iter()
        .any(|sec| sec.tracks.iter().any(|t| t.video_id == video_id))
}

fn shelf_item_dedup_key(item: &ShelfItem) -> (MusicProvider, u8, String) {
    match item {
        ShelfItem::Track(t) => (t.provider, 0, t.video_id.trim().to_string()),
        ShelfItem::Browse(b) => (b.provider, 1, b.browse_id.trim().to_string()),
    }
}

fn interleave_shelf_items(a: &[ShelfItem], b: &[ShelfItem]) -> Vec<ShelfItem> {
    let mut out = Vec::with_capacity(a.len() + b.len());
    let mut seen = HashSet::new();
    let max_len = a.len().max(b.len());
    for idx in 0..max_len {
        if let Some(item) = a.get(idx)
            && seen.insert(shelf_item_dedup_key(item))
        {
            out.push(item.clone());
        }
        if let Some(item) = b.get(idx)
            && seen.insert(shelf_item_dedup_key(item))
        {
            out.push(item.clone());
        }
    }
    out
}

fn interleave_tracks(a: &[Track], b: &[Track]) -> Vec<Track> {
    let mut out = Vec::with_capacity(a.len() + b.len());
    let mut seen = HashSet::new();
    let max_len = a.len().max(b.len());
    for idx in 0..max_len {
        if let Some(track) = a.get(idx)
            && seen.insert((track.provider, track.video_id.trim().to_string()))
        {
            out.push(track.clone());
        }
        if let Some(track) = b.get(idx)
            && seen.insert((track.provider, track.video_id.trim().to_string()))
        {
            out.push(track.clone());
        }
    }
    out
}

fn interleave_browses(a: &[BrowseSummary], b: &[BrowseSummary]) -> Vec<BrowseSummary> {
    let mut out = Vec::with_capacity(a.len() + b.len());
    let mut seen = HashSet::new();
    let max_len = a.len().max(b.len());
    for idx in 0..max_len {
        if let Some(browse) = a.get(idx)
            && seen.insert((browse.provider, browse.browse_id.trim().to_string()))
        {
            out.push(browse.clone());
        }
        if let Some(browse) = b.get(idx)
            && seen.insert((browse.provider, browse.browse_id.trim().to_string()))
        {
            out.push(browse.clone());
        }
    }
    out
}

fn push_or_merge_shelf(out: &mut Vec<HomeShelf>, shelf: HomeShelf) {
    if shelf.items.is_empty() {
        return;
    }
    if let Some(existing) = out.iter_mut().find(|existing| {
        existing.layout == shelf.layout
            && existing
                .title
                .trim()
                .eq_ignore_ascii_case(shelf.title.trim())
    }) {
        existing.items = interleave_shelf_items(&existing.items, &shelf.items);
    } else {
        out.push(shelf);
    }
}

pub fn pool_home_shelves(ytm: &[HomeShelf], spotify: &[HomeShelf]) -> Vec<HomeShelf> {
    if spotify.is_empty() {
        return ytm.to_vec();
    }
    if ytm.is_empty() {
        return spotify.to_vec();
    }

    const MAX_POOLED_QUICK_PICKS: usize = 20;

    let mut out = Vec::with_capacity(ytm.len() + spotify.len());

    let yt_track_idx = ytm
        .iter()
        .position(|s| s.layout == ShelfLayout::TrackList && !s.items.is_empty());
    let sp_track_idx = spotify
        .iter()
        .position(|s| s.layout == ShelfLayout::TrackList && !s.items.is_empty());

    let merged_quick_picks = if let (Some(yi), Some(si)) = (yt_track_idx, sp_track_idx) {
        let yt_items = &ytm[yi].items;
        let sp_items = &spotify[si].items;
        let mut items = Vec::with_capacity(MAX_POOLED_QUICK_PICKS);
        let mut seen_ids: HashSet<(MusicProvider, String)> = HashSet::new();
        let mut seen_titles: HashSet<(String, String)> = HashSet::new();

        let mut push_track = |item: &ShelfItem| -> bool {
            if items.len() >= MAX_POOLED_QUICK_PICKS {
                return true;
            }
            if let ShelfItem::Track(track) = item {
                let id_key = (track.provider, track.video_id.trim().to_string());
                if !seen_ids.insert(id_key) {
                    return false;
                }
                let title_key = (
                    track.title.trim().to_lowercase(),
                    track.artist.trim().to_lowercase(),
                );
                if !title_key.0.is_empty() && !seen_titles.insert(title_key) {
                    return false;
                }
                items.push(ShelfItem::Track(track.clone()));
            }
            items.len() >= MAX_POOLED_QUICK_PICKS
        };

        let max_len = yt_items.len().max(sp_items.len());
        for idx in 0..max_len {
            if let Some(item) = yt_items.get(idx)
                && push_track(item)
            {
                break;
            }
            if let Some(item) = sp_items.get(idx)
                && push_track(item)
            {
                break;
            }
        }

        if !items.is_empty() {
            out.push(HomeShelf {
                title: "Quick picks".to_string(),
                layout: ShelfLayout::TrackList,
                items,
            });
        }
        true
    } else {
        false
    };

    let yt_rem: Vec<&HomeShelf> = ytm
        .iter()
        .enumerate()
        .filter(|(idx, _)| !(merged_quick_picks && Some(*idx) == yt_track_idx))
        .map(|(_, s)| s)
        .collect();
    let sp_rem: Vec<&HomeShelf> = spotify
        .iter()
        .enumerate()
        .filter(|(idx, _)| !(merged_quick_picks && Some(*idx) == sp_track_idx))
        .map(|(_, s)| s)
        .collect();

    let mut yt_used = vec![false; yt_rem.len()];
    let mut sp_used = vec![false; sp_rem.len()];
    let mut yi = 0usize;
    let mut si = 0usize;
    let mut take_yt = true;

    loop {
        while yi < yt_rem.len() && yt_used[yi] {
            yi += 1;
        }
        while si < sp_rem.len() && sp_used[si] {
            si += 1;
        }
        if yi >= yt_rem.len() && si >= sp_rem.len() {
            break;
        }

        let pick_yt = if yi >= yt_rem.len() {
            false
        } else if si >= sp_rem.len() {
            true
        } else {
            take_yt
        };
        take_yt = !pick_yt;

        if pick_yt {
            let shelf = yt_rem[yi];
            yt_used[yi] = true;
            yi += 1;
            let matched = sp_rem.iter().enumerate().position(|(j, other)| {
                !sp_used[j]
                    && other.layout == shelf.layout
                    && other.title.trim().eq_ignore_ascii_case(shelf.title.trim())
            });
            let combined = if let Some(j) = matched {
                sp_used[j] = true;
                HomeShelf {
                    title: shelf.title.clone(),
                    layout: shelf.layout,
                    items: interleave_shelf_items(&shelf.items, &sp_rem[j].items),
                }
            } else {
                HomeShelf {
                    title: shelf.title.clone(),
                    layout: shelf.layout,
                    items: interleave_shelf_items(&shelf.items, &[]),
                }
            };
            push_or_merge_shelf(&mut out, combined);
        } else {
            let shelf = sp_rem[si];
            sp_used[si] = true;
            si += 1;
            let matched = yt_rem.iter().enumerate().position(|(j, other)| {
                !yt_used[j]
                    && other.layout == shelf.layout
                    && other.title.trim().eq_ignore_ascii_case(shelf.title.trim())
            });
            let combined = if let Some(j) = matched {
                yt_used[j] = true;
                HomeShelf {
                    title: yt_rem[j].title.clone(),
                    layout: shelf.layout,
                    items: interleave_shelf_items(&yt_rem[j].items, &shelf.items),
                }
            } else {
                HomeShelf {
                    title: shelf.title.clone(),
                    layout: shelf.layout,
                    items: interleave_shelf_items(&shelf.items, &[]),
                }
            };
            push_or_merge_shelf(&mut out, combined);
        }
    }

    out
}

fn score_top_result(item: &ShelfItem, normalized_query: &str) -> u8 {
    let title = item.title().trim().to_lowercase();
    if normalized_query.is_empty() || title.is_empty() {
        return 0;
    }
    if title == normalized_query {
        3
    } else if title.starts_with(normalized_query) {
        2
    } else if title.contains(normalized_query) {
        1
    } else {
        0
    }
}

pub fn pool_search_results(
    query: &str,
    filter: SearchFilter,
    ytm: Option<&SearchResults>,
    spotify: Option<&SearchResults>,
) -> Option<SearchResults> {
    match (ytm, spotify) {
        (None, None) => None,
        (Some(r), None) | (None, Some(r)) => Some(r.clone()),
        (Some(yt), Some(sp)) => {
            let norm_query = query.trim().to_lowercase();
            let top_result = match (&yt.top_result, &sp.top_result) {
                (Some(yt_top), Some(sp_top)) => {
                    let yt_score = score_top_result(yt_top, &norm_query);
                    let sp_score = score_top_result(sp_top, &norm_query);
                    if sp_score > yt_score {
                        Some(sp_top.clone())
                    } else {
                        Some(yt_top.clone())
                    }
                }
                (Some(yt_top), None) => Some(yt_top.clone()),
                (None, Some(sp_top)) => Some(sp_top.clone()),
                (None, None) => None,
            };

            Some(SearchResults {
                query: query.to_string(),
                filter,
                top_result,
                songs: interleave_tracks(&yt.songs, &sp.songs),
                albums: interleave_browses(&yt.albums, &sp.albums),
                artists: interleave_browses(&yt.artists, &sp.artists),
                playlists: interleave_browses(&yt.playlists, &sp.playlists),
            })
        }
    }
}

pub fn pool_library_data(ytm: &LibraryData, spotify: &LibraryData) -> LibraryData {
    LibraryData {
        liked_songs: interleave_tracks(&ytm.liked_songs, &spotify.liked_songs),
        playlists: interleave_browses(&ytm.playlists, &spotify.playlists),
        albums: interleave_browses(&ytm.albums, &spotify.albums),
        artists: interleave_browses(&ytm.artists, &spotify.artists),
    }
}

fn history_bucket_rank(title: &str) -> u8 {
    let trimmed = title.trim();
    if trimmed.eq_ignore_ascii_case("today") {
        0
    } else if trimmed.eq_ignore_ascii_case("yesterday") {
        1
    } else if trimmed.eq_ignore_ascii_case("this week") {
        2
    } else if trimmed.eq_ignore_ascii_case("last week") {
        3
    } else if trimmed.eq_ignore_ascii_case("this month") {
        4
    } else if trimmed.eq_ignore_ascii_case("last month") {
        5
    } else if trimmed.eq_ignore_ascii_case("earlier") || trimmed.eq_ignore_ascii_case("older") {
        100
    } else {
        50
    }
}

pub fn merge_cloud_history_sections(
    primary: &[HistorySection],
    secondary: &[HistorySection],
) -> Vec<HistorySection> {
    if secondary.is_empty() {
        return primary.to_vec();
    }
    if primary.is_empty() {
        return secondary.to_vec();
    }

    let mut out = primary.to_vec();
    for sec in secondary {
        if sec.tracks.is_empty() {
            continue;
        }
        if let Some(existing) = out
            .iter_mut()
            .find(|s| s.title.trim().eq_ignore_ascii_case(sec.title.trim()))
        {
            let mut seen: HashSet<(MusicProvider, String)> = existing
                .tracks
                .iter()
                .map(|t| (t.provider, t.video_id.trim().to_string()))
                .collect();
            for track in &sec.tracks {
                if seen.insert((track.provider, track.video_id.trim().to_string())) {
                    existing.tracks.push(track.clone());
                }
            }
        } else {
            let rank = history_bucket_rank(&sec.title);
            let insert_at = out
                .iter()
                .position(|existing| history_bucket_rank(&existing.title) > rank)
                .unwrap_or(out.len());
            out.insert(insert_at, sec.clone());
        }
    }
    out
}

fn wake_ui(waker: &Option<Waker>) {
    if let Some(w) = waker {
        w();
    }
}

fn collect_shelf_track_ids(shelves: &[HomeShelf]) -> Vec<String> {
    let mut ids = Vec::new();
    for layout in [ShelfLayout::TrackList, ShelfLayout::CardGrid] {
        for shelf in shelves.iter().filter(|s| s.layout == layout) {
            for item in &shelf.items {
                if let ShelfItem::Track(track) = item {
                    ids.push(track.video_id.clone());
                }
            }
        }
    }
    ids
}

fn collect_search_track_ids(results: &SearchResults) -> Vec<String> {
    let mut ids = Vec::new();
    if let Some(ShelfItem::Track(track)) = &results.top_result {
        ids.push(track.video_id.clone());
    }
    ids.extend(results.songs.iter().map(|t| t.video_id.clone()));
    ids
}

fn collect_shelf_artwork(shelves: &[HomeShelf]) -> Vec<String> {
    let mut urls = Vec::new();
    for shelf in shelves {
        for item in &shelf.items {
            if let Some(url) = item.thumbnail_url() {
                urls.push(url.to_string());
            }
        }
    }
    urls
}

fn collect_search_artwork(results: &SearchResults) -> Vec<String> {
    let mut urls = Vec::new();
    if let Some(ref top) = results.top_result
        && let Some(url) = top.thumbnail_url()
    {
        urls.push(url.to_string());
    }
    for track in &results.songs {
        if let Some(ref url) = track.thumbnail_url {
            urls.push(url.clone());
        }
    }
    for list in [&results.albums, &results.artists, &results.playlists] {
        for item in list {
            if let Some(ref url) = item.thumbnail_url {
                urls.push(url.clone());
            }
        }
    }
    urls
}

fn collection_cache_key(
    provider: MusicProvider,
    browse_id: &str,
    kind: BrowseKind,
) -> (MusicProvider, String) {
    let trimmed = browse_id.trim();
    match provider {
        MusicProvider::YouTubeMusic => (
            provider,
            crate::innertube::normalize_artist_browse_id(trimmed).to_string(),
        ),
        MusicProvider::Spotify => {
            let (resolved_kind, raw_id) =
                crate::spotify::parse_spotify_collection_id(trimmed, kind);
            if raw_id.is_empty() {
                return (provider, String::new());
            }
            let kind_seg = match resolved_kind {
                BrowseKind::Album => "album",
                BrowseKind::Artist => "artist",
                BrowseKind::Playlist => "playlist",
            };
            (provider, format!("spotify:{kind_seg}:{raw_id}"))
        }
    }
}

fn merge_artist_more_tracks(detail: &mut CollectionDetail, more_tracks: Vec<Track>) -> Vec<Track> {
    let mut seen: HashSet<String> = detail.tracks.iter().map(|t| t.video_id.clone()).collect();
    let mut added = Vec::new();
    for mut track in more_tracks {
        if track.video_id.trim().is_empty() || !seen.insert(track.video_id.clone()) {
            continue;
        }
        if track.artist.trim().is_empty() {
            track.artist = detail.title.clone();
        }
        if track.artist_browse_id.is_none() {
            track.artist_browse_id = Some(detail.browse_id.clone());
        }
        added.push(track.clone());
        detail.tracks.push(track);
    }
    detail.more_tracks_browse_id = None;
    added
}

fn normalized_playlist_id(provider: MusicProvider, raw_id: &str) -> String {
    let trimmed = raw_id.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    match provider {
        MusicProvider::YouTubeMusic => crate::innertube::normalize_playlist_id(trimmed),
        MusicProvider::Spotify => {
            crate::spotify::parse_spotify_collection_id(trimmed, BrowseKind::Playlist).1
        }
    }
}

fn playlist_ids_match(provider: MusicProvider, a: &str, b: &str) -> bool {
    let norm_a = normalized_playlist_id(provider, a);
    let norm_b = normalized_playlist_id(provider, b);
    !norm_a.is_empty() && norm_a == norm_b
}

fn is_liked_songs_playlist_id(provider: MusicProvider, id: &str) -> bool {
    let trimmed = id.trim();
    if trimmed.is_empty() {
        return false;
    }
    if trimmed.eq_ignore_ascii_case("VLLM") || trimmed.eq_ignore_ascii_case("LM") {
        return true;
    }
    match provider {
        MusicProvider::YouTubeMusic => {
            crate::innertube::normalize_playlist_id(trimmed).eq_ignore_ascii_case("LM")
        }
        MusicProvider::Spotify => false,
    }
}

fn is_liked_songs_browse_summary(summary: &BrowseSummary) -> bool {
    is_liked_songs_playlist_id(summary.provider, &summary.browse_id)
        || summary
            .playlist_id
            .as_deref()
            .is_some_and(|pid| is_liked_songs_playlist_id(summary.provider, pid))
}

fn browse_summary_matches_playlist_id(
    summary: &BrowseSummary,
    provider: MusicProvider,
    target_id: &str,
) -> bool {
    if summary.provider != provider {
        return false;
    }
    if playlist_ids_match(provider, &summary.browse_id, target_id) {
        return true;
    }
    summary
        .playlist_id
        .as_deref()
        .is_some_and(|pid| playlist_ids_match(provider, pid, target_id))
}

fn primary_artist_name(raw: &str) -> String {
    let mut current = raw.trim();
    while !current.is_empty() {
        let lower = current.to_ascii_lowercase();
        let mut earliest: Option<(usize, usize)> = None;
        for sep in [
            ", ",
            " (feat. ",
            " (ft. ",
            " (feat ",
            " (ft ",
            " [feat. ",
            " [ft. ",
            " [feat ",
            " [ft ",
            " feat. ",
            " ft. ",
            " feat ",
            " ft ",
            " featuring ",
        ] {
            if let Some(pos) = lower.find(sep) {
                earliest = match earliest {
                    Some((cur_pos, cur_len)) if cur_pos <= pos => Some((cur_pos, cur_len)),
                    _ => Some((pos, sep.len())),
                };
            }
        }
        let Some((pos, sep_len)) = earliest else {
            return current.to_string();
        };
        let head = current[..pos].trim();
        if !head.is_empty() {
            return head.to_string();
        }
        current = current[pos + sep_len..].trim();
    }
    String::new()
}

fn is_numeric_count_token(token: &str) -> bool {
    let trimmed = token.trim();
    if trimmed.is_empty() {
        return false;
    }
    let core = trimmed.trim_end_matches(['k', 'm', 'b', 'K', 'M', 'B', '+']);
    !core.is_empty()
        && core.bytes().any(|b| b.is_ascii_digit())
        && core
            .bytes()
            .all(|b| b.is_ascii_digit() || b == b',' || b == b'.')
}

fn is_count_segment(lower: &str) -> bool {
    let is_count_suffix = lower.ends_with(" songs")
        || lower.ends_with(" song")
        || lower.ends_with(" tracks")
        || lower.ends_with(" track")
        || lower.ends_with(" views")
        || lower.ends_with(" view")
        || lower.ends_with(" plays")
        || lower.ends_with(" play")
        || lower.ends_with(" listeners")
        || lower.ends_with(" listener")
        || lower.ends_with(" monthly audience")
        || lower.ends_with(" subscribers")
        || lower.ends_with(" subscriber");
    is_count_suffix
        && lower
            .split_whitespace()
            .next()
            .is_some_and(is_numeric_count_token)
}

fn is_duration_segment(lower: &str) -> bool {
    if lower.contains(':') {
        let parts: Vec<&str> = lower.split(':').collect();
        if (2..=3).contains(&parts.len())
            && parts
                .iter()
                .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
        {
            return true;
        }
    }

    let mut has_num = false;
    let mut has_unit = false;
    for raw_tok in lower.split_whitespace() {
        let tok = raw_tok.trim_matches(',');
        if tok.is_empty() {
            continue;
        }
        if is_numeric_count_token(tok) {
            has_num = true;
        } else if matches!(
            tok,
            "hour"
                | "hours"
                | "hr"
                | "hrs"
                | "minute"
                | "minutes"
                | "min"
                | "mins"
                | "second"
                | "seconds"
                | "sec"
                | "secs"
                | "and"
        ) {
            if tok != "and" {
                has_unit = true;
            }
        } else {
            return false;
        }
    }
    has_num && has_unit
}

fn extract_artist_from_browse_subtitle(subtitle: &str) -> Option<String> {
    for part in subtitle.split(['·', '•']) {
        let seg = part.trim();
        if seg.is_empty() {
            continue;
        }
        if seg.eq_ignore_ascii_case("album")
            || seg.eq_ignore_ascii_case("single")
            || seg.eq_ignore_ascii_case("ep")
            || seg.eq_ignore_ascii_case("live album")
            || seg.eq_ignore_ascii_case("compilation")
            || seg.eq_ignore_ascii_case("soundtrack")
            || seg.eq_ignore_ascii_case("playlist")
            || seg.eq_ignore_ascii_case("artist")
        {
            continue;
        }
        if seg.len() == 4 && seg.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let lower = seg.to_ascii_lowercase();
        if is_count_segment(&lower) || is_duration_segment(&lower) {
            continue;
        }
        return Some(seg.to_string());
    }
    None
}

fn pick_resolved_browse_target(
    results: &SearchResults,
    kind: BrowseKind,
    target_title: &str,
) -> Option<BrowseSummary> {
    let target = target_title.trim();
    let list = match kind {
        BrowseKind::Artist => &results.artists,
        BrowseKind::Album => &results.albums,
        BrowseKind::Playlist => &results.playlists,
    };

    if !target.is_empty() {
        if let Some(ShelfItem::Browse(b)) = &results.top_result
            && b.kind == kind
            && b.title.trim().eq_ignore_ascii_case(target)
        {
            return Some(b.clone());
        }
        if let Some(exact) = list
            .iter()
            .find(|b| b.title.trim().eq_ignore_ascii_case(target))
        {
            return Some(exact.clone());
        }
    }

    if let Some(ShelfItem::Browse(b)) = &results.top_result
        && b.kind == kind
    {
        return Some(b.clone());
    }

    list.first().cloned()
}

fn collect_collection_artwork(detail: &CollectionDetail) -> Vec<String> {
    let mut urls = Vec::new();
    if let Some(ref url) = detail.thumbnail_url {
        urls.push(url.clone());
    }
    for track in detail.tracks.iter().take(60) {
        if let Some(ref url) = track.thumbnail_url {
            urls.push(url.clone());
        }
    }
    for album in detail.albums.iter().take(40) {
        if let Some(ref url) = album.thumbnail_url {
            urls.push(url.clone());
        }
    }
    urls
}

fn collect_library_artwork(library: &LibraryData) -> Vec<String> {
    let mut urls = Vec::new();
    for track in library.liked_songs.iter().take(60) {
        if let Some(ref url) = track.thumbnail_url {
            urls.push(url.clone());
        }
    }
    for item in library.playlists.iter().take(40) {
        if let Some(ref url) = item.thumbnail_url {
            urls.push(url.clone());
        }
    }
    for item in library.albums.iter().take(40) {
        if let Some(ref url) = item.thumbnail_url {
            urls.push(url.clone());
        }
    }
    for item in library.artists.iter().take(40) {
        if let Some(ref url) = item.thumbnail_url {
            urls.push(url.clone());
        }
    }
    urls
}

fn collect_history_track_ids(sections: &[HistorySection]) -> Vec<String> {
    sections
        .iter()
        .flat_map(|s| s.tracks.iter())
        .take(8)
        .map(|t| t.video_id.clone())
        .collect()
}

fn collect_history_artwork(sections: &[HistorySection]) -> Vec<String> {
    sections
        .iter()
        .flat_map(|s| s.tracks.iter())
        .take(40)
        .filter_map(|t| t.thumbnail_url.clone())
        .collect()
}

#[allow(clippy::too_many_arguments)]
fn demo_track(
    video_id: &str,
    title: &str,
    artist: &str,
    album: Option<&str>,
    duration_text: &str,
    duration_secs: f64,
    cover_key: &str,
    is_liked: bool,
) -> Track {
    demo_track_for(
        MusicProvider::YouTubeMusic,
        video_id,
        title,
        artist,
        album,
        duration_text,
        duration_secs,
        cover_key,
        is_liked,
    )
}

fn demo_slug(raw: &str) -> String {
    let mut out = String::new();
    let mut prev_sep = false;
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_sep = false;
        } else if !out.is_empty() && !prev_sep {
            out.push('_');
            prev_sep = true;
        }
    }
    out.trim_matches('_').to_string()
}

fn demo_artist_browse_id(provider: MusicProvider, artist: &str) -> Option<String> {
    let primary = primary_artist_name(artist);
    if primary.is_empty() {
        return None;
    }
    match provider {
        MusicProvider::YouTubeMusic => Some(match primary.as_str() {
            "Daft Punk" => "UC_demo_daft_punk".to_string(),
            "Tame Impala" => "UC_demo_tame_impala".to_string(),
            "Nujabes" => "UC_demo_nujabes".to_string(),
            "Khruangbin" => "UC_demo_khruangbin".to_string(),
            "Radiohead" => "UC_demo_radiohead".to_string(),
            "Frank Ocean" => "UC_demo_frank_ocean".to_string(),
            "Bonobo" => "UC_demo_bonobo".to_string(),
            "Parcels" => "UC_demo_parcels".to_string(),
            "Air" => "UC_demo_air".to_string(),
            "Justice" => "UC_demo_justice".to_string(),
            "Beach House" => "UC_demo_beach_house".to_string(),
            "Mac DeMarco" => "UC_demo_mac_demarco".to_string(),
            other => format!("UC_demo_{}", demo_slug(other)),
        }),
        MusicProvider::Spotify => Some(match primary.as_str() {
            "Frank Ocean" => "spotify:artist:2h93pZq0e7k5yf4dywlkpM".to_string(),
            "Tame Impala" => "spotify:artist:5INjqkS1o8h1imAzPqGZBb".to_string(),
            "Fred again.." => "spotify:artist:4oLeXFyACqeem2VImYeBFe".to_string(),
            "KAYTRANADA" => "spotify:artist:6qgnBH6iDM91ipVXv28OMu".to_string(),
            "Bonobo" => "spotify:artist:0cmWgDlu9CwTgxPhf403hb".to_string(),
            "M83" => "spotify:artist:63MQldklfxkjYDoUE4Tppz".to_string(),
            "Childish Gambino" => "spotify:artist:73sIBHcqh3Z3NyqHKZ7FOL".to_string(),
            "MGMT" => "spotify:artist:0SwO7SWeDHJijQ3XNS7xEE".to_string(),
            other => format!("spotify:artist:demo_{}", demo_slug(other)),
        }),
    }
}

fn demo_album_browse_id(provider: MusicProvider, album: Option<&str>) -> Option<String> {
    let album = album.map(str::trim).filter(|s| !s.is_empty())?;
    match provider {
        MusicProvider::YouTubeMusic => Some(match album {
            "Random Access Memories" => "MPREb_demo_ram".to_string(),
            "Currents" => "MPREb_demo_currents".to_string(),
            "Modal Soul" => "MPREb_demo_modal_soul".to_string(),
            "Mordechai" => "MPREb_demo_mordechai".to_string(),
            "In Rainbows" => "MPREb_demo_in_rainbows".to_string(),
            "Blonde" => "MPREb_demo_blonde".to_string(),
            "Migration" => "MPREb_demo_migration".to_string(),
            "Discovery" => "MPREb_demo_discovery".to_string(),
            "Homework" => "MPREb_demo_homework".to_string(),
            "Human After All" => "MPREb_demo_human_after_all".to_string(),
            "Alive 2007" => "MPREb_demo_alive_2007".to_string(),
            "TRON: Legacy" => "MPREb_demo_tron_legacy".to_string(),
            "Moon Safari" => "MPREb_demo_moon_safari".to_string(),
            "Cross" => "MPREb_demo_cross".to_string(),
            "Parcels" => "MPREb_demo_parcels".to_string(),
            "Depression Cherry" => "MPREb_demo_depression_cherry".to_string(),
            "Salad Days" => "MPREb_demo_salad_days".to_string(),
            "Con Todo El Mundo" => "MPREb_demo_con_todo".to_string(),
            other => format!("MPREb_demo_{}", demo_slug(other)),
        }),
        MusicProvider::Spotify => Some(format!("spotify:album:demo_{}", demo_slug(album))),
    }
}

#[allow(clippy::too_many_arguments)]
fn demo_track_for(
    provider: MusicProvider,
    video_id: &str,
    title: &str,
    artist: &str,
    album: Option<&str>,
    duration_text: &str,
    duration_secs: f64,
    cover_key: &str,
    is_liked: bool,
) -> Track {
    Track {
        provider,
        video_id: video_id.to_string(),
        title: title.to_string(),
        artist: artist.to_string(),
        artist_browse_id: demo_artist_browse_id(provider, artist),
        album: album.map(str::to_string),
        album_browse_id: demo_album_browse_id(provider, album),
        duration_text: Some(duration_text.to_string()),
        duration_secs: Some(duration_secs),
        thumbnail_url: Some(cover_key.to_string()),
        playlist_id: None,
        set_video_id: None,
        is_liked,
    }
}

fn demo_spotify_tracks() -> Vec<Track> {
    vec![
        demo_track_for(
            MusicProvider::Spotify,
            "6GyFP1nfCDB8lbD2bG0Hq9",
            "Midnight City",
            "M83",
            Some("Hurry Up, We're Dreaming"),
            "4:03",
            243.0,
            "demo://sp-cover-1",
            true,
        ),
        demo_track_for(
            MusicProvider::Spotify,
            "0wXuerDYiBnERgIpbb3JBR",
            "Redbone",
            "Childish Gambino",
            Some("\"Awaken, My Love!\""),
            "5:26",
            326.0,
            "demo://sp-cover-2",
            true,
        ),
        demo_track_for(
            MusicProvider::Spotify,
            "3xKsf9qdS1CyvXSMEid6g8",
            "Pink + White",
            "Frank Ocean",
            Some("Blonde"),
            "3:04",
            184.0,
            "demo://sp-cover-3",
            true,
        ),
        demo_track_for(
            MusicProvider::Spotify,
            "3hB9lJQmoAUlP1Q9hM5A2c",
            "Breathe Deeper",
            "Tame Impala",
            Some("The Slow Rush"),
            "6:12",
            372.0,
            "demo://sp-cover-4",
            false,
        ),
        demo_track_for(
            MusicProvider::Spotify,
            "5hM5arv9KDbCHS0k9uqwjr",
            "Borderline",
            "Tame Impala",
            Some("The Slow Rush"),
            "3:57",
            237.0,
            "demo://sp-cover-5",
            true,
        ),
        demo_track_for(
            MusicProvider::Spotify,
            "3FtYbEfBqAlGO46NUDQSAt",
            "Electric Feel",
            "MGMT",
            Some("Oracular Spectacular"),
            "3:49",
            229.0,
            "demo://sp-cover-6",
            false,
        ),
        demo_track_for(
            MusicProvider::Spotify,
            "2nLtzopw4rPReszdYBJU6h",
            "10% (feat. Kali Uchis)",
            "KAYTRANADA",
            Some("BUBBA"),
            "3:06",
            186.0,
            "demo://sp-cover-15",
            true,
        ),
        demo_track_for(
            MusicProvider::Spotify,
            "4iV5W9uYEdYUVa79Axb7Rh",
            "Delilah (pull me out of this)",
            "Fred again..",
            Some("Actual Life 3"),
            "4:10",
            250.0,
            "demo://sp-cover-14",
            true,
        ),
        demo_track_for(
            MusicProvider::Spotify,
            "7w87IxuO7BDcJ3YUqCyMTT",
            "Pumped Up Kicks",
            "Foster The People",
            Some("Torches"),
            "3:59",
            239.0,
            "demo://sp-cover-9",
            false,
        ),
        demo_track_for(
            MusicProvider::Spotify,
            "5HCyWlXZPP0y6Gqq8TgA20",
            "Sunset Lover",
            "Petit Biscuit",
            Some("Presence"),
            "3:57",
            237.0,
            "demo://sp-cover-10",
            false,
        ),
        demo_track_for(
            MusicProvider::Spotify,
            "1mea3bSkSGXuIRvnydlB5b",
            "Viva La Vida",
            "Coldplay",
            Some("Viva La Vida"),
            "4:02",
            242.0,
            "demo://sp-cover-11",
            false,
        ),
        demo_track_for(
            MusicProvider::Spotify,
            "6lanRgr6wXibZr8KgzXxBl",
            "Cirrus",
            "Bonobo",
            Some("The North Borders"),
            "5:52",
            352.0,
            "demo://sp-cover-16",
            true,
        ),
    ]
}

fn demo_spotify_playlists() -> Vec<BrowseSummary> {
    vec![
        BrowseSummary {
            provider: MusicProvider::Spotify,
            browse_id: "spotify:playlist:37i9dQZEVXcQ9COmYvdajy".to_string(),
            title: "Discover Weekly".to_string(),
            subtitle: "Spotify · 30 songs".to_string(),
            kind: BrowseKind::Playlist,
            thumbnail_url: Some("demo://sp-cover-7".to_string()),
            playlist_id: Some("37i9dQZEVXcQ9COmYvdajy".to_string()),
            artist_browse_id: None,
            artist_name: None,
        },
        BrowseSummary {
            provider: MusicProvider::Spotify,
            browse_id: "spotify:playlist:37i9dQZEVXbe5b2419m47s".to_string(),
            title: "Release Radar".to_string(),
            subtitle: "Spotify · 28 songs".to_string(),
            kind: BrowseKind::Playlist,
            thumbnail_url: Some("demo://sp-cover-8".to_string()),
            playlist_id: Some("37i9dQZEVXbe5b2419m47s".to_string()),
            artist_browse_id: None,
            artist_name: None,
        },
        BrowseSummary {
            provider: MusicProvider::Spotify,
            browse_id: "spotify:playlist:37i9dQZF1DX6GJXiuZRisr".to_string(),
            title: "Late Night Drive".to_string(),
            subtitle: "Curated Mix · 44 songs".to_string(),
            kind: BrowseKind::Playlist,
            thumbnail_url: Some("demo://sp-cover-9".to_string()),
            playlist_id: Some("37i9dQZF1DX6GJXiuZRisr".to_string()),
            artist_browse_id: None,
            artist_name: None,
        },
        BrowseSummary {
            provider: MusicProvider::Spotify,
            browse_id: "spotify:playlist:37i9dQZF1DWZeKCadgRdKQ".to_string(),
            title: "Deep Focus Synth".to_string(),
            subtitle: "Curated Mix · 52 songs".to_string(),
            kind: BrowseKind::Playlist,
            thumbnail_url: Some("demo://sp-cover-10".to_string()),
            playlist_id: Some("37i9dQZF1DWZeKCadgRdKQ".to_string()),
            artist_browse_id: None,
            artist_name: None,
        },
        BrowseSummary {
            provider: MusicProvider::Spotify,
            browse_id: "spotify:playlist:37i9dQZF1EQnqst5TRi17F".to_string(),
            title: "Chill Mix".to_string(),
            subtitle: "Spotify · 50 songs".to_string(),
            kind: BrowseKind::Playlist,
            thumbnail_url: Some("demo://sp-cover-11".to_string()),
            playlist_id: Some("37i9dQZF1EQnqst5TRi17F".to_string()),
            artist_browse_id: None,
            artist_name: None,
        },
        BrowseSummary {
            provider: MusicProvider::Spotify,
            browse_id: "spotify:playlist:37i9dQZF1DX0XUsuxWHRQd".to_string(),
            title: "Lo-Fi Beats".to_string(),
            subtitle: "Spotify · 64 songs".to_string(),
            kind: BrowseKind::Playlist,
            thumbnail_url: Some("demo://sp-cover-1".to_string()),
            playlist_id: Some("37i9dQZF1DX0XUsuxWHRQd".to_string()),
            artist_browse_id: None,
            artist_name: None,
        },
        BrowseSummary {
            provider: MusicProvider::Spotify,
            browse_id: "spotify:playlist:37i9dQZF1DX4dyzvuaRJ0n".to_string(),
            title: "mint Electronic".to_string(),
            subtitle: "Spotify · 40 songs".to_string(),
            kind: BrowseKind::Playlist,
            thumbnail_url: Some("demo://sp-cover-2".to_string()),
            playlist_id: Some("37i9dQZF1DX4dyzvuaRJ0n".to_string()),
            artist_browse_id: None,
            artist_name: None,
        },
        BrowseSummary {
            provider: MusicProvider::Spotify,
            browse_id: "spotify:playlist:37i9dQZF1DX4WYpdgoIcn6".to_string(),
            title: "Chill Hits".to_string(),
            subtitle: "Spotify · 45 songs".to_string(),
            kind: BrowseKind::Playlist,
            thumbnail_url: Some("demo://sp-cover-3".to_string()),
            playlist_id: Some("37i9dQZF1DX4WYpdgoIcn6".to_string()),
            artist_browse_id: None,
            artist_name: None,
        },
    ]
}

fn demo_spotify_artists() -> Vec<ShelfItem> {
    vec![
        ShelfItem::Browse(BrowseSummary {
            provider: MusicProvider::Spotify,
            browse_id: "spotify:artist:2h93pZq0e7k5yf4dywlkpM".to_string(),
            title: "Frank Ocean".to_string(),
            subtitle: "Artist · R&B, Neo-Soul".to_string(),
            kind: BrowseKind::Artist,
            thumbnail_url: Some("demo://sp-cover-12".to_string()),
            playlist_id: None,
            artist_browse_id: None,
            artist_name: None,
        }),
        ShelfItem::Browse(BrowseSummary {
            provider: MusicProvider::Spotify,
            browse_id: "spotify:artist:5INjqkS1o8h1imAzPqGZBb".to_string(),
            title: "Tame Impala".to_string(),
            subtitle: "Artist · Psychedelic Pop".to_string(),
            kind: BrowseKind::Artist,
            thumbnail_url: Some("demo://sp-cover-13".to_string()),
            playlist_id: None,
            artist_browse_id: None,
            artist_name: None,
        }),
        ShelfItem::Browse(BrowseSummary {
            provider: MusicProvider::Spotify,
            browse_id: "spotify:artist:4oLeXFyACqeem2VImYeBFe".to_string(),
            title: "Fred again..".to_string(),
            subtitle: "Artist · Electronic".to_string(),
            kind: BrowseKind::Artist,
            thumbnail_url: Some("demo://sp-cover-14".to_string()),
            playlist_id: None,
            artist_browse_id: None,
            artist_name: None,
        }),
        ShelfItem::Browse(BrowseSummary {
            provider: MusicProvider::Spotify,
            browse_id: "spotify:artist:6qgnBH6iDM91ipVXv28OMu".to_string(),
            title: "KAYTRANADA".to_string(),
            subtitle: "Artist · House, Electronic".to_string(),
            kind: BrowseKind::Artist,
            thumbnail_url: Some("demo://sp-cover-15".to_string()),
            playlist_id: None,
            artist_browse_id: None,
            artist_name: None,
        }),
        ShelfItem::Browse(BrowseSummary {
            provider: MusicProvider::Spotify,
            browse_id: "spotify:artist:0cmWgDlu9CwTgxPhf403hb".to_string(),
            title: "Bonobo".to_string(),
            subtitle: "Artist · Downtempo".to_string(),
            kind: BrowseKind::Artist,
            thumbnail_url: Some("demo://sp-cover-16".to_string()),
            playlist_id: None,
            artist_browse_id: None,
            artist_name: None,
        }),
        ShelfItem::Browse(BrowseSummary {
            provider: MusicProvider::Spotify,
            browse_id: "spotify:artist:63MQldklfxkjYDoUE4Tppz".to_string(),
            title: "M83".to_string(),
            subtitle: "Artist · Synthpop, Shoegaze".to_string(),
            kind: BrowseKind::Artist,
            thumbnail_url: Some("demo://sp-cover-1".to_string()),
            playlist_id: None,
            artist_browse_id: None,
            artist_name: None,
        }),
        ShelfItem::Browse(BrowseSummary {
            provider: MusicProvider::Spotify,
            browse_id: "spotify:artist:73sIBHcqh3Z3NyqHKZ7FOL".to_string(),
            title: "Childish Gambino".to_string(),
            subtitle: "Artist · Funk, Hip-Hop".to_string(),
            kind: BrowseKind::Artist,
            thumbnail_url: Some("demo://sp-cover-2".to_string()),
            playlist_id: None,
            artist_browse_id: None,
            artist_name: None,
        }),
        ShelfItem::Browse(BrowseSummary {
            provider: MusicProvider::Spotify,
            browse_id: "spotify:artist:0SwO7SWeDHJijQ3XNS7xEE".to_string(),
            title: "MGMT".to_string(),
            subtitle: "Artist · Indie Pop".to_string(),
            kind: BrowseKind::Artist,
            thumbnail_url: Some("demo://sp-cover-6".to_string()),
            playlist_id: None,
            artist_browse_id: None,
            artist_name: None,
        }),
    ]
}

fn demo_ytm_artists() -> Vec<BrowseSummary> {
    vec![
        BrowseSummary {
            provider: MusicProvider::YouTubeMusic,
            browse_id: "UC_demo_daft_punk".to_string(),
            title: "Daft Punk".to_string(),
            subtitle: "Artist · Electronic".to_string(),
            kind: BrowseKind::Artist,
            thumbnail_url: Some("demo://cover-1".to_string()),
            playlist_id: None,
            artist_browse_id: None,
            artist_name: None,
        },
        BrowseSummary {
            provider: MusicProvider::YouTubeMusic,
            browse_id: "UC_demo_tame_impala".to_string(),
            title: "Tame Impala".to_string(),
            subtitle: "Artist · Psychedelic Pop".to_string(),
            kind: BrowseKind::Artist,
            thumbnail_url: Some("demo://cover-2".to_string()),
            playlist_id: None,
            artist_browse_id: None,
            artist_name: None,
        },
        BrowseSummary {
            provider: MusicProvider::YouTubeMusic,
            browse_id: "UC_demo_nujabes".to_string(),
            title: "Nujabes".to_string(),
            subtitle: "Artist · Jazz Hop".to_string(),
            kind: BrowseKind::Artist,
            thumbnail_url: Some("demo://cover-3".to_string()),
            playlist_id: None,
            artist_browse_id: None,
            artist_name: None,
        },
        BrowseSummary {
            provider: MusicProvider::YouTubeMusic,
            browse_id: "UC_demo_khruangbin".to_string(),
            title: "Khruangbin".to_string(),
            subtitle: "Artist · Psychedelic Funk".to_string(),
            kind: BrowseKind::Artist,
            thumbnail_url: Some("demo://cover-4".to_string()),
            playlist_id: None,
            artist_browse_id: None,
            artist_name: None,
        },
        BrowseSummary {
            provider: MusicProvider::YouTubeMusic,
            browse_id: "UC_demo_radiohead".to_string(),
            title: "Radiohead".to_string(),
            subtitle: "Artist · Alternative Rock".to_string(),
            kind: BrowseKind::Artist,
            thumbnail_url: Some("demo://cover-5".to_string()),
            playlist_id: None,
            artist_browse_id: None,
            artist_name: None,
        },
        BrowseSummary {
            provider: MusicProvider::YouTubeMusic,
            browse_id: "UC_demo_bonobo".to_string(),
            title: "Bonobo".to_string(),
            subtitle: "Artist · Downtempo".to_string(),
            kind: BrowseKind::Artist,
            thumbnail_url: Some("demo://cover-7".to_string()),
            playlist_id: None,
            artist_browse_id: None,
            artist_name: None,
        },
    ]
}

fn demo_spotify_albums() -> Vec<BrowseSummary> {
    vec![
        BrowseSummary {
            provider: MusicProvider::Spotify,
            browse_id: "spotify:album:demo_hurry_up_were_dreaming".to_string(),
            title: "Hurry Up, We're Dreaming".to_string(),
            subtitle: "Album · M83".to_string(),
            kind: BrowseKind::Album,
            thumbnail_url: Some("demo://sp-cover-1".to_string()),
            playlist_id: None,
            artist_browse_id: Some("spotify:artist:63MQldklfxkjYDoUE4Tppz".to_string()),
            artist_name: Some("M83".to_string()),
        },
        BrowseSummary {
            provider: MusicProvider::Spotify,
            browse_id: "spotify:album:demo_awaken_my_love".to_string(),
            title: "\"Awaken, My Love!\"".to_string(),
            subtitle: "Album · Childish Gambino".to_string(),
            kind: BrowseKind::Album,
            thumbnail_url: Some("demo://sp-cover-2".to_string()),
            playlist_id: None,
            artist_browse_id: Some("spotify:artist:73sIBHcqh3Z3NyqHKZ7FOL".to_string()),
            artist_name: Some("Childish Gambino".to_string()),
        },
        BrowseSummary {
            provider: MusicProvider::Spotify,
            browse_id: "spotify:album:demo_blonde".to_string(),
            title: "Blonde".to_string(),
            subtitle: "Album · Frank Ocean".to_string(),
            kind: BrowseKind::Album,
            thumbnail_url: Some("demo://sp-cover-3".to_string()),
            playlist_id: None,
            artist_browse_id: Some("spotify:artist:2h93pZq0e7k5yf4dywlkpM".to_string()),
            artist_name: Some("Frank Ocean".to_string()),
        },
        BrowseSummary {
            provider: MusicProvider::Spotify,
            browse_id: "spotify:album:demo_the_slow_rush".to_string(),
            title: "The Slow Rush".to_string(),
            subtitle: "Album · Tame Impala".to_string(),
            kind: BrowseKind::Album,
            thumbnail_url: Some("demo://sp-cover-4".to_string()),
            playlist_id: None,
            artist_browse_id: Some("spotify:artist:5INjqkS1o8h1imAzPqGZBb".to_string()),
            artist_name: Some("Tame Impala".to_string()),
        },
        BrowseSummary {
            provider: MusicProvider::Spotify,
            browse_id: "spotify:album:demo_bubba".to_string(),
            title: "BUBBA".to_string(),
            subtitle: "Album · KAYTRANADA".to_string(),
            kind: BrowseKind::Album,
            thumbnail_url: Some("demo://sp-cover-15".to_string()),
            playlist_id: None,
            artist_browse_id: Some("spotify:artist:6qgnBH6iDM91ipVXv28OMu".to_string()),
            artist_name: Some("KAYTRANADA".to_string()),
        },
        BrowseSummary {
            provider: MusicProvider::Spotify,
            browse_id: "spotify:album:demo_actual_life_3".to_string(),
            title: "Actual Life 3".to_string(),
            subtitle: "Album · Fred again..".to_string(),
            kind: BrowseKind::Album,
            thumbnail_url: Some("demo://sp-cover-14".to_string()),
            playlist_id: None,
            artist_browse_id: Some("spotify:artist:4oLeXFyACqeem2VImYeBFe".to_string()),
            artist_name: Some("Fred again..".to_string()),
        },
    ]
}

fn demo_daft_punk_artist(
    provider: MusicProvider,
    browse_id: &str,
    artwork: &mut ArtworkManager,
) -> CollectionDetail {
    for seed in 1..=6 {
        artwork.insert_procedural_cover(&format!("demo://cover-{seed}"), seed);
    }
    let artist_id = Some(browse_id.to_string());
    let artist_name = Some("Daft Punk".to_string());
    CollectionDetail {
        provider,
        browse_id: browse_id.to_string(),
        title: "Daft Punk".to_string(),
        subtitle: "28.4M monthly audience".to_string(),
        kind: BrowseKind::Artist,
        thumbnail_url: Some("demo://cover-1".to_string()),
        artist_browse_id: artist_id.clone(),
        artist_name: artist_name.clone(),
        tracks: vec![
            demo_track_for(
                provider,
                "demo-instant-crush",
                "Instant Crush (feat. Julian Casablancas)",
                "Daft Punk",
                Some("Random Access Memories"),
                "5:37",
                337.0,
                "demo://cover-1",
                true,
            ),
            demo_track_for(
                provider,
                "demo-get-lucky",
                "Get Lucky (feat. Pharrell Williams & Nile Rodgers)",
                "Daft Punk",
                Some("Random Access Memories"),
                "6:09",
                369.0,
                "demo://cover-1",
                true,
            ),
            demo_track_for(
                provider,
                "demo-one-more-time",
                "One More Time",
                "Daft Punk",
                Some("Discovery"),
                "5:20",
                320.0,
                "demo://cover-2",
                true,
            ),
            demo_track_for(
                provider,
                "demo-hbfs",
                "Harder, Better, Faster, Stronger",
                "Daft Punk",
                Some("Discovery"),
                "3:44",
                224.0,
                "demo://cover-2",
                false,
            ),
            demo_track_for(
                provider,
                "demo-around-the-world",
                "Around the World",
                "Daft Punk",
                Some("Homework"),
                "7:09",
                429.0,
                "demo://cover-3",
                false,
            ),
            demo_track_for(
                provider,
                "demo-something-about-us",
                "Something About Us",
                "Daft Punk",
                Some("Discovery"),
                "3:51",
                231.0,
                "demo://cover-2",
                true,
            ),
            demo_track_for(
                provider,
                "demo-veridis-quo",
                "Veridis Quo",
                "Daft Punk",
                Some("Discovery"),
                "5:45",
                345.0,
                "demo://cover-2",
                true,
            ),
        ],
        albums: vec![
            BrowseSummary {
                provider,
                browse_id: "MPREb_demo_ram".to_string(),
                title: "Random Access Memories".to_string(),
                subtitle: "2013 · Album".to_string(),
                kind: BrowseKind::Album,
                thumbnail_url: Some("demo://cover-1".to_string()),
                playlist_id: Some("OLAK5uy_demo_ram".to_string()),
                artist_browse_id: artist_id.clone(),
                artist_name: artist_name.clone(),
            },
            BrowseSummary {
                provider,
                browse_id: "MPREb_demo_discovery".to_string(),
                title: "Discovery".to_string(),
                subtitle: "2001 · Album".to_string(),
                kind: BrowseKind::Album,
                thumbnail_url: Some("demo://cover-2".to_string()),
                playlist_id: None,
                artist_browse_id: artist_id.clone(),
                artist_name: artist_name.clone(),
            },
            BrowseSummary {
                provider,
                browse_id: "MPREb_demo_homework".to_string(),
                title: "Homework".to_string(),
                subtitle: "1997 · Album".to_string(),
                kind: BrowseKind::Album,
                thumbnail_url: Some("demo://cover-3".to_string()),
                playlist_id: None,
                artist_browse_id: artist_id.clone(),
                artist_name: artist_name.clone(),
            },
            BrowseSummary {
                provider,
                browse_id: "MPREb_demo_human_after_all".to_string(),
                title: "Human After All".to_string(),
                subtitle: "2005 · Album".to_string(),
                kind: BrowseKind::Album,
                thumbnail_url: Some("demo://cover-4".to_string()),
                playlist_id: None,
                artist_browse_id: artist_id.clone(),
                artist_name: artist_name.clone(),
            },
            BrowseSummary {
                provider,
                browse_id: "MPREb_demo_alive_2007".to_string(),
                title: "Alive 2007".to_string(),
                subtitle: "2007 · Live Album".to_string(),
                kind: BrowseKind::Album,
                thumbnail_url: Some("demo://cover-5".to_string()),
                playlist_id: None,
                artist_browse_id: artist_id.clone(),
                artist_name: artist_name.clone(),
            },
            BrowseSummary {
                provider,
                browse_id: "MPREb_demo_tron_legacy".to_string(),
                title: "TRON: Legacy".to_string(),
                subtitle: "2010 · Soundtrack".to_string(),
                kind: BrowseKind::Album,
                thumbnail_url: Some("demo://cover-6".to_string()),
                playlist_id: None,
                artist_browse_id: artist_id,
                artist_name,
            },
        ],
        more_tracks_browse_id: None,
    }
}

fn demo_collection(
    provider: MusicProvider,
    browse_id: &str,
    kind: BrowseKind,
    hint: Option<&CollectionHint>,
    artwork: &mut ArtworkManager,
) -> CollectionDetail {
    for seed in 1..=6 {
        artwork.insert_procedural_cover(&format!("demo://cover-{seed}"), seed);
    }

    if kind == BrowseKind::Artist {
        let is_daft_punk = browse_id == "UC_demo_daft_punk"
            || hint.is_some_and(|h| h.title.trim().eq_ignore_ascii_case("Daft Punk"));
        if is_daft_punk || hint.is_none() {
            return demo_daft_punk_artist(provider, browse_id, artwork);
        }
        let artist_title = hint
            .map(|h| h.title.trim())
            .filter(|s| !s.is_empty())
            .unwrap_or("Daft Punk")
            .to_string();
        let thumb = hint
            .and_then(|h| h.thumbnail_url.clone())
            .unwrap_or_else(|| "demo://cover-2".to_string());
        let album_id = format!("MPREb_demo_{}_1", demo_slug(&artist_title));
        return CollectionDetail {
            provider,
            browse_id: browse_id.to_string(),
            title: artist_title.clone(),
            subtitle: hint
                .and_then(|h| h.subtitle.clone())
                .unwrap_or_else(|| "12.6M monthly audience".to_string()),
            kind: BrowseKind::Artist,
            thumbnail_url: Some(thumb.clone()),
            artist_browse_id: Some(browse_id.to_string()),
            artist_name: Some(artist_title.clone()),
            tracks: vec![
                demo_track_for(
                    provider,
                    &format!("demo-{}-1", demo_slug(&artist_title)),
                    "Opening Horizon",
                    &artist_title,
                    Some("Studio Sessions"),
                    "4:18",
                    258.0,
                    &thumb,
                    true,
                ),
                demo_track_for(
                    provider,
                    &format!("demo-{}-2", demo_slug(&artist_title)),
                    "Midnight Tape",
                    &artist_title,
                    Some("Studio Sessions"),
                    "5:02",
                    302.0,
                    &thumb,
                    false,
                ),
            ],
            albums: vec![BrowseSummary {
                provider,
                browse_id: album_id,
                title: "Studio Sessions".to_string(),
                subtitle: "2023 · Album".to_string(),
                kind: BrowseKind::Album,
                thumbnail_url: Some(thumb),
                playlist_id: None,
                artist_browse_id: Some(browse_id.to_string()),
                artist_name: Some(artist_title),
            }],
            more_tracks_browse_id: None,
        };
    }

    let title = hint
        .map(|h| h.title.trim())
        .filter(|s| !s.is_empty())
        .unwrap_or("Random Access Memories")
        .to_string();
    let artist_name = hint
        .and_then(|h| h.artist_name.clone())
        .or_else(|| Some("Daft Punk".to_string()));
    let artist_browse_id = hint
        .and_then(|h| h.artist_browse_id.clone())
        .or_else(|| {
            artist_name
                .as_deref()
                .and_then(|name| demo_artist_browse_id(provider, name))
        });
    let subtitle = hint
        .and_then(|h| h.subtitle.clone())
        .unwrap_or_else(|| "Daft Punk · 2013".to_string());
    let thumbnail_url = hint
        .and_then(|h| h.thumbnail_url.clone())
        .unwrap_or_else(|| "demo://cover-1".to_string());
    let track_artist = artist_name.as_deref().unwrap_or("Daft Punk");

    CollectionDetail {
        provider,
        browse_id: browse_id.to_string(),
        title: title.clone(),
        subtitle,
        kind,
        thumbnail_url: Some(thumbnail_url.clone()),
        artist_browse_id,
        artist_name: artist_name.clone(),
        tracks: vec![
            demo_track_for(
                provider,
                "demo-give-life-back",
                "Give Life Back to Music",
                track_artist,
                Some(&title),
                "4:35",
                275.0,
                &thumbnail_url,
                false,
            ),
            demo_track_for(
                provider,
                "demo-giorgio",
                "Giorgio by Moroder",
                track_artist,
                Some(&title),
                "9:04",
                544.0,
                &thumbnail_url,
                false,
            ),
            demo_track_for(
                provider,
                "demo-instant-crush",
                "Instant Crush (feat. Julian Casablancas)",
                track_artist,
                Some(&title),
                "5:37",
                337.0,
                &thumbnail_url,
                true,
            ),
            demo_track_for(
                provider,
                "demo-lose-yourself",
                "Lose Yourself to Dance",
                track_artist,
                Some(&title),
                "5:53",
                353.0,
                &thumbnail_url,
                false,
            ),
            demo_track_for(
                provider,
                "demo-contact",
                "Contact",
                track_artist,
                Some(&title),
                "6:21",
                381.0,
                &thumbnail_url,
                true,
            ),
        ],
        albums: Vec::new(),
        more_tracks_browse_id: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn demo_output_selection_matches_names_like_the_live_engine() {
        let mut state = test_state();
        state.open_speaker_picker_demo();
        assert_eq!(state.active_output().map(|d| d.name.as_str()), Some("MacBook Pro Speakers"));

        state.try_select_output("airpods").expect("name match");
        assert_eq!(state.active_output().map(|d| d.name.as_str()), Some("AirPods Pro"));
        state.try_select_output("local:demo-headphones").expect("id match");
        assert_eq!(state.active_output().map(|d| d.name.as_str()), Some("External Headphones"));
        assert_eq!(state.outputs.devices.iter().filter(|d| d.is_active).count(), 1);

        assert!(state.try_select_output("Kitchen HomePod").is_err());
        state.select_output("Kitchen HomePod");
        assert!(state.outputs.last_error.is_some());
        assert_eq!(state.active_output().map(|d| d.name.as_str()), Some("External Headphones"));
    }

    fn test_state() -> AppState {
        let mut state = AppState::new_with_theme_overrides(None, None);
        state.is_demo_scene = true;
        state.active_provider = MusicProvider::YouTubeMusic;
        state.audio_quality = AudioQuality::Best;
        state.auth = None;
        state.spotify_authenticated = false;
        state.spotify_account_label = None;
        state.ytm_cache = ProviderViewCache::default();
        state.spotify_cache = ProviderViewCache::default();
        state.expanded_home_shelves.clear();
        state.home_shelves.clear();
        state.search_results = None;
        state.library = LibraryData::default();
        state.local_history.clear();
        state.history_sections.clear();
        state.session_signals = SessionSignalsLog::in_memory();
        state.current_play_seq = 0;
        state.last_departed_play_seq = 0;
        state.last_replay_signal_at = None;
        state
    }

    fn make_track(id: &str, title: &str) -> Track {
        make_track_for(MusicProvider::YouTubeMusic, id, title)
    }

    fn make_track_for(provider: MusicProvider, id: &str, title: &str) -> Track {
        Track {
            provider,
            video_id: id.to_string(),
            title: title.to_string(),
            artist: "Artist".to_string(),
            artist_browse_id: None,
            album: None,
            album_browse_id: None,
            duration_text: Some("3:00".to_string()),
            duration_secs: Some(180.0),
            thumbnail_url: None,
            playlist_id: None,
            set_video_id: None,
            is_liked: false,
        }
    }

    #[test]
    fn play_next_starts_playback_on_empty_queue_and_inserts_after_current_otherwise() {
        let mut state = test_state();
        let t1 = make_track("v1", "First");
        let t2 = make_track("v2", "Second");
        let t3 = make_track("v3", "Up Next");

        assert!(state.play_next(t1.clone()));
        assert_eq!(state.queue.len(), 1);
        assert_eq!(state.queue_index, Some(0));
        assert_eq!(state.queue[0].video_id, "v1");

        state.enqueue_track(t2);
        assert_eq!(state.queue.len(), 2);
        assert_eq!(state.queue_index, Some(0));

        assert!(!state.play_next(t3));
        assert_eq!(state.queue_index, Some(0));
        let ids: Vec<&str> = state.queue.iter().map(|t| t.video_id.as_str()).collect();
        assert_eq!(ids, vec!["v1", "v3", "v2"]);
    }

    #[test]
    fn play_next_preserves_existing_queue_when_queue_index_is_none() {
        let mut state = test_state();
        state.enqueue_track(make_track("q1", "Queued One"));
        state.enqueue_track(make_track("q2", "Queued Two"));
        assert_eq!(state.queue_index, None);

        assert!(state.play_next(make_track("p0", "Play Now")));
        assert_eq!(state.queue_index, Some(0));
        let ids: Vec<&str> = state.queue.iter().map(|t| t.video_id.as_str()).collect();
        assert_eq!(ids, vec!["p0", "q1", "q2"]);
    }

    #[test]
    fn upcoming_queue_validation_rejects_stale_or_current_indices() {
        let mut state = test_state();
        state.play_tracks_from(
            vec![
                make_track("t0", "Past"),
                make_track("t1", "Current"),
                make_track("t2", "Next"),
                make_track("t3", "Later"),
            ],
            1,
        );

        // Past and current indices are not valid upcoming tracks.
        assert!(!state.valid_upcoming_queue_index(0, "t0"));
        assert!(!state.valid_upcoming_queue_index(1, "t1"));
        assert!(!state.remove_upcoming_queue_track(1, "t1"));

        // Mismatched video_id or out-of-bounds index are rejected.
        assert!(!state.valid_upcoming_queue_index(2, "t3"));
        assert!(!state.valid_upcoming_queue_index(9, "t2"));
        assert!(!state.remove_upcoming_queue_track(2, "t3"));

        // Valid upcoming index succeeds and shifts later tracks.
        assert!(state.valid_upcoming_queue_index(2, "t2"));
        assert!(state.remove_upcoming_queue_track(2, "t2"));
        let ids: Vec<&str> = state.queue.iter().map(|t| t.video_id.as_str()).collect();
        assert_eq!(ids, vec!["t0", "t1", "t3"]);
        assert_eq!(state.queue_index, Some(1));

        // Previously valid index for t3 (3) is now stale after shift.
        assert!(!state.valid_upcoming_queue_index(3, "t3"));
        assert!(state.valid_upcoming_queue_index(2, "t3"));
    }

    #[test]
    fn is_track_liked_prioritizes_library_liked_songs() {
        let mut state = test_state();
        let unliked_copy = make_track("v1", "Song");
        state.play_track_now(unliked_copy.clone());
        assert!(!state.is_track_liked("v1", false));

        let mut liked_copy = unliked_copy;
        liked_copy.is_liked = true;
        state.library.liked_songs.push(liked_copy);

        // Even though the queue still holds a stale `is_liked: false` copy,
        // `library.liked_songs` takes precedence.
        assert!(state.is_track_liked("v1", false));
        assert!(!state.is_track_liked("unknown", false));
        assert!(state.is_track_liked("unknown", true));
    }

    #[test]
    fn set_hovered_share_target_ignores_stale_leave() {
        let mut state = test_state();
        let target_a = ShareTarget::Track {
            provider: MusicProvider::YouTubeMusic,
            video_id: "a".to_string(),
            title: "A".to_string(),
        };
        let target_b = ShareTarget::Track {
            provider: MusicProvider::YouTubeMusic,
            video_id: "b".to_string(),
            title: "B".to_string(),
        };

        state.set_hovered_share_target("slot-a", target_a.clone(), true);
        assert_eq!(state.hovered_share_target(), Some(&target_a));

        state.set_hovered_share_target("slot-b", target_b.clone(), true);
        assert_eq!(state.hovered_share_target(), Some(&target_b));

        // Delayed leave for slot A must not clear slot B.
        state.set_hovered_share_target("slot-a", target_a, false);
        assert_eq!(state.hovered_share_target(), Some(&target_b));

        // Delayed leave with same target on a different slot key must not clear slot B.
        state.set_hovered_share_target("slot-other", target_b.clone(), false);
        assert_eq!(state.hovered_share_target(), Some(&target_b));

        // Matching slot leave clears B.
        state.set_hovered_share_target("slot-b", target_b.clone(), false);
        assert_eq!(state.hovered_share_target(), None);

        // Tab switch clears active hover.
        state.set_hovered_share_target("slot-b", target_b, true);
        state.select_tab(NavTab::Search);
        assert_eq!(state.hovered_share_target(), None);
    }

    #[test]
    fn inline_nav_hover_tracks_key_preserves_timer_and_ignores_stale_leave() {
        let mut state = test_state();

        state.set_inline_nav_hover("link-a".to_string(), true);
        assert!(
            state
                .hovered_inline_nav
                .as_ref()
                .is_some_and(|(k, _)| k == "link-a")
        );
        assert!(!state.is_inline_nav_armed("link-a"));

        // Re-entering the same key must preserve the original Instant and notified flag.
        let armed_started = Instant::now() - INLINE_NAV_HOVER_ARM_DELAY;
        state.hovered_inline_nav = Some(("link-a".to_string(), armed_started));
        state.inline_nav_armed_notified = true;
        state.set_inline_nav_hover("link-a".to_string(), true);
        assert!(state.is_inline_nav_armed("link-a"));
        assert!(state.inline_nav_armed_notified);
        assert_eq!(
            state.hovered_inline_nav.as_ref().map(|(_, t)| *t),
            Some(armed_started)
        );

        // Entering a new key replaces the active key and resets arm state.
        state.set_inline_nav_hover("link-b".to_string(), true);
        assert!(
            state
                .hovered_inline_nav
                .as_ref()
                .is_some_and(|(k, _)| k == "link-b")
        );
        assert!(!state.inline_nav_armed_notified);
        assert!(!state.is_inline_nav_armed("link-a"));
        assert!(!state.is_inline_nav_armed("link-b"));

        // Stale leave for link-a must not clear link-b.
        state.set_inline_nav_hover("link-a".to_string(), false);
        assert!(
            state
                .hovered_inline_nav
                .as_ref()
                .is_some_and(|(k, _)| k == "link-b")
        );

        // Leaving the active key clears and disarms it.
        state.hovered_inline_nav = Some((
            "link-b".to_string(),
            Instant::now() - INLINE_NAV_HOVER_ARM_DELAY,
        ));
        state.inline_nav_armed_notified = true;
        assert!(state.is_inline_nav_armed("link-b"));
        state.set_inline_nav_hover("link-b".to_string(), false);
        assert!(state.hovered_inline_nav.is_none());
        assert!(!state.inline_nav_armed_notified);
        assert!(!state.is_inline_nav_armed("link-b"));
    }

    #[test]
    fn inline_nav_hover_arm_threshold_and_poll_notification() {
        let mut state = test_state();
        let mut tx = Tx::default();

        // Before the arm delay, is_inline_nav_armed is false and poll does not notify.
        state.hovered_inline_nav = Some(("qp-0-0-artist".to_string(), Instant::now()));
        state.inline_nav_armed_notified = false;
        assert!(!state.is_inline_nav_armed("qp-0-0-artist"));
        assert!(!state.is_inline_nav_visually_armed("qp-0-0-artist"));
        assert!(!state.poll(&mut tx));
        assert!(!state.inline_nav_armed_notified);

        // Once elapsed >= INLINE_NAV_HOVER_ARM_DELAY, is_inline_nav_armed is true
        // and poll notifies exactly once before visual arming activates.
        state.hovered_inline_nav = Some((
            "qp-0-0-artist".to_string(),
            Instant::now() - INLINE_NAV_HOVER_ARM_DELAY,
        ));
        assert!(state.is_inline_nav_armed("qp-0-0-artist"));
        assert!(!state.is_inline_nav_visually_armed("qp-0-0-artist"));
        assert!(!state.is_inline_nav_armed("qp-0-1-artist"));
        assert!(state.poll(&mut tx));
        assert!(state.inline_nav_armed_notified);
        assert!(state.is_inline_nav_visually_armed("qp-0-0-artist"));
        assert!(!state.poll(&mut tx));

        // Stale leave for another key while armed keeps link-a armed.
        state.handle_inline_nav_hover_change("qp-0-1-artist".to_string(), false, &mut tx);
        assert!(state.is_inline_nav_visually_armed("qp-0-0-artist"));

        // Moving directly from armed link-a to link-b immediately disarms link-a.
        state.handle_inline_nav_hover_change("qp-0-1-artist".to_string(), true, &mut tx);
        assert!(!state.is_inline_nav_visually_armed("qp-0-0-artist"));
        assert!(!state.is_inline_nav_armed("qp-0-1-artist"));

        // Re-arm and verify clearing with tx reports armed state and resets.
        state.hovered_inline_nav = Some((
            "qp-0-1-artist".to_string(),
            Instant::now() - INLINE_NAV_HOVER_ARM_DELAY,
        ));
        assert!(state.poll(&mut tx));
        assert!(state.clear_inline_nav_hover_with_tx(&mut tx));
        assert!(state.hovered_inline_nav.is_none());
        assert!(!state.inline_nav_armed_notified);

        // Fresh enter via handle_inline_nav_hover_change starts unarmed.
        state.handle_inline_nav_hover_change("qp-0-0-artist".to_string(), true, &mut tx);
        assert!(!state.is_inline_nav_armed("qp-0-0-artist"));
        assert!(!state.clear_inline_nav_hover_with_tx(&mut tx));
        assert!(state.hovered_inline_nav.is_none());
    }

    #[test]
    fn inline_nav_hover_clears_on_navigation_modals_and_sign_out() {
        let mut state = test_state();
        let arm = |s: &mut AppState| {
            s.hovered_inline_nav = Some((
                "qp-0-0-artist".to_string(),
                Instant::now() - INLINE_NAV_HOVER_ARM_DELAY,
            ));
            s.inline_nav_armed_notified = true;
            assert!(s.is_inline_nav_armed("qp-0-0-artist"));
        };

        arm(&mut state);
        state.select_tab(NavTab::Search);
        assert!(state.hovered_inline_nav.is_none());
        assert!(!state.inline_nav_armed_notified);

        arm(&mut state);
        state.navigate_back();
        assert!(state.hovered_inline_nav.is_none());
        assert!(!state.inline_nav_armed_notified);

        arm(&mut state);
        state.open_accounts_modal();
        assert!(state.hovered_inline_nav.is_none());
        assert!(!state.inline_nav_armed_notified);

        arm(&mut state);
        let track = make_track("track-a", "Track A");
        state.open_context_menu(
            ContextMenuTarget::Track {
                track,
                queue_index: None,
                playlist_browse_id: None,
            },
            PointerPress { x: 100.0, y: 120.0 },
        );
        assert!(state.hovered_inline_nav.is_none());
        assert!(!state.inline_nav_armed_notified);

        arm(&mut state);
        state.sign_out();
        assert!(state.hovered_inline_nav.is_none());
        assert!(!state.inline_nav_armed_notified);

        arm(&mut state);
        state.sign_out_spotify();
        assert!(state.hovered_inline_nav.is_none());
        assert!(!state.inline_nav_armed_notified);

        arm(&mut state);
        state.set_active_provider(MusicProvider::Spotify);
        assert!(state.hovered_inline_nav.is_none());
        assert!(!state.inline_nav_armed_notified);

        arm(&mut state);
        state.toggle_compact_sidebar();
        assert!(state.hovered_inline_nav.is_none());
        assert!(!state.inline_nav_armed_notified);

        arm(&mut state);
        state.clear_search();
        assert!(state.hovered_inline_nav.is_none());
        assert!(!state.inline_nav_armed_notified);

        arm(&mut state);
        let mut tx = Tx::default();
        state.open_media_target_offer(
            ClipboardMediaTarget::Track {
                provider: MusicProvider::YouTubeMusic,
                video_id: "track-offer".to_string(),
                playlist_id: None,
                raw_url: "https://music.youtube.com/watch?v=track-offer".to_string(),
            },
            true,
            &mut tx,
        );
        assert!(state.hovered_inline_nav.is_none());
        assert!(!state.inline_nav_armed_notified);
    }

    #[test]
    fn copy_quick_link_respects_target_precedence() {
        let mut state = test_state();
        let mut tx = Tx::default();

        // None when no context menu, hover, or current track exists.
        assert!(!state.copy_quick_link(&mut tx));
        assert!(state.toasts.entries().is_empty());

        // Empty video ID returns false and does not emit a toast.
        let invalid = ShareTarget::Track {
            provider: MusicProvider::YouTubeMusic,
            video_id: "   ".to_string(),
            title: "Invalid".to_string(),
        };
        assert!(!state.copy_share_target(&invalid, true, &mut tx));
        assert!(state.toasts.entries().is_empty());

        // Current track fallback.
        let current = make_track("cur", "Current Track");
        state.play_track_now(current);
        assert!(state.copy_quick_link(&mut tx));
        assert_eq!(
            state.toasts.front().and_then(|e| e.options.subtitle.as_deref()),
            Some("Current Track")
        );

        // Hovered target overrides current track.
        let hovered = ShareTarget::Track {
            provider: MusicProvider::YouTubeMusic,
            video_id: "hov".to_string(),
            title: "Hovered Track".to_string(),
        };
        state.set_hovered_share_target("slot-hov", hovered, true);
        assert!(state.copy_quick_link(&mut tx));
        assert_eq!(
            state.toasts.front().and_then(|e| e.options.subtitle.as_deref()),
            Some("Hovered Track")
        );

        // Context menu target overrides hovered target and closes the menu.
        let menu_track = make_track("menu", "Menu Track");
        state.open_context_menu(
            ContextMenuTarget::Track {
                track: menu_track,
                queue_index: None,
                playlist_browse_id: None,
            },
            PointerPress { x: 100.0, y: 120.0 },
        );
        assert!(state.copy_quick_link(&mut tx));
        assert!(state.context_menu.is_none());
        assert_eq!(
            state.toasts.front().and_then(|e| e.options.subtitle.as_deref()),
            Some("Menu Track")
        );
    }

    #[test]
    fn toast_auto_dismisses_on_tick() {
        let mut state = test_state();
        let mut tx = Tx::default();

        state.show_toast(
            "copy-link",
            "Link copied",
            Some("Let It Happen".to_string()),
            ToastTone::Success,
            &mut tx,
        );
        assert_eq!(state.toasts.entries().len(), 1);

        // Before 1.8s elapses, toast stays open.
        assert!(!state.step_toast_event(ToastEvent::Tick { now: 1.0 }, &mut tx));
        assert_eq!(state.toasts.entries().len(), 1);

        // At/after 1.8s, toast closes and stack becomes empty.
        assert!(state.step_toast_event(ToastEvent::Tick { now: 2.0 }, &mut tx));
        assert!(state.toasts.entries().is_empty());
    }

    #[test]
    fn mixed_provider_queue_transitions_cleanly() {
        let mut state = test_state();
        let yt1 = make_track_for(MusicProvider::YouTubeMusic, "shared-id", "YT One");
        let sp1 = make_track_for(MusicProvider::Spotify, "shared-id", "Spotify Track");
        let yt2 = make_track_for(MusicProvider::YouTubeMusic, "yt-two", "YT Two");

        state.play_tracks_from(vec![yt1, sp1, yt2], 0);
        assert_eq!(state.queue_index, Some(0));
        assert_eq!(
            state.current_track().map(|t| t.provider),
            Some(MusicProvider::YouTubeMusic)
        );
        assert_eq!(state.playback.provider, MusicProvider::YouTubeMusic);
        assert!(state.is_track_current_for(MusicProvider::YouTubeMusic, "shared-id"));
        assert!(!state.is_track_current_for(MusicProvider::Spotify, "shared-id"));

        state.next_track();
        assert_eq!(state.queue_index, Some(1));
        assert_eq!(
            state.current_track().map(|t| t.provider),
            Some(MusicProvider::Spotify)
        );
        assert_eq!(state.playback.provider, MusicProvider::Spotify);
        assert!(state.is_track_current_for(MusicProvider::Spotify, "shared-id"));
        assert!(!state.is_track_current_for(MusicProvider::YouTubeMusic, "shared-id"));

        state.next_track();
        assert_eq!(state.queue_index, Some(2));
        assert_eq!(
            state.current_track().map(|t| t.provider),
            Some(MusicProvider::YouTubeMusic)
        );
        assert_eq!(state.playback.provider, MusicProvider::YouTubeMusic);

        state.prev_track();
        assert_eq!(state.queue_index, Some(1));
        assert_eq!(
            state.current_track().map(|t| t.provider),
            Some(MusicProvider::Spotify)
        );
        assert_eq!(state.playback.provider, MusicProvider::Spotify);

        state.prev_track();
        assert_eq!(state.queue_index, Some(0));
        assert_eq!(
            state.current_track().map(|t| t.provider),
            Some(MusicProvider::YouTubeMusic)
        );
    }

    #[test]
    fn set_active_provider_updates_field_without_swapping_or_hiding_pooled_views() {
        let mut state = test_state();
        assert_eq!(state.active_provider, MusicProvider::YouTubeMusic);
        state.auth = Some(AuthCredentials {
            cookie: "demo".to_string(),
            account_label: Some("Alex".to_string()),
            auth_user: None,
        });
        state.spotify_authenticated = true;

        let yt_track = make_track_for(MusicProvider::YouTubeMusic, "yt-1", "YT Song");
        let sp_track = make_track_for(MusicProvider::Spotify, "sp-1", "Spotify Song");
        state.ytm_cache.home_shelves = vec![HomeShelf {
            title: "Quick picks".to_string(),
            layout: ShelfLayout::TrackList,
            items: vec![ShelfItem::Track(yt_track.clone())],
        }];
        state.spotify_cache.home_shelves = vec![HomeShelf {
            title: "Recently played".to_string(),
            layout: ShelfLayout::TrackList,
            items: vec![ShelfItem::Track(sp_track.clone())],
        }];
        state.ytm_cache.library.liked_songs = vec![yt_track.clone()];
        state.spotify_cache.library.liked_songs = vec![sp_track.clone()];
        state.rebuild_pooled_home();
        state.rebuild_pooled_library();

        assert_eq!(state.home_shelves.len(), 1);
        assert_eq!(state.home_shelves[0].items.len(), 2);
        assert_eq!(state.library.liked_songs.len(), 2);

        state.set_active_provider(MusicProvider::Spotify);
        assert_eq!(state.active_provider, MusicProvider::Spotify);
        // Pooled views and per-provider caches remain intact!
        assert_eq!(state.home_shelves.len(), 1);
        assert_eq!(state.home_shelves[0].items.len(), 2);
        assert_eq!(state.library.liked_songs.len(), 2);
        assert_eq!(
            state
                .cached_home_for(MusicProvider::YouTubeMusic)
                .map(|s| s.len()),
            Some(1)
        );
        assert_eq!(
            state
                .cached_home_for(MusicProvider::Spotify)
                .map(|s| s.len()),
            Some(1)
        );
    }

    #[test]
    fn merge_cloud_history_sections_orders_standard_buckets_chronologically() {
        let primary = vec![
            HistorySection {
                title: "Yesterday".to_string(),
                tracks: vec![make_track_for(
                    MusicProvider::YouTubeMusic,
                    "yt-y1",
                    "YT Yesterday",
                )],
            },
            HistorySection {
                title: "Last month".to_string(),
                tracks: vec![make_track_for(
                    MusicProvider::YouTubeMusic,
                    "yt-lm1",
                    "YT Last Month",
                )],
            },
            HistorySection {
                title: "Earlier".to_string(),
                tracks: vec![make_track_for(
                    MusicProvider::YouTubeMusic,
                    "yt-e1",
                    "YT Earlier",
                )],
            },
        ];

        let secondary = vec![
            HistorySection {
                title: "Today".to_string(),
                tracks: vec![make_track_for(
                    MusicProvider::Spotify,
                    "sp-t1",
                    "Spotify Today",
                )],
            },
            HistorySection {
                title: "Yesterday".to_string(),
                tracks: vec![make_track_for(
                    MusicProvider::Spotify,
                    "sp-y1",
                    "Spotify Yesterday",
                )],
            },
            HistorySection {
                title: "This week".to_string(),
                tracks: vec![make_track_for(
                    MusicProvider::Spotify,
                    "sp-w1",
                    "Spotify This Week",
                )],
            },
            HistorySection {
                title: "October 2026".to_string(),
                tracks: vec![make_track_for(
                    MusicProvider::Spotify,
                    "sp-oct1",
                    "Spotify October",
                )],
            },
        ];

        let merged = merge_cloud_history_sections(&primary, &secondary);
        let titles: Vec<&str> = merged.iter().map(|s| s.title.as_str()).collect();
        assert_eq!(
            titles,
            vec![
                "Today",
                "Yesterday",
                "This week",
                "Last month",
                "October 2026",
                "Earlier",
            ]
        );
        assert_eq!(merged[1].tracks.len(), 2);
        assert_eq!(merged[1].tracks[0].video_id, "yt-y1");
        assert_eq!(merged[1].tracks[1].video_id, "sp-y1");
    }

    #[test]
    fn open_collection_for_preserves_pooled_caches_and_active_provider() {
        let mut state = test_state();
        state.load_demo_unified_home();
        let initial_home_len = state.home_shelves.len();
        assert_eq!(state.active_provider, MusicProvider::YouTubeMusic);

        state.open_collection_for(
            MusicProvider::Spotify,
            "37i9dQZF1DXcBWIGoYBM5M".to_string(),
            BrowseKind::Playlist,
        );

        assert_eq!(state.active_provider, MusicProvider::YouTubeMusic);
        assert_eq!(state.active_tab, NavTab::Collection);
        assert_eq!(state.active_collection_provider, Some(MusicProvider::Spotify));
        assert_eq!(state.active_collection_kind, Some(BrowseKind::Playlist));
        assert_eq!(state.home_shelves.len(), initial_home_len);
    }

    #[test]
    fn pool_home_shelves_merges_quick_picks_dedups_and_interleaves_shelves() {
        let make_browse = |provider: MusicProvider, id: &str, title: &str| {
            ShelfItem::Browse(BrowseSummary {
                provider,
                browse_id: id.to_string(),
                title: title.to_string(),
                subtitle: "Album".to_string(),
                kind: BrowseKind::Album,
                thumbnail_url: None,
                playlist_id: None,
                artist_browse_id: None,
                artist_name: None,
            })
        };

        // Single-provider passthrough
        let yt_only = vec![HomeShelf {
            title: "Quick picks".to_string(),
            layout: ShelfLayout::TrackList,
            items: vec![ShelfItem::Track(make_track_for(
                MusicProvider::YouTubeMusic,
                "yt-1",
                "Track 1",
            ))],
        }];
        assert_eq!(pool_home_shelves(&yt_only, &[]), yt_only);
        assert_eq!(pool_home_shelves(&[], &yt_only), yt_only);

        // Build 15 YTM tracks and 15 Spotify tracks, with one cross-provider title/artist dup.
        let mut yt_tracks: Vec<ShelfItem> = (0..15)
            .map(|i| {
                ShelfItem::Track(make_track_for(
                    MusicProvider::YouTubeMusic,
                    &format!("yt-{i}"),
                    &format!("YT Song {i}"),
                ))
            })
            .collect();
        yt_tracks[0] = ShelfItem::Track(Track {
            provider: MusicProvider::YouTubeMusic,
            video_id: "yt-shared".to_string(),
            title: "Instant Crush".to_string(),
            artist: "Daft Punk".to_string(),
            artist_browse_id: None,
            album: None,
            album_browse_id: None,
            duration_text: None,
            duration_secs: None,
            thumbnail_url: None,
            playlist_id: None,
            set_video_id: None,
            is_liked: false,
        });

        let mut sp_tracks: Vec<ShelfItem> = (0..15)
            .map(|i| {
                ShelfItem::Track(make_track_for(
                    MusicProvider::Spotify,
                    &format!("sp-{i}"),
                    &format!("SP Song {i}"),
                ))
            })
            .collect();
        // Same song title + artist (different case) from Spotify should be deduplicated.
        sp_tracks[0] = ShelfItem::Track(Track {
            provider: MusicProvider::Spotify,
            video_id: "sp-shared".to_string(),
            title: "instant crush".to_string(),
            artist: "daft punk".to_string(),
            artist_browse_id: None,
            album: None,
            album_browse_id: None,
            duration_text: None,
            duration_secs: None,
            thumbnail_url: None,
            playlist_id: None,
            set_video_id: None,
            is_liked: false,
        });

        let ytm = vec![
            HomeShelf {
                title: "Quick picks".to_string(),
                layout: ShelfLayout::TrackList,
                items: yt_tracks,
            },
            HomeShelf {
                title: "Listen again".to_string(),
                layout: ShelfLayout::CardGrid,
                items: vec![
                    make_browse(MusicProvider::YouTubeMusic, "yt-a1", "RAM"),
                    make_browse(MusicProvider::YouTubeMusic, "yt-a2", "Currents"),
                ],
            },
            HomeShelf {
                title: "Top artists".to_string(),
                layout: ShelfLayout::CardGrid,
                items: vec![make_browse(MusicProvider::YouTubeMusic, "yt-ar1", "Daft Punk")],
            },
        ];

        let spotify = vec![
            HomeShelf {
                title: "Recently played".to_string(),
                layout: ShelfLayout::TrackList,
                items: sp_tracks,
            },
            HomeShelf {
                title: "Your playlists".to_string(),
                layout: ShelfLayout::CardGrid,
                items: vec![make_browse(MusicProvider::Spotify, "sp-p1", "Discover Weekly")],
            },
            HomeShelf {
                title: "top artists".to_string(),
                layout: ShelfLayout::CardGrid,
                items: vec![make_browse(MusicProvider::Spotify, "sp-ar1", "Frank Ocean")],
            },
        ];

        let pooled = pool_home_shelves(&ytm, &spotify);
        let titles: Vec<&str> = pooled.iter().map(|s| s.title.as_str()).collect();
        assert_eq!(
            titles,
            vec!["Quick picks", "Listen again", "Your playlists", "Top artists"]
        );

        // Quick picks capped at 20 tracks, interleaved, with cross-provider duplicate removed.
        assert_eq!(pooled[0].layout, ShelfLayout::TrackList);
        assert_eq!(pooled[0].items.len(), 20);
        let qp_ids: Vec<&str> = pooled[0]
            .items
            .iter()
            .filter_map(|item| match item {
                ShelfItem::Track(t) => Some(t.video_id.as_str()),
                ShelfItem::Browse(_) => None,
            })
            .collect();
        assert_eq!(qp_ids[0], "yt-shared");
        assert!(!qp_ids.contains(&"sp-shared"));
        assert_eq!(qp_ids[1], "yt-1");
        assert_eq!(qp_ids[2], "sp-1");

        // Matching case-insensitive CardGrid shelf ("Top artists" / "top artists") merged cleanly.
        assert_eq!(pooled[3].items.len(), 2);
    }

    #[test]
    fn pool_search_results_scores_top_result_and_interleaves_lists() {
        assert!(pool_search_results("daft", SearchFilter::All, None, None).is_none());

        let yt_song = make_track_for(MusicProvider::YouTubeMusic, "yt-s1", "One More Time");
        let sp_song = make_track_for(MusicProvider::Spotify, "sp-s1", "Harder Better");

        let yt_res = SearchResults {
            query: "daft punk".to_string(),
            filter: SearchFilter::All,
            top_result: Some(ShelfItem::Browse(BrowseSummary {
                provider: MusicProvider::YouTubeMusic,
                browse_id: "yt-top".to_string(),
                title: "Daft Punk Essentials".to_string(), // starts_with -> score 2
                subtitle: "Playlist".to_string(),
                kind: BrowseKind::Playlist,
                thumbnail_url: None,
                playlist_id: None,
                artist_browse_id: None,
                artist_name: None,
            })),
            songs: vec![yt_song.clone()],
            albums: vec![BrowseSummary {
                provider: MusicProvider::YouTubeMusic,
                browse_id: "yt-al1".to_string(),
                title: "Discovery".to_string(),
                subtitle: "Album".to_string(),
                kind: BrowseKind::Album,
                thumbnail_url: None,
                playlist_id: None,
                artist_browse_id: None,
                artist_name: None,
            }],
            artists: vec![],
            playlists: vec![],
        };

        let sp_res = SearchResults {
            query: "daft punk".to_string(),
            filter: SearchFilter::All,
            top_result: Some(ShelfItem::Browse(BrowseSummary {
                provider: MusicProvider::Spotify,
                browse_id: "sp-top".to_string(),
                title: "Daft Punk".to_string(), // exact -> score 3
                subtitle: "Artist".to_string(),
                kind: BrowseKind::Artist,
                thumbnail_url: None,
                playlist_id: None,
                artist_browse_id: None,
                artist_name: None,
            })),
            songs: vec![sp_song.clone()],
            albums: vec![BrowseSummary {
                provider: MusicProvider::Spotify,
                browse_id: "sp-al1".to_string(),
                title: "Homework".to_string(),
                subtitle: "Album".to_string(),
                kind: BrowseKind::Album,
                thumbnail_url: None,
                playlist_id: None,
                artist_browse_id: None,
                artist_name: None,
            }],
            artists: vec![],
            playlists: vec![],
        };

        // Exact Spotify match beats YTM prefix match.
        let pooled =
            pool_search_results("Daft Punk", SearchFilter::All, Some(&yt_res), Some(&sp_res))
                .expect("pooled search results");
        assert_eq!(
            pooled.top_result.as_ref().map(|t| t.title()),
            Some("Daft Punk")
        );
        assert_eq!(pooled.songs.len(), 2);
        assert_eq!(pooled.songs[0].video_id, "yt-s1");
        assert_eq!(pooled.songs[1].video_id, "sp-s1");
        assert_eq!(pooled.albums.len(), 2);
        assert_eq!(pooled.albums[0].browse_id, "yt-al1");
        assert_eq!(pooled.albums[1].browse_id, "sp-al1");

        // Tie on exact match prefers YTM.
        let mut yt_exact = yt_res.clone();
        yt_exact.top_result = Some(ShelfItem::Browse(BrowseSummary {
            provider: MusicProvider::YouTubeMusic,
            browse_id: "yt-exact".to_string(),
            title: "Daft Punk".to_string(),
            subtitle: "Artist".to_string(),
            kind: BrowseKind::Artist,
            thumbnail_url: None,
            playlist_id: None,
            artist_browse_id: None,
            artist_name: None,
        }));
        let tied =
            pool_search_results("daft punk", SearchFilter::All, Some(&yt_exact), Some(&sp_res))
                .expect("tied search results");
        assert!(matches!(
            tied.top_result,
            Some(ShelfItem::Browse(ref b)) if b.provider == MusicProvider::YouTubeMusic
        ));
    }

    #[test]
    fn pool_library_data_interleaves_and_deduplicates_liked_songs_and_playlists() {
        let ytm = LibraryData {
            liked_songs: vec![
                make_track_for(MusicProvider::YouTubeMusic, "yt-1", "YT 1"),
                make_track_for(MusicProvider::YouTubeMusic, "yt-1", "YT 1 Dup"),
                make_track_for(MusicProvider::YouTubeMusic, "yt-2", "YT 2"),
            ],
            playlists: vec![BrowseSummary {
                provider: MusicProvider::YouTubeMusic,
                browse_id: "yt-pl-1".to_string(),
                title: "YT Playlist".to_string(),
                subtitle: "10 songs".to_string(),
                kind: BrowseKind::Playlist,
                thumbnail_url: None,
                playlist_id: None,
                artist_browse_id: None,
                artist_name: None,
            }],
            albums: vec![
                BrowseSummary {
                    provider: MusicProvider::YouTubeMusic,
                    browse_id: "MPREb_yt_1".to_string(),
                    title: "YT Album 1".to_string(),
                    subtitle: "Album · Artist".to_string(),
                    kind: BrowseKind::Album,
                    thumbnail_url: None,
                    playlist_id: None,
                    artist_browse_id: None,
                    artist_name: None,
                },
                BrowseSummary {
                    provider: MusicProvider::YouTubeMusic,
                    browse_id: "MPREb_yt_1".to_string(),
                    title: "YT Album 1 Dup".to_string(),
                    subtitle: "Album · Artist".to_string(),
                    kind: BrowseKind::Album,
                    thumbnail_url: None,
                    playlist_id: None,
                    artist_browse_id: None,
                    artist_name: None,
                },
            ],
            artists: vec![BrowseSummary {
                provider: MusicProvider::YouTubeMusic,
                browse_id: "UC_yt_1".to_string(),
                title: "YT Artist 1".to_string(),
                subtitle: "Artist".to_string(),
                kind: BrowseKind::Artist,
                thumbnail_url: None,
                playlist_id: None,
                artist_browse_id: None,
                artist_name: None,
            }],
        };
        let spotify = LibraryData {
            liked_songs: vec![
                make_track_for(MusicProvider::Spotify, "sp-1", "SP 1"),
                make_track_for(MusicProvider::Spotify, "sp-2", "SP 2"),
            ],
            playlists: vec![
                BrowseSummary {
                    provider: MusicProvider::Spotify,
                    browse_id: "sp-pl-1".to_string(),
                    title: "SP Playlist 1".to_string(),
                    subtitle: "20 songs".to_string(),
                    kind: BrowseKind::Playlist,
                    thumbnail_url: None,
                    playlist_id: None,
                    artist_browse_id: None,
                    artist_name: None,
                },
                BrowseSummary {
                    provider: MusicProvider::Spotify,
                    browse_id: "sp-pl-1".to_string(),
                    title: "SP Playlist 1 Dup".to_string(),
                    subtitle: "20 songs".to_string(),
                    kind: BrowseKind::Playlist,
                    thumbnail_url: None,
                    playlist_id: None,
                    artist_browse_id: None,
                    artist_name: None,
                },
            ],
            albums: vec![BrowseSummary {
                provider: MusicProvider::Spotify,
                browse_id: "spotify:album:sp_alb_1".to_string(),
                title: "SP Album 1".to_string(),
                subtitle: "Album · Artist".to_string(),
                kind: BrowseKind::Album,
                thumbnail_url: None,
                playlist_id: None,
                artist_browse_id: None,
                artist_name: None,
            }],
            artists: vec![
                BrowseSummary {
                    provider: MusicProvider::Spotify,
                    browse_id: "spotify:artist:sp_art_1".to_string(),
                    title: "SP Artist 1".to_string(),
                    subtitle: "Artist".to_string(),
                    kind: BrowseKind::Artist,
                    thumbnail_url: None,
                    playlist_id: None,
                    artist_browse_id: None,
                    artist_name: None,
                },
                BrowseSummary {
                    provider: MusicProvider::Spotify,
                    browse_id: "spotify:artist:sp_art_1".to_string(),
                    title: "SP Artist 1 Dup".to_string(),
                    subtitle: "Artist".to_string(),
                    kind: BrowseKind::Artist,
                    thumbnail_url: None,
                    playlist_id: None,
                    artist_browse_id: None,
                    artist_name: None,
                },
            ],
        };

        let pooled = pool_library_data(&ytm, &spotify);
        let song_ids: Vec<&str> = pooled
            .liked_songs
            .iter()
            .map(|t| t.video_id.as_str())
            .collect();
        assert_eq!(song_ids, vec!["yt-1", "sp-1", "sp-2", "yt-2"]);

        let pl_ids: Vec<&str> = pooled
            .playlists
            .iter()
            .map(|p| p.browse_id.as_str())
            .collect();
        assert_eq!(pl_ids, vec!["yt-pl-1", "sp-pl-1"]);

        let album_ids: Vec<&str> = pooled.albums.iter().map(|a| a.browse_id.as_str()).collect();
        assert_eq!(album_ids, vec!["MPREb_yt_1", "spotify:album:sp_alb_1"]);

        let artist_ids: Vec<&str> = pooled.artists.iter().map(|a| a.browse_id.as_str()).collect();
        assert_eq!(artist_ids, vec!["UC_yt_1", "spotify:artist:sp_art_1"]);
    }

    #[test]
    fn albums_and_artists_tabs_auto_load_library_and_preserve_back_stack() {
        let mut state = test_state();
        state.is_demo_scene = false;
        state.auth = Some(AuthCredentials {
            cookie: "SAPISID=test".to_string(),
            account_label: Some("User".to_string()),
            auth_user: None,
        });

        state.select_tab(NavTab::Albums);
        assert_eq!(state.active_tab, NavTab::Albums);
        assert!(state.is_loading_library_for(MusicProvider::YouTubeMusic));

        let album = BrowseSummary {
            provider: MusicProvider::YouTubeMusic,
            browse_id: "MPREb_test_album".to_string(),
            title: "Test Album".to_string(),
            subtitle: "Album · Test Artist".to_string(),
            kind: BrowseKind::Album,
            thumbnail_url: None,
            playlist_id: None,
            artist_browse_id: None,
            artist_name: Some("Test Artist".to_string()),
        };
        state.open_browse_summary(&album);
        assert_eq!(state.active_tab, NavTab::Collection);
        state.navigate_back();
        assert_eq!(state.active_tab, NavTab::Albums);

        state.ytm_cache.is_loading_library = false;
        state.ytm_cache.has_loaded_library = false;
        state.select_tab(NavTab::Artists);
        assert_eq!(state.active_tab, NavTab::Artists);
        assert!(state.is_loading_library_for(MusicProvider::YouTubeMusic));

        let artist = BrowseSummary {
            provider: MusicProvider::YouTubeMusic,
            browse_id: "UC_test_artist".to_string(),
            title: "Test Artist".to_string(),
            subtitle: "Artist".to_string(),
            kind: BrowseKind::Artist,
            thumbnail_url: None,
            playlist_id: None,
            artist_browse_id: None,
            artist_name: None,
        };
        state.open_browse_summary(&artist);
        assert_eq!(state.active_tab, NavTab::Collection);
        state.navigate_back();
        assert_eq!(state.active_tab, NavTab::Artists);
    }

    #[test]
    fn collect_library_artwork_includes_albums_and_artists_with_caps() {
        let make_browse = |kind: BrowseKind, prefix: &str, count: usize| -> Vec<BrowseSummary> {
            (0..count)
                .map(|i| BrowseSummary {
                    provider: MusicProvider::YouTubeMusic,
                    browse_id: format!("{prefix}-{i}"),
                    title: format!("Item {i}"),
                    subtitle: String::new(),
                    kind,
                    thumbnail_url: Some(format!("https://img.example/{prefix}-{i}.jpg")),
                    playlist_id: None,
                    artist_browse_id: None,
                    artist_name: None,
                })
                .collect()
        };
        let liked_songs: Vec<Track> = (0..100)
            .map(|i| {
                let mut t = make_track_for(MusicProvider::YouTubeMusic, &format!("v-{i}"), "Song");
                t.thumbnail_url = Some(format!("https://img.example/liked-{i}.jpg"));
                t
            })
            .collect();
        let lib = LibraryData {
            liked_songs,
            playlists: make_browse(BrowseKind::Playlist, "pl", 55),
            albums: make_browse(BrowseKind::Album, "alb", 55),
            artists: make_browse(BrowseKind::Artist, "art", 55),
        };
        let urls = collect_library_artwork(&lib);
        assert_eq!(urls.len(), 60 + 40 + 40 + 40);
        assert!(urls.iter().any(|u| u == "https://img.example/alb-0.jpg"));
        assert!(urls.iter().any(|u| u == "https://img.example/art-0.jpg"));
        assert!(!urls.iter().any(|u| u == "https://img.example/liked-60.jpg"));
        assert!(!urls.iter().any(|u| u == "https://img.example/alb-40.jpg"));
        assert!(!urls.iter().any(|u| u == "https://img.example/art-40.jpg"));
    }

    #[test]
    fn toggle_home_shelf_expanded_tracks_state_and_clears_on_demo_load() {
        let mut state = test_state();
        state.ytm_cache.home_shelves = vec![
            HomeShelf {
                title: "Quick picks".to_string(),
                layout: ShelfLayout::TrackList,
                items: vec![ShelfItem::Track(make_track("yt-1", "Track 1"))],
            },
            HomeShelf {
                title: "Albums".to_string(),
                layout: ShelfLayout::CardGrid,
                items: vec![ShelfItem::Track(make_track("yt-2", "Track 2"))],
            },
        ];
        state.rebuild_pooled_home();
        assert!(!state.is_home_shelf_expanded(0));

        // Out-of-bounds indices are ignored.
        state.toggle_home_shelf_expanded(2);
        assert!(!state.is_home_shelf_expanded(2));

        state.toggle_home_shelf_expanded(0);
        assert!(state.is_home_shelf_expanded(0));
        assert!(!state.is_home_shelf_expanded(1));

        state.toggle_home_shelf_expanded(1);
        assert!(state.is_home_shelf_expanded(0));
        assert!(state.is_home_shelf_expanded(1));

        state.toggle_home_shelf_expanded(0);
        assert!(!state.is_home_shelf_expanded(0));
        assert!(state.is_home_shelf_expanded(1));

        // Shrinking home_shelves prunes out-of-bounds expanded indices.
        state.ytm_cache.home_shelves.truncate(1);
        state.rebuild_pooled_home();
        assert!(!state.is_home_shelf_expanded(1));

        state.toggle_home_shelf_expanded(0);
        assert!(state.is_home_shelf_expanded(0));

        state.load_demo_home();
        assert!(!state.is_home_shelf_expanded(0));
        assert_eq!(state.home_shelves.len(), 3);
        assert_eq!(state.home_shelves[0].items.len(), 20);
        assert_eq!(state.home_shelves[1].items.len(), 16);
        assert_eq!(state.home_shelves[2].items.len(), 10);
    }

    #[test]
    fn profile_footer_label_and_avatar_initial_follow_priority_rules() {
        let mut state = test_state();
        assert_eq!(state.profile_footer_label(), "Sign in");
        assert_eq!(state.profile_avatar_initial(), None);
        assert!(!state.has_any_connected_provider());
        assert!(!state.show_source_labels());
        assert_eq!(state.home_providers(), vec![MusicProvider::YouTubeMusic]);

        state.is_signing_in_spotify = true;
        assert_eq!(state.profile_footer_label(), "Connecting...");
        assert_eq!(state.profile_avatar_initial(), None);
        state.is_signing_in_spotify = false;

        // Generic YTM account label falls back to "Account" with no avatar initial.
        state.auth = Some(AuthCredentials {
            cookie: "demo".to_string(),
            account_label: Some("YouTube Music".to_string()),
            auth_user: None,
        });
        assert_eq!(state.profile_footer_label(), "Account");
        assert_eq!(state.profile_avatar_initial(), None);
        assert!(state.has_any_connected_provider());
        assert!(!state.show_source_labels());

        // Personal YTM display name is shown with uppercase initial.
        state.auth = Some(AuthCredentials {
            cookie: "demo".to_string(),
            account_label: Some("jordan lee".to_string()),
            auth_user: None,
        });
        assert_eq!(state.profile_footer_label(), "jordan lee");
        assert_eq!(state.profile_avatar_initial(), Some("J".to_string()));

        // Generic Spotify label does not override personal YTM name.
        state.spotify_authenticated = true;
        state.spotify_account_label = Some("Spotify".to_string());
        assert_eq!(state.profile_footer_label(), "jordan lee");
        assert!(state.has_multiple_connected_providers());
        assert!(state.show_source_labels());
        assert_eq!(
            state.home_providers(),
            vec![MusicProvider::YouTubeMusic, MusicProvider::Spotify]
        );

        // Personal Spotify display name takes precedence over YTM name.
        state.spotify_account_label = Some("Alex Rivera".to_string());
        assert_eq!(state.profile_footer_label(), "Alex Rivera");
        assert_eq!(state.profile_avatar_initial(), Some("A".to_string()));

        // Non-alphanumeric leading char produces None for avatar initial.
        state.spotify_account_label = Some("★ Star".to_string());
        assert_eq!(state.profile_footer_label(), "★ Star");
        assert_eq!(state.profile_avatar_initial(), None);
    }

    #[test]
    fn spotify_sign_in_seq_ignores_stale_results() {
        let mut state = test_state();
        state.is_signing_in_spotify = true;
        state.spotify_authenticated = false;
        state.spotify_sign_in_seq = 1;

        state.cancel_spotify_sign_in();
        assert_eq!(state.spotify_sign_in_seq, 2);
        assert!(!state.is_signing_in_spotify);

        let _ = state.bg_tx.send(BgEvent::SpotifySignInFinished {
            seq: 1,
            result: Ok(SpotifyAuthSummary {
                display_name: Some("Stale User".to_string()),
                username: Some("stale".to_string()),
            }),
        });
        let _ = state.bg_tx.send(BgEvent::SpotifySignInFinished {
            seq: 1,
            result: Err("stale error".to_string()),
        });
        let mut tx = Tx::default();
        state.poll(&mut tx);

        assert!(!state.spotify_authenticated);
        assert!(state.spotify_account_label.is_none());
        assert!(state.spotify_auth_error.is_none());

        // A matching seq applies normally.
        state.is_signing_in_spotify = true;
        let _ = state.bg_tx.send(BgEvent::SpotifySignInFinished {
            seq: 2,
            result: Ok(SpotifyAuthSummary {
                display_name: Some("Alex Rivera".to_string()),
                username: Some("alex".to_string()),
            }),
        });
        state.poll(&mut tx);

        assert!(state.spotify_authenticated);
        assert!(!state.is_signing_in_spotify);
        assert_eq!(state.spotify_account_label.as_deref(), Some("Alex Rivera"));
        assert!(state.spotify_auth_error.is_none());
    }

    #[test]
    fn sign_out_clears_ytm_caches_without_leaking_and_close_accounts_modal_clears_cookie() {
        let mut state = test_state();
        state.auth = Some(AuthCredentials {
            cookie: "SAPISID=secret".to_string(),
            account_label: Some("Alex".to_string()),
            auth_user: Some("0".to_string()),
        });
        state.spotify_authenticated = true;
        state.spotify_account_label = Some("Alex".to_string());

        state.ytm_cache.home_shelves = vec![HomeShelf {
            title: "Private YTM Mix".to_string(),
            layout: ShelfLayout::TrackList,
            items: vec![ShelfItem::Track(make_track("yt-private", "Private Song"))],
        }];
        state.ytm_cache.is_loading_home = true;
        state.ytm_cache.home_error = Some("stale".to_string());

        state.spotify_cache.home_shelves = vec![HomeShelf {
            title: "Spotify Picks".to_string(),
            layout: ShelfLayout::TrackList,
            items: vec![ShelfItem::Track(make_track_for(
                MusicProvider::Spotify,
                "sp-1",
                "Spotify Song",
            ))],
        }];

        state.search_seq = 1;
        state.search_input = TextEdit::new("unsaved draft");
        state.ytm_cache.search_seq = 1;
        state.ytm_cache.is_searching = true;
        state.ytm_cache.search_error = Some("err".to_string());
        state.ytm_cache.search_results = Some(SearchResults {
            query: "Björk".to_string(),
            filter: SearchFilter::All,
            top_result: Some(ShelfItem::Track(make_track("yt-q", "Björk Live"))),
            songs: vec![make_track("yt-q", "Björk Live")],
            ..SearchResults::default()
        });
        state.spotify_cache.search_seq = 1;
        state.spotify_cache.search_results = Some(SearchResults {
            query: "Björk".to_string(),
            filter: SearchFilter::All,
            top_result: Some(ShelfItem::Track(make_track_for(
                MusicProvider::Spotify,
                "sp-q",
                "BJÖRK",
            ))),
            songs: vec![make_track_for(MusicProvider::Spotify, "sp-q", "BJÖRK")],
            ..SearchResults::default()
        });

        state.rebuild_pooled_home();
        state.rebuild_pooled_search();

        // Submitted query is preserved over live input, and Unicode case folding scores exact match.
        let pooled_search = state.search_results.as_ref().expect("pooled search");
        assert_eq!(pooled_search.query, "Björk");
        assert_eq!(
            pooled_search.top_result.as_ref().map(|item| item.title()),
            Some("BJÖRK")
        );

        state.toggle_home_shelf_expanded(0);
        assert!(state.is_home_shelf_expanded(0));

        let prev_ytm_home_seq = state.ytm_cache.home_seq;
        let prev_ytm_search_seq = state.ytm_cache.search_seq;
        let prev_sp_home_seq = state.spotify_cache.home_seq;

        state.sign_out();

        assert!(state.auth.is_none());
        assert!(state.ytm_cache.home_shelves.is_empty());
        assert!(!state.ytm_cache.is_loading_home);
        assert!(state.ytm_cache.home_error.is_none());
        assert_eq!(state.ytm_cache.home_seq, prev_ytm_home_seq.wrapping_add(1));
        assert!(state.ytm_cache.search_results.is_none());
        assert!(!state.ytm_cache.is_searching);
        assert!(state.ytm_cache.search_error.is_none());
        assert_eq!(
            state.ytm_cache.search_seq,
            prev_ytm_search_seq.wrapping_add(1)
        );
        assert!(state.expanded_home_shelves.is_empty());
        assert_eq!(state.spotify_cache.home_seq, prev_sp_home_seq);
        assert_eq!(state.home_shelves.len(), 1);
        assert_eq!(state.home_shelves[0].title, "Spotify Picks");
        let after_search = state
            .search_results
            .as_ref()
            .expect("spotify search remains");
        assert_eq!(after_search.songs.len(), 1);
        assert_eq!(after_search.songs[0].video_id, "sp-q");

        // Signing out Spotify later must not leak cleared private YTM shelves.
        state.sign_out_spotify();
        assert!(state.home_shelves.is_empty());
        assert!(state.search_results.is_none());

        // Closing the accounts modal clears sensitive cookie text and status notices.
        state.accounts_modal_open = true;
        state.ytm_cookie_editor_open = true;
        state.cookie_input = TextEdit::new("SAPISID=top-secret");
        state.auth_error = Some("bad cookie".to_string());
        state.auth_status_notice = Some("Signed out.".to_string());
        state.close_accounts_modal();

        assert!(!state.accounts_modal_open);
        assert!(!state.ytm_cookie_editor_open);
        assert!(state.cookie_input.text.is_empty());
        assert!(state.auth_error.is_none());
        assert!(state.auth_status_notice.is_none());
    }

    fn make_collection_detail(
        provider: MusicProvider,
        browse_id: &str,
        title: &str,
        kind: BrowseKind,
    ) -> CollectionDetail {
        CollectionDetail {
            provider,
            browse_id: browse_id.to_string(),
            title: title.to_string(),
            subtitle: "Subtitle".to_string(),
            kind,
            thumbnail_url: Some("https://example.com/art.jpg".to_string()),
            artist_browse_id: (kind == BrowseKind::Album)
                .then(|| "UC_demo_daft_punk".to_string()),
            artist_name: Some("Daft Punk".to_string()),
            tracks: vec![make_track_for(provider, &format!("vid-{browse_id}"), "Track 1")],
            albums: Vec::new(),
            more_tracks_browse_id: None,
        }
    }

    #[test]
    fn nav_history_supports_multi_level_drill_down_and_back() {
        let mut state = test_state();
        state.load_demo_home();
        assert_eq!(state.active_tab, NavTab::Home);
        assert!(!state.can_navigate_back());

        // Home -> Artist
        state.open_collection_for(
            MusicProvider::YouTubeMusic,
            "UC_demo_daft_punk".to_string(),
            BrowseKind::Artist,
        );
        assert_eq!(state.active_tab, NavTab::Collection);
        assert_eq!(state.active_collection_id.as_deref(), Some("UC_demo_daft_punk"));
        assert_eq!(state.active_collection_kind, Some(BrowseKind::Artist));
        assert!(state.can_navigate_back());
        assert_eq!(state.nav_history.len(), 1);

        // Toggle expanded top songs, then drill into Album -> resets expanded flag
        state.toggle_artist_top_songs_expanded();
        assert!(state.artist_top_songs_expanded);

        let album = BrowseSummary {
            provider: MusicProvider::YouTubeMusic,
            browse_id: "MPREb_demo_ram".to_string(),
            title: "Random Access Memories".to_string(),
            subtitle: "2013 · Album".to_string(),
            kind: BrowseKind::Album,
            thumbnail_url: Some("demo://cover-1".to_string()),
            playlist_id: None,
            artist_browse_id: Some("UC_demo_daft_punk".to_string()),
            artist_name: Some("Daft Punk".to_string()),
        };
        state.open_browse_summary(&album);
        assert_eq!(state.active_tab, NavTab::Collection);
        assert_eq!(state.active_collection_id.as_deref(), Some("MPREb_demo_ram"));
        assert_eq!(state.active_collection_kind, Some(BrowseKind::Album));
        assert!(!state.artist_top_songs_expanded);
        assert_eq!(state.nav_history.len(), 2);

        // Back -> Artist
        state.navigate_back();
        assert_eq!(state.active_tab, NavTab::Collection);
        assert_eq!(state.active_collection_id.as_deref(), Some("UC_demo_daft_punk"));
        assert_eq!(state.active_collection_kind, Some(BrowseKind::Artist));
        assert!(!state.is_loading_collection);
        assert_eq!(
            state.collection.as_ref().map(|c| c.title.as_str()),
            Some("Daft Punk")
        );
        assert!(state.can_navigate_back());

        // Back -> Home
        state.navigate_back();
        assert_eq!(state.active_tab, NavTab::Home);
        assert!(!state.can_navigate_back());

        // Top-level sidebar tab clears nav_history
        state.open_collection_for(
            MusicProvider::YouTubeMusic,
            "UC_demo_daft_punk".to_string(),
            BrowseKind::Artist,
        );
        assert_eq!(state.nav_history.len(), 1);
        state.select_tab(NavTab::Search);
        assert!(state.nav_history.is_empty());
        assert!(!state.can_navigate_back());
    }

    #[test]
    fn collection_lru_cache_hits_instantly_and_evicts_past_capacity() {
        let mut state = test_state();
        state.is_demo_scene = false;
        state.spotify_authenticated = true;

        // Fill cache with 24 collections (0..24)
        for i in 0..COLLECTION_CACHE_CAPACITY {
            let detail = make_collection_detail(
                MusicProvider::YouTubeMusic,
                &format!("MPREb_{i}"),
                &format!("Album {i}"),
                BrowseKind::Album,
            );
            state.store_cached_collection(&detail);
        }
        assert_eq!(state.collection_cache.len(), COLLECTION_CACHE_CAPACITY);

        // Touch entry 0 so it becomes MRU and entry 1 becomes LRU.
        state.open_collection_for(
            MusicProvider::YouTubeMusic,
            "MPREb_0".to_string(),
            BrowseKind::Album,
        );
        assert!(!state.is_loading_collection);
        assert_eq!(
            state.collection.as_ref().map(|c| c.title.as_str()),
            Some("Album 0")
        );

        // Insert a 25th entry -> evicts entry 1 (LRU), keeps entry 0 (MRU).
        let extra = make_collection_detail(
            MusicProvider::Spotify,
            "spotify:album:4aawyAB9vmqN3uQ7FjRGTy",
            "Spotify Cached Album",
            BrowseKind::Album,
        );
        state.store_cached_collection(&extra);
        assert_eq!(state.collection_cache.len(), COLLECTION_CACHE_CAPACITY);
        assert!(
            state
                .get_cached_collection(MusicProvider::YouTubeMusic, "MPREb_1", BrowseKind::Album)
                .is_none()
        );
        assert!(
            state
                .get_cached_collection(MusicProvider::YouTubeMusic, "MPREb_0", BrowseKind::Album)
                .is_some()
        );

        // Raw Spotify ID normalizes to the same cache key as spotify:album:<id>.
        state.open_collection_for(
            MusicProvider::Spotify,
            "4aawyAB9vmqN3uQ7FjRGTy".to_string(),
            BrowseKind::Album,
        );
        assert!(!state.is_loading_collection);
        assert_eq!(
            state.collection.as_ref().map(|c| c.title.as_str()),
            Some("Spotify Cached Album")
        );
    }

    #[test]
    fn optimistic_header_and_stale_collection_seq_rejection() {
        let mut state = test_state();
        state.is_demo_scene = false;
        let mut tx = Tx::default();

        let browse_a = BrowseSummary {
            provider: MusicProvider::YouTubeMusic,
            browse_id: "MPREb_album_a".to_string(),
            title: "Album A".to_string(),
            subtitle: "2020 · Artist A".to_string(),
            kind: BrowseKind::Album,
            thumbnail_url: Some("https://example.com/a.jpg".to_string()),
            playlist_id: None,
            artist_browse_id: Some("UC_artist_a".to_string()),
            artist_name: Some("Artist A".to_string()),
        };
        state.open_browse_summary(&browse_a);
        let seq_a = state.collection_seq;
        assert!(state.is_loading_collection);
        let opt = state.collection.as_ref().expect("optimistic header");
        assert_eq!(opt.title, "Album A");
        assert_eq!(opt.subtitle, "2020 · Artist A");
        assert_eq!(opt.artist_browse_id.as_deref(), Some("UC_artist_a"));
        assert!(opt.tracks.is_empty());

        // Navigate to Album B before Album A returns.
        let browse_b = BrowseSummary {
            provider: MusicProvider::YouTubeMusic,
            browse_id: "MPREb_album_b".to_string(),
            title: "Album B".to_string(),
            subtitle: "2021 · Artist B".to_string(),
            kind: BrowseKind::Album,
            thumbnail_url: Some("https://example.com/b.jpg".to_string()),
            playlist_id: None,
            artist_browse_id: Some("UC_artist_b".to_string()),
            artist_name: Some("Artist B".to_string()),
        };
        state.open_browse_summary(&browse_b);
        let seq_b = state.collection_seq;
        assert_ne!(seq_a, seq_b);
        assert_eq!(
            state.collection.as_ref().map(|c| c.title.as_str()),
            Some("Album B")
        );

        // Stale Album A response arrives: cached in LRU, but does NOT overwrite Album B!
        let epoch = state.provider_epoch(MusicProvider::YouTubeMusic);
        let loaded_a = make_collection_detail(
            MusicProvider::YouTubeMusic,
            "MPREb_album_a",
            "Album A Full",
            BrowseKind::Album,
        );
        let _ = state.bg_tx.send(BgEvent::CollectionLoaded {
            seq: seq_a,
            epoch,
            provider: MusicProvider::YouTubeMusic,
            browse_id: "MPREb_album_a".to_string(),
            result: Ok(loaded_a),
        });
        state.poll(&mut tx);
        assert!(state.is_loading_collection);
        assert_eq!(
            state.collection.as_ref().map(|c| c.title.as_str()),
            Some("Album B")
        );

        // Stale error for seq_a is also ignored.
        let _ = state.bg_tx.send(BgEvent::CollectionLoaded {
            seq: seq_a,
            epoch,
            provider: MusicProvider::YouTubeMusic,
            browse_id: "MPREb_album_a".to_string(),
            result: Err("stale error".to_string()),
        });
        state.poll(&mut tx);
        assert!(state.collection_error.is_none());
        assert!(state.is_loading_collection);

        // Current Album B response arrives and applies.
        let loaded_b = make_collection_detail(
            MusicProvider::YouTubeMusic,
            "MPREb_album_b",
            "Album B Full",
            BrowseKind::Album,
        );
        let _ = state.bg_tx.send(BgEvent::CollectionLoaded {
            seq: seq_b,
            epoch,
            provider: MusicProvider::YouTubeMusic,
            browse_id: "MPREb_album_b".to_string(),
            result: Ok(loaded_b),
        });
        state.poll(&mut tx);
        assert!(!state.is_loading_collection);
        assert_eq!(
            state.collection.as_ref().map(|c| c.title.as_str()),
            Some("Album B Full")
        );

        // Hitting Back to Album A finds the full cached page instantly (0 ms)!
        state.navigate_back();
        assert!(!state.is_loading_collection);
        assert_eq!(
            state.collection.as_ref().map(|c| c.title.as_str()),
            Some("Album A Full")
        );
    }

    #[test]
    fn artist_name_parsing_and_resolution_helpers_work() {
        assert_eq!(primary_artist_name("Daft Punk"), "Daft Punk");
        assert_eq!(
            primary_artist_name("Daft Punk, Pharrell Williams"),
            "Daft Punk"
        );
        assert_eq!(
            primary_artist_name("Daft Punk feat. Julian Casablancas"),
            "Daft Punk"
        );
        assert_eq!(primary_artist_name("Nujabes FT. Cise Starr"), "Nujabes");
        assert_eq!(
            primary_artist_name("KAYTRANADA featuring Kali Uchis"),
            "KAYTRANADA"
        );
        assert_eq!(
            primary_artist_name("Simon & Garfunkel"),
            "Simon & Garfunkel"
        );

        assert_eq!(
            extract_artist_from_browse_subtitle("Album · Daft Punk").as_deref(),
            Some("Daft Punk")
        );
        assert_eq!(
            extract_artist_from_browse_subtitle("2013 · Live Album · Daft Punk").as_deref(),
            Some("Daft Punk")
        );
        assert_eq!(extract_artist_from_browse_subtitle("2013 · Album"), None);

        let results = SearchResults {
            query: "Daft Punk".to_string(),
            filter: SearchFilter::Artists,
            top_result: None,
            songs: Vec::new(),
            albums: Vec::new(),
            artists: vec![
                BrowseSummary {
                    provider: MusicProvider::YouTubeMusic,
                    browse_id: "UC_tribute".to_string(),
                    title: "Daft Punk Tribute".to_string(),
                    subtitle: "Artist".to_string(),
                    kind: BrowseKind::Artist,
                    thumbnail_url: None,
                    playlist_id: None,
                    artist_browse_id: None,
                    artist_name: None,
                },
                BrowseSummary {
                    provider: MusicProvider::YouTubeMusic,
                    browse_id: "UC_real".to_string(),
                    title: "Daft Punk".to_string(),
                    subtitle: "Artist".to_string(),
                    kind: BrowseKind::Artist,
                    thumbnail_url: None,
                    playlist_id: None,
                    artist_browse_id: None,
                    artist_name: None,
                },
            ],
            playlists: Vec::new(),
        };
        let picked = pick_resolved_browse_target(&results, BrowseKind::Artist, "daft punk")
            .expect("exact artist match");
        assert_eq!(picked.browse_id, "UC_real");

        let mut demo_state = test_state();
        demo_state.load_demo_artist();
        assert_eq!(demo_state.active_tab, NavTab::Collection);
        assert!(demo_state.can_navigate_back());
        let detail = demo_state.collection.as_ref().expect("demo artist");
        assert_eq!(detail.kind, BrowseKind::Artist);
        assert_eq!(detail.title, "Daft Punk");
        assert_eq!(detail.tracks.len(), 7);
        assert_eq!(detail.albums.len(), 6);
        assert!(demo_state.current_track().is_some());
    }

    #[test]
    fn queue_toggle_round_trip_preserves_nav_history() {
        let mut state = test_state();
        state.load_demo_home();
        assert_eq!(state.active_tab, NavTab::Home);

        // Home -> Artist
        state.open_collection_for(
            MusicProvider::YouTubeMusic,
            "UC_demo_daft_punk".to_string(),
            BrowseKind::Artist,
        );
        assert_eq!(state.active_tab, NavTab::Collection);
        assert_eq!(
            state.active_collection_id.as_deref(),
            Some("UC_demo_daft_punk")
        );

        // Artist -> Album
        state.open_collection_for(
            MusicProvider::YouTubeMusic,
            "MPREb_demo_ram".to_string(),
            BrowseKind::Album,
        );
        assert_eq!(state.active_tab, NavTab::Collection);
        assert_eq!(state.active_collection_id.as_deref(), Some("MPREb_demo_ram"));
        assert_eq!(state.nav_history.len(), 2);

        // Toggle Queue ON -> pushes Album snapshot and switches to Queue
        state.toggle_queue_tab();
        assert_eq!(state.active_tab, NavTab::Queue);
        assert_eq!(state.nav_history.len(), 3);

        // Toggle Queue OFF -> returns to Album
        state.toggle_queue_tab();
        assert_eq!(state.active_tab, NavTab::Collection);
        assert_eq!(state.active_collection_id.as_deref(), Some("MPREb_demo_ram"));
        assert_eq!(state.active_collection_kind, Some(BrowseKind::Album));
        assert_eq!(state.nav_history.len(), 2);

        // Navigate back -> Artist
        state.navigate_back();
        assert_eq!(state.active_tab, NavTab::Collection);
        assert_eq!(
            state.active_collection_id.as_deref(),
            Some("UC_demo_daft_punk")
        );
        assert_eq!(state.active_collection_kind, Some(BrowseKind::Artist));

        // Selecting Queue via select_tab also pushes Artist onto nav_history
        state.select_tab(NavTab::Queue);
        assert_eq!(state.active_tab, NavTab::Queue);
        state.navigate_back();
        assert_eq!(state.active_tab, NavTab::Collection);
        assert_eq!(
            state.active_collection_id.as_deref(),
            Some("UC_demo_daft_punk")
        );

        // Navigate back -> Home
        state.navigate_back();
        assert_eq!(state.active_tab, NavTab::Home);
        assert!(state.nav_history.is_empty());
    }

    #[test]
    fn stale_epoch_collection_loaded_is_ignored_and_not_cached_after_sign_out() {
        let mut state = test_state();
        state.is_demo_scene = false;
        let mut tx = Tx::default();

        // YouTube Music: open collection, then sign out before response arrives.
        state.auth = Some(AuthCredentials {
            cookie: "SAPISID=secret".to_string(),
            account_label: Some("Alex".to_string()),
            auth_user: Some("0".to_string()),
        });
        state.open_collection_for(
            MusicProvider::YouTubeMusic,
            "VLPL_private_ytm".to_string(),
            BrowseKind::Playlist,
        );
        let ytm_seq = state.collection_seq;
        let ytm_epoch = state.provider_epoch(MusicProvider::YouTubeMusic);
        assert!(state.is_loading_collection);

        state.is_demo_scene = true;
        state.sign_out();
        state.is_demo_scene = false;
        assert_eq!(state.active_tab, NavTab::Home);
        assert!(state.collection.is_none());
        assert!(state.active_collection_provider.is_none());
        assert!(!state.is_loading_collection);
        assert_ne!(state.collection_seq, ytm_seq);
        assert_ne!(state.provider_epoch(MusicProvider::YouTubeMusic), ytm_epoch);

        let private_ytm = make_collection_detail(
            MusicProvider::YouTubeMusic,
            "VLPL_private_ytm",
            "Private YTM Playlist",
            BrowseKind::Playlist,
        );
        let _ = state.bg_tx.send(BgEvent::CollectionLoaded {
            seq: ytm_seq,
            epoch: ytm_epoch,
            provider: MusicProvider::YouTubeMusic,
            browse_id: "VLPL_private_ytm".to_string(),
            result: Ok(private_ytm),
        });
        state.poll(&mut tx);
        assert!(state.collection.is_none());
        assert!(
            state
                .get_cached_collection(
                    MusicProvider::YouTubeMusic,
                    "VLPL_private_ytm",
                    BrowseKind::Playlist
                )
                .is_none()
        );

        // Spotify: stale epoch response after sign_out_spotify is ignored and never cached.
        state.spotify_authenticated = true;
        state.open_collection_for(
            MusicProvider::Spotify,
            "spotify:playlist:privateSp1".to_string(),
            BrowseKind::Playlist,
        );
        let sp_seq = state.collection_seq;
        let sp_epoch = state.provider_epoch(MusicProvider::Spotify);
        state.is_demo_scene = true;
        state.sign_out_spotify();
        state.is_demo_scene = false;
        let private_sp = make_collection_detail(
            MusicProvider::Spotify,
            "spotify:playlist:privateSp1",
            "Private Spotify Playlist",
            BrowseKind::Playlist,
        );
        let _ = state.bg_tx.send(BgEvent::CollectionLoaded {
            seq: sp_seq,
            epoch: sp_epoch,
            provider: MusicProvider::Spotify,
            browse_id: "spotify:playlist:privateSp1".to_string(),
            result: Ok(private_sp.clone()),
        });
        state.poll(&mut tx);
        assert!(state.collection.is_none());
        assert!(
            state
                .get_cached_collection(
                    MusicProvider::Spotify,
                    "spotify:playlist:privateSp1",
                    BrowseKind::Playlist
                )
                .is_none()
        );

        // Even if a Spotify entry existed in cache while signed out, open_collection_for refuses to serve it.
        state.store_cached_collection(&private_sp);
        state.open_collection_for(
            MusicProvider::Spotify,
            "spotify:playlist:privateSp1".to_string(),
            BrowseKind::Playlist,
        );
        assert!(state.collection.is_none());
        assert!(!state.is_loading_collection);
    }

    #[test]
    fn has_resolvable_artist_for_browse_handles_id_name_and_subtitle() {
        let base = BrowseSummary {
            provider: MusicProvider::YouTubeMusic,
            browse_id: "MPREb_test".to_string(),
            title: "Test Album".to_string(),
            subtitle: "2013 · Album · 1,234 songs · 43 minutes".to_string(),
            kind: BrowseKind::Album,
            thumbnail_url: None,
            playlist_id: None,
            artist_browse_id: Some("   ".to_string()),
            artist_name: None,
        };
        assert!(!AppState::has_resolvable_artist_for_browse(&base));

        // Non-empty artist_browse_id resolves even with empty name and metadata-only subtitle.
        let mut with_id = base.clone();
        with_id.artist_browse_id = Some("UC_artist_1".to_string());
        assert!(AppState::has_resolvable_artist_for_browse(&with_id));

        // Explicit artist_name resolves when browse ID is blank.
        let mut with_name = base.clone();
        with_name.artist_name = Some("Daft Punk".to_string());
        assert!(AppState::has_resolvable_artist_for_browse(&with_name));

        // Subtitle fallback resolves artist name while ignoring counts, views, plays, audience, subscribers, and durations.
        let mut with_subtitle = base.clone();
        with_subtitle.subtitle = "2013 · 1,234 songs · 28.4M monthly audience · 1.2M views · 500K plays · 7.2M monthly listeners · 1.5M subscribers · 3:45 · 43 minutes · 1 hour · Daft Punk".to_string();
        assert!(AppState::has_resolvable_artist_for_browse(&with_subtitle));
        assert_eq!(
            extract_artist_from_browse_subtitle(&with_subtitle.subtitle).as_deref(),
            Some("Daft Punk")
        );

        let mut metadata_only = base;
        metadata_only.subtitle = "2013 · 1,234 songs · 28.4M monthly audience · 1.2M views · 500K plays · 7.2M monthly listeners · 1.5M subscribers · 3:45 · 43 minutes · 1 hour".to_string();
        assert!(!AppState::has_resolvable_artist_for_browse(&metadata_only));
    }

    #[test]
    fn primary_artist_name_handles_parenthesized_and_bare_feat_credits() {
        assert_eq!(
            primary_artist_name("Daft Punk (feat. Pharrell Williams)"),
            "Daft Punk"
        );
        assert_eq!(
            primary_artist_name("Daft Punk (ft. Pharrell Williams)"),
            "Daft Punk"
        );
        assert_eq!(
            primary_artist_name("Daft Punk [feat. Julian Casablancas]"),
            "Daft Punk"
        );
        assert_eq!(
            primary_artist_name("Daft Punk [FT. Julian Casablancas]"),
            "Daft Punk"
        );
        assert_eq!(
            primary_artist_name("Daft Punk feat Pharrell Williams"),
            "Daft Punk"
        );
        assert_eq!(
            primary_artist_name("Daft Punk FT Pharrell Williams"),
            "Daft Punk"
        );
    }

    #[test]
    fn id_only_track_navigation_retry_and_empty_cache_back_work() {
        let mut state = test_state();
        state.is_demo_scene = false;

        // ID-only artist and album navigation work when text fields are empty.
        let id_only_track = Track {
            provider: MusicProvider::YouTubeMusic,
            video_id: "vid-1".to_string(),
            title: "Track".to_string(),
            artist: String::new(),
            artist_browse_id: Some("UC_only_artist".to_string()),
            album: None,
            album_browse_id: Some("MPREb_only_album".to_string()),
            duration_text: None,
            duration_secs: None,
            thumbnail_url: None,
            playlist_id: None,
            set_video_id: None,
            is_liked: false,
        };
        state.open_artist_for_track(&id_only_track);
        assert_eq!(state.active_tab, NavTab::Collection);
        assert_eq!(state.active_collection_id.as_deref(), Some("UC_only_artist"));
        assert_eq!(state.active_collection_kind, Some(BrowseKind::Artist));
        assert!(state.collection.is_none());
        assert!(state.is_loading_collection);

        // Retry normal browse ID does not push duplicate nav_history entry.
        let history_len = state.nav_history.len();
        state.collection_error = Some("network error".to_string());
        state.is_loading_collection = false;
        state.retry_active_collection();
        assert_eq!(state.nav_history.len(), history_len);
        assert!(state.collection_error.is_none());
        assert!(state.is_loading_collection);

        // Cache an empty collection for UC_only_artist, navigate to album, then back:
        // empty cached collection is served immediately without re-fetching.
        state.store_cached_collection(&CollectionDetail {
            provider: MusicProvider::YouTubeMusic,
            browse_id: "UC_only_artist".to_string(),
            title: "Empty Artist".to_string(),
            subtitle: String::new(),
            kind: BrowseKind::Artist,
            thumbnail_url: None,
            artist_browse_id: Some("UC_only_artist".to_string()),
            artist_name: Some("Empty Artist".to_string()),
            tracks: Vec::new(),
            albums: Vec::new(),
            more_tracks_browse_id: None,
        });

        state.open_album_for_track(&id_only_track);
        assert_eq!(
            state.active_collection_id.as_deref(),
            Some("MPREb_only_album")
        );
        assert_eq!(state.active_collection_kind, Some(BrowseKind::Album));

        state.navigate_back();
        assert_eq!(state.active_collection_id.as_deref(), Some("UC_only_artist"));
        assert!(!state.is_loading_collection);
        assert_eq!(
            state.collection.as_ref().map(|c| c.title.as_str()),
            Some("Empty Artist")
        );

        // Resolving fallback guards double-click and retries without duplicating nav_history.
        let no_id_track = Track {
            artist: "Parcels".to_string(),
            artist_browse_id: None,
            ..id_only_track
        };
        let before_resolve = state.nav_history.len();
        state.open_artist_for_track(&no_id_track);
        assert_eq!(state.nav_history.len(), before_resolve + 1);
        assert_eq!(
            state.active_collection_id.as_deref(),
            Some("resolving:Parcels")
        );
        // Double-click while loading is ignored.
        state.open_artist_for_track(&no_id_track);
        assert_eq!(state.nav_history.len(), before_resolve + 1);

        // Retry resolving fallback does not push duplicate nav_history.
        state.collection_error = Some("search failed".to_string());
        state.is_loading_collection = false;
        state.retry_active_collection();
        assert_eq!(state.nav_history.len(), before_resolve + 1);
        assert!(state.collection_error.is_none());
        assert!(state.is_loading_collection);
    }

    fn make_playlist_summary(
        provider: MusicProvider,
        browse_id: &str,
        title: &str,
        subtitle: &str,
    ) -> BrowseSummary {
        BrowseSummary {
            provider,
            browse_id: browse_id.to_string(),
            title: title.to_string(),
            subtitle: subtitle.to_string(),
            kind: BrowseKind::Playlist,
            thumbnail_url: None,
            playlist_id: None,
            artist_browse_id: None,
            artist_name: None,
        }
    }

    #[test]
    fn playlist_modals_open_close_and_transition_preserves_seed_track_and_provider() {
        let mut state = test_state();
        let mut tx = Tx::default();
        let sp_track = make_track_for(MusicProvider::Spotify, "sp-track-1", "Midnight City");

        state.open_add_to_playlist_modal(sp_track.clone(), &mut tx);
        assert!(state.create_playlist_modal.is_none());
        let add_modal = state
            .add_to_playlist_modal
            .as_ref()
            .expect("add modal should open");
        assert_eq!(add_modal.track, sp_track);
        assert!(state.add_to_playlist_filter_input.text.is_empty());
        assert!(add_modal.submitting_playlist_id.is_none());
        assert!(add_modal.error.is_none());

        state.add_to_playlist_filter_input = TextEdit::new("night");
        state.transition_add_to_create_playlist(&mut tx);
        assert!(state.add_to_playlist_modal.is_none());
        assert!(state.add_to_playlist_filter_input.text.is_empty());
        let create_modal = state
            .create_playlist_modal
            .as_ref()
            .expect("create modal should open");
        assert_eq!(create_modal.seed_track.as_ref(), Some(&sp_track));
        assert_eq!(create_modal.provider, MusicProvider::Spotify);
        assert_eq!(create_modal.privacy, PlaylistPrivacy::Private);
        assert!(!create_modal.is_submitting);
        assert!(state.create_playlist_title_input.text.is_empty());
        assert!(state.create_playlist_description_input.text.is_empty());

        // Switching to YTM allows Unlisted, switching back to Spotify normalizes Unlisted -> Private.
        state.set_create_playlist_provider(MusicProvider::YouTubeMusic);
        state.set_create_playlist_privacy(PlaylistPrivacy::Unlisted);
        assert_eq!(
            state.create_playlist_modal.as_ref().map(|m| m.privacy),
            Some(PlaylistPrivacy::Unlisted)
        );
        state.set_create_playlist_provider(MusicProvider::Spotify);
        assert_eq!(
            state.create_playlist_modal.as_ref().map(|m| m.privacy),
            Some(PlaylistPrivacy::Private)
        );

        state.create_playlist_title_input = TextEdit::new("Draft Title");
        state.create_playlist_description_input = TextEdit::new("Draft Desc");
        state.close_create_playlist_modal();
        assert!(state.create_playlist_modal.is_none());
        assert!(state.create_playlist_title_input.text.is_empty());
        assert!(state.create_playlist_description_input.text.is_empty());

        state.open_add_to_playlist_modal(sp_track, &mut tx);
        state.add_to_playlist_filter_input = TextEdit::new("ambient");
        state.close_add_to_playlist_modal();
        assert!(state.add_to_playlist_modal.is_none());
        assert!(state.add_to_playlist_filter_input.text.is_empty());
    }

    #[test]
    fn default_playlist_provider_prefers_ytm_then_spotify_then_active_provider() {
        let mut state = test_state();
        state.active_provider = MusicProvider::Spotify;
        state.auth = None;
        state.spotify_authenticated = false;
        assert_eq!(state.default_playlist_provider(), MusicProvider::Spotify);

        state.active_provider = MusicProvider::YouTubeMusic;
        state.spotify_authenticated = true;
        assert_eq!(state.default_playlist_provider(), MusicProvider::Spotify);

        state.auth = Some(AuthCredentials {
            cookie: "SAPISID=test".to_string(),
            account_label: Some("User".to_string()),
            auth_user: None,
        });
        assert_eq!(
            state.default_playlist_provider(),
            MusicProvider::YouTubeMusic
        );
    }

    #[test]
    fn compatible_playlists_for_track_filters_provider_query_and_liked_songs() {
        let mut state = test_state();
        state.ytm_cache.library.playlists = vec![
            make_playlist_summary(
                MusicProvider::YouTubeMusic,
                "VLLM",
                "Liked Music",
                "Auto playlist",
            ),
            make_playlist_summary(
                MusicProvider::YouTubeMusic,
                "LM",
                "Liked Songs",
                "Auto playlist",
            ),
            make_playlist_summary(
                MusicProvider::YouTubeMusic,
                "VLPL_night",
                "Late Night Synth",
                "Analog grooves · 12 songs",
            ),
            make_playlist_summary(
                MusicProvider::YouTubeMusic,
                "VLPL_chill",
                "Sunday Morning",
                "Chill acoustic · 20 songs",
            ),
        ];
        state.spotify_cache.library.playlists = vec![
            make_playlist_summary(
                MusicProvider::Spotify,
                "spotify:playlist:sp_drive",
                "Midnight Drive",
                "Spotify · 18 songs",
            ),
            make_playlist_summary(
                MusicProvider::Spotify,
                "spotify:playlist:sp_focus",
                "Deep Focus",
                "Ambient synth · 40 songs",
            ),
        ];

        let ytm_track = make_track_for(MusicProvider::YouTubeMusic, "yt1", "Song");
        let sp_track = make_track_for(MusicProvider::Spotify, "sp1", "Song");

        let ytm_all = state.compatible_playlists_for_track(&ytm_track, "");
        let ytm_ids: Vec<&str> = ytm_all.iter().map(|p| p.browse_id.as_str()).collect();
        assert_eq!(ytm_ids, vec!["VLPL_night", "VLPL_chill"]);

        let ytm_title_match = state.compatible_playlists_for_track(&ytm_track, "SYNTH");
        assert_eq!(ytm_title_match.len(), 1);
        assert_eq!(ytm_title_match[0].browse_id, "VLPL_night");

        let ytm_subtitle_match = state.compatible_playlists_for_track(&ytm_track, "acoustic");
        assert_eq!(ytm_subtitle_match.len(), 1);
        assert_eq!(ytm_subtitle_match[0].browse_id, "VLPL_chill");

        let sp_all = state.compatible_playlists_for_track(&sp_track, "");
        let sp_ids: Vec<&str> = sp_all.iter().map(|p| p.browse_id.as_str()).collect();
        assert_eq!(
            sp_ids,
            vec!["spotify:playlist:sp_drive", "spotify:playlist:sp_focus"]
        );

        let sp_filtered = state.compatible_playlists_for_track(&sp_track, "ambient");
        assert_eq!(sp_filtered.len(), 1);
        assert_eq!(sp_filtered[0].browse_id, "spotify:playlist:sp_focus");
    }

    #[test]
    fn is_editable_playlist_matches_normalized_ids_and_rejects_liked_and_non_library() {
        let mut state = test_state();
        state.ytm_cache.library.playlists = vec![
            make_playlist_summary(
                MusicProvider::YouTubeMusic,
                "VLLM",
                "Liked Music",
                "YouTube Music",
            ),
            make_playlist_summary(
                MusicProvider::YouTubeMusic,
                "VLPL_user_123",
                "My Mix",
                "YouTube Music",
            ),
        ];
        state.spotify_cache.library.playlists = vec![make_playlist_summary(
            MusicProvider::Spotify,
            "spotify:playlist:37i9dQZF1DXabc",
            "My Spotify Mix",
            "Spotify",
        )];

        assert!(state.is_editable_playlist(MusicProvider::YouTubeMusic, "VLPL_user_123"));
        assert!(state.is_editable_playlist(MusicProvider::YouTubeMusic, "PL_user_123"));
        assert!(!state.is_editable_playlist(MusicProvider::YouTubeMusic, "VLLM"));
        assert!(!state.is_editable_playlist(MusicProvider::YouTubeMusic, "LM"));
        assert!(!state.is_editable_playlist(MusicProvider::YouTubeMusic, "VLPL_other"));

        assert!(state.is_editable_playlist(
            MusicProvider::Spotify,
            "spotify:playlist:37i9dQZF1DXabc"
        ));
        assert!(state.is_editable_playlist(MusicProvider::Spotify, "37i9dQZF1DXabc"));
        assert!(!state.is_editable_playlist(MusicProvider::Spotify, "spotify:playlist:unknown"));
    }

    #[test]
    fn external_playlist_created_deduplicates_front_and_invalidates_normalized_cache() {
        let mut state = test_state();
        state.auth = Some(AuthCredentials {
            cookie: "SAPISID=test".to_string(),
            account_label: Some("User".to_string()),
            auth_user: None,
        });
        let epoch = state.auth_epoch();
        state.ytm_cache.library.playlists = vec![
            make_playlist_summary(
                MusicProvider::YouTubeMusic,
                "VLPL_existing",
                "Existing",
                "5 songs",
            ),
            make_playlist_summary(
                MusicProvider::YouTubeMusic,
                "PL_new_42",
                "Old Title",
                "0 songs",
            ),
        ];
        state.rebuild_pooled_library();

        // Populate cache with VLPL_new_42 and another unrelated playlist.
        state.store_cached_collection(&CollectionDetail {
            provider: MusicProvider::YouTubeMusic,
            browse_id: "VLPL_new_42".to_string(),
            title: "Old Title".to_string(),
            subtitle: String::new(),
            kind: BrowseKind::Playlist,
            thumbnail_url: None,
            artist_browse_id: None,
            artist_name: None,
            tracks: Vec::new(),
            albums: Vec::new(),
            more_tracks_browse_id: None,
        });
        state.store_cached_collection(&CollectionDetail {
            provider: MusicProvider::YouTubeMusic,
            browse_id: "VLPL_keep".to_string(),
            title: "Keep Me".to_string(),
            subtitle: String::new(),
            kind: BrowseKind::Playlist,
            thumbnail_url: None,
            artist_browse_id: None,
            artist_name: None,
            tracks: Vec::new(),
            albums: Vec::new(),
            more_tracks_browse_id: None,
        });

        // Apply with normalized PL_new_42 -> should insert at front, dedupe old entry, and invalidate VLPL_new_42 cache.
        state.apply_external_playlist_created(
            MusicProvider::YouTubeMusic,
            epoch,
            make_playlist_summary(
                MusicProvider::YouTubeMusic,
                "VLPL_new_42",
                "Fresh Playlist",
                "1 song",
            ),
        );

        let ids: Vec<&str> = state
            .ytm_cache
            .library
            .playlists
            .iter()
            .map(|p| p.browse_id.as_str())
            .collect();
        assert_eq!(ids, vec!["VLPL_new_42", "VLPL_existing"]);
        assert_eq!(state.ytm_cache.library.playlists[0].title, "Fresh Playlist");
        assert_eq!(state.library.playlists[0].browse_id, "VLPL_new_42");
        assert!(
            state
                .get_cached_collection(
                    MusicProvider::YouTubeMusic,
                    "VLPL_new_42",
                    BrowseKind::Playlist
                )
                .is_none()
        );
        assert!(
            state
                .get_cached_collection(
                    MusicProvider::YouTubeMusic,
                    "VLPL_keep",
                    BrowseKind::Playlist
                )
                .is_some()
        );

        // Explicitly verify invalidating with unprefixed PL_keep evicts VLPL_keep.
        state.invalidate_collection_cache_entry(MusicProvider::YouTubeMusic, "PL_keep");
        assert!(
            state
                .get_cached_collection(
                    MusicProvider::YouTubeMusic,
                    "VLPL_keep",
                    BrowseKind::Playlist
                )
                .is_none()
        );
    }

    #[test]
    fn demo_playlist_modal_scenes_configure_expected_state() {
        let mut state = test_state();

        state.open_create_playlist_modal_demo();
        assert_eq!(state.active_tab, NavTab::Playlists);
        assert!(state.has_multiple_connected_providers());
        assert!(state.has_loaded_library_for(MusicProvider::YouTubeMusic));
        assert!(state.has_loaded_library_for(MusicProvider::Spotify));
        let create_modal = state
            .create_playlist_modal
            .as_ref()
            .expect("demo create modal should be open");
        assert_eq!(state.create_playlist_title_input.text, "Late Night Synth");
        assert_eq!(
            state.create_playlist_description_input.text,
            "Driving beats and analog grooves"
        );
        assert_eq!(create_modal.privacy, PlaylistPrivacy::Private);
        assert_eq!(create_modal.provider, MusicProvider::YouTubeMusic);
        assert!(create_modal.seed_track.is_none());

        state.open_add_to_playlist_modal_demo();
        assert!(state.create_playlist_modal.is_none());
        assert!(state.create_playlist_title_input.text.is_empty());
        assert!(state.create_playlist_description_input.text.is_empty());
        let add_modal = state
            .add_to_playlist_modal
            .as_ref()
            .expect("demo add modal should be open");
        assert!(add_modal.track.title.contains("Instant Crush"));
        assert_eq!(add_modal.track.provider, MusicProvider::YouTubeMusic);
        assert!(state.add_to_playlist_filter_input.text.is_empty());
        assert!(
            !state
                .compatible_playlists_for_track(&add_modal.track, "")
                .is_empty()
        );
    }

    #[test]
    fn poll_handles_playlist_bg_events_and_rolls_back_failed_removal() {
        let mut state = test_state();
        state.is_demo_scene = false;
        state.auth = Some(AuthCredentials {
            cookie: "SAPISID=test".to_string(),
            account_label: Some("User".to_string()),
            auth_user: None,
        });
        let epoch = state.auth_epoch();
        let mut tx = Tx::default();

        let seed = make_track_for(MusicProvider::YouTubeMusic, "yt-seed", "Seed Track");
        state.open_create_playlist_modal(Some(seed.clone()), &mut tx);
        state.create_playlist_title_input = TextEdit::new("Evening Mix");
        state.submit_create_playlist(&mut tx);
        let seq = state.playlist_op_seq;
        assert!(
            state
                .create_playlist_modal
                .as_ref()
                .is_some_and(|m| m.is_submitting)
        );

        let created = make_playlist_summary(
            MusicProvider::YouTubeMusic,
            "VLPL_evening",
            "Evening Mix",
            "1 song",
        );
        state
            .bg_tx
            .send(BgEvent::PlaylistCreated {
                seq,
                provider: MusicProvider::YouTubeMusic,
                epoch,
                seed_track: Some(seed.clone()),
                open_after: false,
                result: Ok(created.clone()),
            })
            .expect("send PlaylistCreated");
        assert!(state.poll(&mut tx));
        assert!(state.create_playlist_modal.is_none());
        assert!(state.create_playlist_title_input.text.is_empty());
        assert_eq!(state.ytm_cache.library.playlists[0].browse_id, "VLPL_evening");

        // Add track flow closes modal when seq matches.
        state.open_add_to_playlist_modal(seed.clone(), &mut tx);
        state.add_to_playlist_filter_input = TextEdit::new("evening");
        state.add_track_to_playlist(created.clone(), seed.clone(), &mut tx);
        let add_seq = state.playlist_op_seq;
        assert_eq!(
            state
                .add_to_playlist_modal
                .as_ref()
                .and_then(|m| m.submitting_playlist_id.as_deref()),
            Some("VLPL_evening")
        );
        state
            .bg_tx
            .send(BgEvent::PlaylistTracksAdded {
                seq: add_seq,
                provider: MusicProvider::YouTubeMusic,
                epoch,
                playlist_browse_id: "VLPL_evening".to_string(),
                playlist_title: "Evening Mix".to_string(),
                track_title: "Seed Track".to_string(),
                result: Ok(1),
            })
            .expect("send PlaylistTracksAdded");
        assert!(state.poll(&mut tx));
        assert!(state.add_to_playlist_modal.is_none());
        assert!(state.add_to_playlist_filter_input.text.is_empty());

        // Failed track removal rolls back optimistic removal on active playlist when seq matches.
        let detail = CollectionDetail {
            provider: MusicProvider::YouTubeMusic,
            browse_id: "VLPL_evening".to_string(),
            title: "Evening Mix".to_string(),
            subtitle: "1 song".to_string(),
            kind: BrowseKind::Playlist,
            thumbnail_url: None,
            artist_browse_id: None,
            artist_name: None,
            tracks: vec![seed.clone()],
            albums: Vec::new(),
            more_tracks_browse_id: None,
        };
        state.apply_external_collection(detail.clone(), false, 0);
        state.remove_track_from_playlist("VLPL_evening".to_string(), seed, &mut tx);
        let remove_seq = state.playlist_op_seq;
        assert!(
            state
                .collection
                .as_ref()
                .is_some_and(|c| c.tracks.is_empty())
        );

        state
            .bg_tx
            .send(BgEvent::PlaylistTrackRemoved {
                seq: remove_seq,
                provider: MusicProvider::YouTubeMusic,
                epoch,
                playlist_browse_id: "VLPL_evening".to_string(),
                track_title: "Seed Track".to_string(),
                previous_detail: Some(detail),
                result: Err("server rejected removal".to_string()),
            })
            .expect("send PlaylistTrackRemoved");
        assert!(state.poll(&mut tx));
        assert_eq!(
            state.collection.as_ref().map(|c| c.tracks.len()),
            Some(1)
        );
    }

    #[test]
    fn playlist_op_seq_guards_stale_create_add_and_remove_events() {
        let mut state = test_state();
        state.is_demo_scene = false;
        state.auth = Some(AuthCredentials {
            cookie: "SAPISID=test".to_string(),
            account_label: Some("User".to_string()),
            auth_user: None,
        });
        state.spotify_authenticated = true;
        let ytm_epoch = state.auth_epoch();
        let sp_epoch = state.spotify_auth_epoch();
        let mut tx = Tx::default();

        // 1. Stale PlaylistCreated with open_after=true must not navigate after modal was closed.
        state.open_create_playlist_modal(None, &mut tx);
        state.create_playlist_title_input = TextEdit::new("Ghost Mix");
        state.submit_create_playlist(&mut tx);
        let stale_create_seq = state.playlist_op_seq;
        state.close_create_playlist_modal();
        assert_ne!(state.playlist_op_seq, stale_create_seq);

        let created = make_playlist_summary(
            MusicProvider::YouTubeMusic,
            "VLPL_ghost",
            "Ghost Mix",
            "0 songs",
        );
        state
            .bg_tx
            .send(BgEvent::PlaylistCreated {
                seq: stale_create_seq,
                provider: MusicProvider::YouTubeMusic,
                epoch: ytm_epoch,
                seed_track: None,
                open_after: true,
                result: Ok(created.clone()),
            })
            .expect("send stale PlaylistCreated");
        assert!(state.poll(&mut tx));
        assert_eq!(state.active_tab, NavTab::Home);
        assert_eq!(state.ytm_cache.library.playlists[0].browse_id, "VLPL_ghost");

        // 2. Stale PlaylistTracksAdded Ok/Err must not close or mutate a newly opened modal.
        let t1 = make_track_for(MusicProvider::YouTubeMusic, "yt-1", "Track 1");
        let t2 = make_track_for(MusicProvider::YouTubeMusic, "yt-2", "Track 2");
        state.open_add_to_playlist_modal(t1.clone(), &mut tx);
        state.add_track_to_playlist(created.clone(), t1.clone(), &mut tx);
        let stale_add_seq = state.playlist_op_seq;
        state.close_add_to_playlist_modal();
        state.open_add_to_playlist_modal(t2.clone(), &mut tx);

        state
            .bg_tx
            .send(BgEvent::PlaylistTracksAdded {
                seq: stale_add_seq,
                provider: MusicProvider::YouTubeMusic,
                epoch: ytm_epoch,
                playlist_browse_id: "VLPL_ghost".to_string(),
                playlist_title: "Ghost Mix".to_string(),
                track_title: "Track 1".to_string(),
                result: Ok(1),
            })
            .expect("send stale Ok PlaylistTracksAdded");
        assert!(state.poll(&mut tx));
        assert_eq!(
            state
                .add_to_playlist_modal
                .as_ref()
                .map(|m| m.track.video_id.as_str()),
            Some("yt-2")
        );

        state
            .bg_tx
            .send(BgEvent::PlaylistTracksAdded {
                seq: stale_add_seq,
                provider: MusicProvider::YouTubeMusic,
                epoch: ytm_epoch,
                playlist_browse_id: "VLPL_ghost".to_string(),
                playlist_title: "Ghost Mix".to_string(),
                track_title: "Track 1".to_string(),
                result: Err("stale network error".to_string()),
            })
            .expect("send stale Err PlaylistTracksAdded");
        assert!(state.poll(&mut tx));
        let new_modal = state
            .add_to_playlist_modal
            .as_ref()
            .expect("new modal stays open");
        assert!(new_modal.error.is_none());

        // 3. Stale PlaylistTrackRemoved Err re-fetches instead of clobbering active collection.
        let detail = CollectionDetail {
            provider: MusicProvider::YouTubeMusic,
            browse_id: "VLPL_ghost".to_string(),
            title: "Ghost Mix".to_string(),
            subtitle: "2 songs".to_string(),
            kind: BrowseKind::Playlist,
            thumbnail_url: None,
            artist_browse_id: None,
            artist_name: None,
            tracks: vec![t1.clone(), t2.clone()],
            albums: Vec::new(),
            more_tracks_browse_id: None,
        };
        state.apply_external_collection(detail.clone(), false, 0);
        state.remove_track_from_playlist("VLPL_ghost".to_string(), t1.clone(), &mut tx);
        let first_remove_seq = state.playlist_op_seq;
        // Concurrent second removal bumps playlist_op_seq.
        state.remove_track_from_playlist("VLPL_ghost".to_string(), t2.clone(), &mut tx);
        assert_ne!(state.playlist_op_seq, first_remove_seq);
        assert!(!state.is_loading_collection);

        state
            .bg_tx
            .send(BgEvent::PlaylistTrackRemoved {
                seq: first_remove_seq,
                provider: MusicProvider::YouTubeMusic,
                epoch: ytm_epoch,
                playlist_browse_id: "VLPL_ghost".to_string(),
                track_title: "Track 1".to_string(),
                previous_detail: Some(detail),
                result: Err("failed first removal".to_string()),
            })
            .expect("send stale Err PlaylistTrackRemoved");
        assert!(state.poll(&mut tx));
        // Must trigger re-fetch instead of restoring the stale 2-track snapshot.
        assert!(state.is_loading_collection);
        assert!(
            state
                .collection
                .as_ref()
                .is_some_and(|c| c.tracks.is_empty())
        );

        // 4. Spotify removal optimistically removes all duplicates and re-fetches on Ok.
        let sp_dup = make_track_for(MusicProvider::Spotify, "sp-dup", "Dup Song");
        let sp_other = make_track_for(MusicProvider::Spotify, "sp-keep", "Keep Song");
        let sp_detail = CollectionDetail {
            provider: MusicProvider::Spotify,
            browse_id: "spotify:playlist:sp_mix".to_string(),
            title: "Spotify Mix".to_string(),
            subtitle: "3 songs".to_string(),
            kind: BrowseKind::Playlist,
            thumbnail_url: None,
            artist_browse_id: None,
            artist_name: None,
            tracks: vec![sp_dup.clone(), sp_other.clone(), sp_dup.clone()],
            albums: Vec::new(),
            more_tracks_browse_id: None,
        };
        state.apply_external_collection(sp_detail, false, 0);
        state.remove_track_from_playlist(
            "spotify:playlist:sp_mix".to_string(),
            sp_dup.clone(),
            &mut tx,
        );
        let sp_remove_seq = state.playlist_op_seq;
        let remaining_ids: Vec<&str> = state
            .collection
            .as_ref()
            .expect("spotify detail")
            .tracks
            .iter()
            .map(|t| t.video_id.as_str())
            .collect();
        assert_eq!(remaining_ids, vec!["sp-keep"]);
        assert!(!state.is_loading_collection);

        state
            .bg_tx
            .send(BgEvent::PlaylistTrackRemoved {
                seq: sp_remove_seq,
                provider: MusicProvider::Spotify,
                epoch: sp_epoch,
                playlist_browse_id: "spotify:playlist:sp_mix".to_string(),
                track_title: "Dup Song".to_string(),
                previous_detail: None,
                result: Ok(2),
            })
            .expect("send Ok Spotify PlaylistTrackRemoved");
        assert!(state.poll(&mut tx));
        assert!(state.is_loading_collection);
    }

    #[test]
    fn library_loaded_flag_gates_fetches_resets_on_sign_out_and_external_create_reloads() {
        let mut state = test_state();
        state.is_demo_scene = false;
        state.auth = Some(AuthCredentials {
            cookie: "SAPISID=test".to_string(),
            account_label: Some("User".to_string()),
            auth_user: None,
        });
        let epoch = state.auth_epoch();
        let mut tx = Tx::default();

        assert!(!state.has_loaded_library_for(MusicProvider::YouTubeMusic));
        assert!(!state.is_loading_library_for(MusicProvider::YouTubeMusic));

        // Selecting Playlists triggers initial library load.
        state.select_tab(NavTab::Playlists);
        assert!(state.is_loading_library_for(MusicProvider::YouTubeMusic));

        // Empty LibraryLoaded marks library as loaded so subsequent tab/modal opens don't re-fetch.
        let lib_seq = state.ytm_cache.library_seq;
        state
            .bg_tx
            .send(BgEvent::LibraryLoaded {
                provider: MusicProvider::YouTubeMusic,
                epoch,
                seq: lib_seq,
                result: Ok(LibraryData::default()),
            })
            .expect("send empty LibraryLoaded");
        assert!(state.poll(&mut tx));
        assert!(state.has_loaded_library_for(MusicProvider::YouTubeMusic));
        assert!(!state.is_loading_library_for(MusicProvider::YouTubeMusic));

        state.select_tab(NavTab::Home);
        state.select_tab(NavTab::Playlists);
        assert!(!state.is_loading_library_for(MusicProvider::YouTubeMusic));

        let track = make_track_for(MusicProvider::YouTubeMusic, "yt-t", "Track");
        state.open_add_to_playlist_modal(track, &mut tx);
        assert!(!state.is_loading_library_for(MusicProvider::YouTubeMusic));

        // External playlist creation triggers library reload for that provider.
        state.apply_external_playlist_created(
            MusicProvider::YouTubeMusic,
            epoch,
            make_playlist_summary(
                MusicProvider::YouTubeMusic,
                "VLPL_ext",
                "External",
                "0 songs",
            ),
        );
        assert!(state.is_loading_library_for(MusicProvider::YouTubeMusic));

        // Sign out resets has_loaded_library_for and clears modal text inputs.
        state.is_demo_scene = true;
        state.create_playlist_title_input = TextEdit::new("Secret Draft");
        state.add_to_playlist_filter_input = TextEdit::new("Secret Filter");
        state.sign_out();
        assert!(!state.has_loaded_library_for(MusicProvider::YouTubeMusic));
        assert!(!state.is_loading_library_for(MusicProvider::YouTubeMusic));
        assert!(state.create_playlist_title_input.text.is_empty());
        assert!(state.add_to_playlist_filter_input.text.is_empty());
    }

    #[test]
    fn invalidate_collection_cache_entry_also_clears_matching_nav_history_snapshots() {
        let mut state = test_state();
        let pl_a = make_collection_detail(
            MusicProvider::YouTubeMusic,
            "VLPL_target",
            "Target Playlist",
            BrowseKind::Playlist,
        );
        let pl_b = make_collection_detail(
            MusicProvider::YouTubeMusic,
            "VLPL_other",
            "Other Playlist",
            BrowseKind::Playlist,
        );
        let sp_pl = make_collection_detail(
            MusicProvider::Spotify,
            "spotify:playlist:sp_target",
            "Spotify Playlist",
            BrowseKind::Playlist,
        );

        state.nav_history.push(NavSnapshot {
            tab: NavTab::Collection,
            collection_provider: Some(MusicProvider::YouTubeMusic),
            collection_id: Some("VLPL_target".to_string()),
            collection_kind: Some(BrowseKind::Playlist),
            collection: Some(pl_a),
        });
        state.nav_history.push(NavSnapshot {
            tab: NavTab::Collection,
            collection_provider: Some(MusicProvider::YouTubeMusic),
            collection_id: Some("VLPL_other".to_string()),
            collection_kind: Some(BrowseKind::Playlist),
            collection: Some(pl_b),
        });
        state.nav_history.push(NavSnapshot {
            tab: NavTab::Collection,
            collection_provider: Some(MusicProvider::Spotify),
            collection_id: Some("spotify:playlist:sp_target".to_string()),
            collection_kind: Some(BrowseKind::Playlist),
            collection: Some(sp_pl),
        });

        // Invalidate using normalized unprefixed YTM ID and raw Spotify ID.
        state.invalidate_collection_cache_entry(MusicProvider::YouTubeMusic, "PL_target");
        state.invalidate_collection_cache_entry(MusicProvider::Spotify, "sp_target");

        assert!(state.nav_history[0].collection.is_none());
        assert!(state.nav_history[1].collection.is_some());
        assert!(state.nav_history[2].collection.is_none());
    }

    fn make_liked_track(
        provider: MusicProvider,
        id: &str,
        title: &str,
        artist: &str,
        artist_browse_id: Option<&str>,
    ) -> Track {
        let mut t = make_track_for(provider, id, title);
        t.artist = artist.to_string();
        t.artist_browse_id = artist_browse_id.map(ToOwned::to_owned);
        t.is_liked = true;
        t
    }

    #[test]
    fn liked_songs_for_artist_splits_multi_artist_separators_and_parentheticals() {
        let mut state = test_state();
        state.library.liked_songs = vec![
            make_liked_track(
                MusicProvider::YouTubeMusic,
                "t1",
                "Get Lucky",
                "Daft Punk · Pharrell Williams",
                None,
            ),
            make_liked_track(
                MusicProvider::Spotify,
                "t2",
                "Lose Yourself to Dance",
                "Daft Punk, Pharrell Williams",
                None,
            ),
            make_liked_track(
                MusicProvider::YouTubeMusic,
                "t3",
                "Gust of Wind",
                "Pharrell Williams & Daft Punk",
                None,
            ),
            make_liked_track(
                MusicProvider::YouTubeMusic,
                "t4",
                "Starboy",
                "The Weeknd feat. Daft Punk",
                None,
            ),
            make_liked_track(
                MusicProvider::Spotify,
                "t5",
                "I Feel It Coming",
                "The Weeknd ft. Daft Punk",
                None,
            ),
            make_liked_track(
                MusicProvider::YouTubeMusic,
                "t6",
                "Overnight",
                "Parcels x Daft Punk",
                None,
            ),
            make_liked_track(
                MusicProvider::YouTubeMusic,
                "t7",
                "Instant Crush",
                "Daft Punk (feat. Julian Casablancas)",
                None,
            ),
            make_liked_track(
                MusicProvider::Spotify,
                "t8",
                "Remix Track",
                "Nile Rodgers [ft. Daft Punk]",
                None,
            ),
            make_liked_track(
                MusicProvider::YouTubeMusic,
                "t9",
                "Unrelated",
                "Tame Impala",
                None,
            ),
        ];

        let daft = state.liked_songs_for_artist(None, "Daft Punk");
        let ids: Vec<&str> = daft.iter().map(|t| t.video_id.as_str()).collect();
        assert_eq!(ids, vec!["t1", "t2", "t3", "t4", "t5", "t6", "t7", "t8"]);

        let julian = state.liked_songs_for_artist(None, "Julian Casablancas");
        assert_eq!(julian.len(), 1);
        assert_eq!(julian[0].video_id, "t7");
    }

    #[test]
    fn liked_songs_for_artist_handles_case_punctuation_unicode_and_browse_id() {
        let mut state = test_state();
        state.library.liked_songs = vec![
            make_liked_track(
                MusicProvider::YouTubeMusic,
                "dp-1",
                "Around the World",
                "daft   punk!",
                None,
            ),
            make_liked_track(
                MusicProvider::YouTubeMusic,
                "dp-2",
                "Hidden Alias",
                "Thomas & Guy-Man",
                Some("UC_daft_punk"),
            ),
            make_liked_track(
                MusicProvider::Spotify,
                "dp-3",
                "Veridis Quo",
                "Daft Punk",
                Some("spotify:artist:4tZwfgrHOc3mvqYlEYSvVi"),
            ),
            make_liked_track(
                MusicProvider::Spotify,
                "wrong-provider-collision",
                "Unrelated Track",
                "Someone Else",
                Some("UC_daft_punk"),
            ),
            make_liked_track(
                MusicProvider::Spotify,
                "bey-1",
                "Halo",
                "BEYONCÉ",
                None,
            ),
            make_liked_track(
                MusicProvider::Spotify,
                "lnx-1",
                "Montero",
                "Lil Nas X",
                None,
            ),
        ];

        // Provider-scoped browse_id matches same-provider alias, rejects colliding browse_id from
        // another provider, and still falls through to cross-provider normalized artist name match.
        let dp = state.liked_songs_for_artist(
            Some((MusicProvider::YouTubeMusic, "UC_daft_punk")),
            "Daft Punk",
        );
        let dp_ids: Vec<&str> = dp.iter().map(|t| t.video_id.as_str()).collect();
        assert_eq!(dp_ids, vec!["dp-1", "dp-2", "dp-3"]);

        let bey = state.liked_songs_for_artist(None, "Beyoncé");
        assert_eq!(bey.len(), 1);
        assert_eq!(bey[0].video_id, "bey-1");

        let bey_ascii = state.liked_songs_for_artist(None, "Beyonce");
        assert_eq!(bey_ascii.len(), 1);
        assert_eq!(bey_ascii[0].video_id, "bey-1");

        let lnx = state.liked_songs_for_artist(None, "Lil Nas X");
        assert_eq!(lnx.len(), 1);
        assert_eq!(lnx[0].video_id, "lnx-1");
    }

    #[test]
    fn liked_songs_for_artist_prevents_short_name_substring_false_positives() {
        let mut state = test_state();
        state.library.liked_songs = vec![
            make_liked_track(
                MusicProvider::YouTubeMusic,
                "air-1",
                "La Femme d'Argent",
                "Air",
                None,
            ),
            make_liked_track(
                MusicProvider::YouTubeMusic,
                "air-2",
                "All I Need",
                "Air · Beth Hirsch",
                None,
            ),
            make_liked_track(
                MusicProvider::YouTubeMusic,
                "chair-1",
                "Bruises",
                "Chairlift",
                None,
            ),
            make_liked_track(
                MusicProvider::Spotify,
                "fair-1",
                "Perfect",
                "Fairground Attraction",
                None,
            ),
        ];

        let air = state.liked_songs_for_artist(None, "Air");
        let ids: Vec<&str> = air.iter().map(|t| t.video_id.as_str()).collect();
        assert_eq!(ids, vec!["air-1", "air-2"]);

        // 1-char artist name without browse_id must return empty.
        assert!(state.liked_songs_for_artist(None, "A").is_empty());
        assert!(state.liked_songs_for_artist(None, "   ").is_empty());
    }

    #[test]
    fn liked_matches_for_search_handles_top_artist_single_artist_and_multi_artist_headings() {
        let mut state = test_state();
        state.library.liked_songs = vec![
            make_liked_track(
                MusicProvider::YouTubeMusic,
                "dp-1",
                "Instant Crush",
                "Daft Punk (feat. Julian Casablancas)",
                Some("UC_daft"),
            ),
            make_liked_track(
                MusicProvider::Spotify,
                "dp-2",
                "Veridis Quo",
                "Daft Punk",
                Some("spotify:artist:4tZwfgrHOc3mvqYlEYSvVi"),
            ),
            make_liked_track(
                MusicProvider::YouTubeMusic,
                "dp-alias",
                "Tron Legacy",
                "Robots",
                Some("UC_daft"),
            ),
            make_liked_track(
                MusicProvider::YouTubeMusic,
                "dh-1",
                "Hands Track",
                "Daft Hands",
                None,
            ),
        ];

        // Top result is Artist "Daft Punk", query "daft" ALSO matches "Daft Hands" -> must NOT
        // misattribute "Daft Hands" under "Liked by Daft Punk"; falls back to "Liked Songs".
        let res_with_top_mixed = SearchResults {
            query: "daft".to_string(),
            filter: SearchFilter::All,
            top_result: Some(ShelfItem::Browse(BrowseSummary {
                provider: MusicProvider::YouTubeMusic,
                browse_id: "UC_daft".to_string(),
                title: "Daft Punk".to_string(),
                subtitle: "Artist".to_string(),
                kind: BrowseKind::Artist,
                thumbnail_url: None,
                playlist_id: None,
                artist_browse_id: None,
                artist_name: None,
            })),
            ..SearchResults::default()
        };
        let mixed = state
            .liked_matches_for_search(&res_with_top_mixed)
            .expect("should match liked songs");
        assert_eq!(mixed.heading, "Liked Songs");
        let mixed_ids: Vec<&str> = mixed.tracks.iter().map(|t| t.video_id.as_str()).collect();
        assert_eq!(mixed_ids, vec!["dp-1", "dp-2", "dp-alias", "dh-1"]);

        // Top result is Artist "Daft Punk", query "daft punk" matches ONLY Daft Punk tracks ->
        // uses "Liked by Daft Punk" (including provider-matched alias dp-alias).
        let res_with_top_exact = SearchResults {
            query: "daft punk".to_string(),
            filter: SearchFilter::All,
            top_result: res_with_top_mixed.top_result.clone(),
            ..SearchResults::default()
        };
        let exact = state
            .liked_matches_for_search(&res_with_top_exact)
            .expect("should match top artist tracks");
        assert_eq!(exact.heading, "Liked by Daft Punk");
        let exact_ids: Vec<&str> = exact.tracks.iter().map(|t| t.video_id.as_str()).collect();
        assert_eq!(exact_ids, vec!["dp-1", "dp-2", "dp-alias"]);

        // No top artist, multiple different artists match query "daft" -> falls back to "Liked Songs".
        let res_multi = SearchResults {
            query: "daft".to_string(),
            filter: SearchFilter::Songs,
            ..SearchResults::default()
        };
        let multi = state
            .liked_matches_for_search(&res_multi)
            .expect("should match multiple artists");
        assert_eq!(multi.heading, "Liked Songs");
        let multi_ids: Vec<&str> = multi.tracks.iter().map(|t| t.video_id.as_str()).collect();
        assert_eq!(multi_ids, vec!["dp-1", "dp-2", "dh-1"]);

        // No top artist, only a single artist matches query "daft punk" -> "Liked by Daft Punk".
        let res_single = SearchResults {
            query: "daft punk".to_string(),
            filter: SearchFilter::Songs,
            ..SearchResults::default()
        };
        let single = state
            .liked_matches_for_search(&res_single)
            .expect("should match single artist");
        assert_eq!(single.heading, "Liked by Daft Punk");
        let single_ids: Vec<&str> = single.tracks.iter().map(|t| t.video_id.as_str()).collect();
        assert_eq!(single_ids, vec!["dp-1", "dp-2"]);

        // Searching for a featured artist uses that featured artist's display name in the heading.
        let res_featured = SearchResults {
            query: "Julian Casablancas".to_string(),
            filter: SearchFilter::All,
            ..SearchResults::default()
        };
        let featured = state
            .liked_matches_for_search(&res_featured)
            .expect("should match featured artist");
        assert_eq!(featured.heading, "Liked by Julian Casablancas");
        assert_eq!(featured.tracks.len(), 1);
        assert_eq!(featured.tracks[0].video_id, "dp-1");

        // Non-song/all filters return None.
        let albums_filter = SearchResults {
            query: "daft punk".to_string(),
            filter: SearchFilter::Albums,
            ..SearchResults::default()
        };
        assert!(state.liked_matches_for_search(&albums_filter).is_none());

        let artists_filter = SearchResults {
            query: "daft punk".to_string(),
            filter: SearchFilter::Artists,
            ..SearchResults::default()
        };
        assert!(state.liked_matches_for_search(&artists_filter).is_none());

        // top_result is a Track (not None) -> must NOT fall back to results.artists[0] as top_artist.
        let res_top_track = SearchResults {
            query: "daft punk".to_string(),
            filter: SearchFilter::All,
            top_result: Some(ShelfItem::Track(make_liked_track(
                MusicProvider::YouTubeMusic,
                "song-1",
                "Get Lucky",
                "Daft Punk",
                None,
            ))),
            artists: vec![BrowseSummary {
                provider: MusicProvider::YouTubeMusic,
                browse_id: "UC_daft".to_string(),
                title: "Daft Punk".to_string(),
                subtitle: "Artist".to_string(),
                kind: BrowseKind::Artist,
                thumbnail_url: None,
                playlist_id: None,
                artist_browse_id: None,
                artist_name: None,
            }],
            ..SearchResults::default()
        };
        let top_track_match = state
            .liked_matches_for_search(&res_top_track)
            .expect("should still match via artist name");
        let top_track_ids: Vec<&str> = top_track_match
            .tracks
            .iter()
            .map(|t| t.video_id.as_str())
            .collect();
        // dp-alias ("Robots") is NOT pulled in because top_result was a Track, not an Artist.
        assert_eq!(top_track_ids, vec!["dp-1", "dp-2"]);

        // Empty and 1-char queries return None.
        let empty_q = SearchResults {
            query: "   ".to_string(),
            ..SearchResults::default()
        };
        assert!(state.liked_matches_for_search(&empty_q).is_none());

        let one_char_q = SearchResults {
            query: "d".to_string(),
            ..SearchResults::default()
        };
        assert!(state.liked_matches_for_search(&one_char_q).is_none());
    }

    #[test]
    fn liked_matches_for_search_enforces_word_boundaries() {
        let mut state = test_state();
        state.library.liked_songs = vec![
            make_liked_track(MusicProvider::YouTubeMusic, "air-1", "All I Need", "Air", None),
            make_liked_track(
                MusicProvider::YouTubeMusic,
                "chair-1",
                "Bruises",
                "Chairlift",
                None,
            ),
            make_liked_track(
                MusicProvider::Spotify,
                "fair-1",
                "Perfect",
                "Fairground Attraction",
                None,
            ),
            make_liked_track(
                MusicProvider::Spotify,
                "dg-1",
                "Redbone",
                "Donald Glover",
                None,
            ),
            make_liked_track(
                MusicProvider::YouTubeMusic,
                "ed-1",
                "Shape of You",
                "Ed Sheeran",
                None,
            ),
            make_liked_track(
                MusicProvider::Spotify,
                "fred-1",
                "Delilah",
                "Fred again..",
                None,
            ),
            make_liked_track(
                MusicProvider::Spotify,
                "rhcp-1",
                "Californication",
                "Red Hot Chili Peppers",
                None,
            ),
            make_liked_track(
                MusicProvider::YouTubeMusic,
                "lz-1",
                "Kashmir",
                "Led Zeppelin",
                None,
            ),
            make_liked_track(MusicProvider::Spotify, "u2-1", "With or Without You", "U2", None),
            make_liked_track(
                MusicProvider::YouTubeMusic,
                "dp-1",
                "Voyager",
                "Daft Punk",
                None,
            ),
        ];

        let query_search = |q: &str| SearchResults {
            query: q.to_string(),
            filter: SearchFilter::All,
            ..SearchResults::default()
        };

        // "air" matches "Air" but not "Chairlift" or "Fairground Attraction".
        let air = state
            .liked_matches_for_search(&query_search("air"))
            .expect("should match Air");
        assert_eq!(air.heading, "Liked by Air");
        assert_eq!(
            air.tracks.iter().map(|t| t.video_id.as_str()).collect::<Vec<_>>(),
            vec!["air-1"]
        );

        // "love" must not match "Donald Glover".
        assert!(state.liked_matches_for_search(&query_search("love")).is_none());

        // 2-char "ed" matches whole word "Ed Sheeran" only, not Fred / Red / Led.
        let ed = state
            .liked_matches_for_search(&query_search("ed"))
            .expect("should match Ed Sheeran");
        assert_eq!(ed.heading, "Liked by Ed Sheeran");
        assert_eq!(
            ed.tracks.iter().map(|t| t.video_id.as_str()).collect::<Vec<_>>(),
            vec!["ed-1"]
        );

        // 2-char "u2" matches exact "U2".
        let u2 = state
            .liked_matches_for_search(&query_search("u2"))
            .expect("should match U2");
        assert_eq!(u2.heading, "Liked by U2");
        assert_eq!(
            u2.tracks.iter().map(|t| t.video_id.as_str()).collect::<Vec<_>>(),
            vec!["u2-1"]
        );

        // 3+ char word-boundary prefix matches both first and second words of "Daft Punk".
        let daft = state
            .liked_matches_for_search(&query_search("daft"))
            .expect("should match Daft Punk");
        assert_eq!(daft.heading, "Liked by Daft Punk");
        assert_eq!(daft.tracks[0].video_id, "dp-1");

        let punk = state
            .liked_matches_for_search(&query_search("punk"))
            .expect("should match Daft Punk by second word");
        assert_eq!(punk.heading, "Liked by Daft Punk");
        assert_eq!(punk.tracks[0].video_id, "dp-1");
    }

    #[test]
    fn liked_matching_preserves_compound_artist_names_and_staged_splitting() {
        let mut state = test_state();
        state.library.liked_songs = vec![
            make_liked_track(
                MusicProvider::Spotify,
                "sg-1",
                "The Sound of Silence",
                "Simon & Garfunkel",
                None,
            ),
            make_liked_track(
                MusicProvider::Spotify,
                "ab-1",
                "We're All We Need",
                "Above & Beyond, Zoë Johnston",
                None,
            ),
            make_liked_track(
                MusicProvider::YouTubeMusic,
                "acdc-1",
                "Back in Black",
                "AC/DC",
                None,
            ),
            make_liked_track(
                MusicProvider::Spotify,
                "sws-1",
                "If You Can't Hang",
                "Sleeping With Sirens",
                None,
            ),
            make_liked_track(
                MusicProvider::Spotify,
                "wc-1",
                "Voldemort",
                "With Confidence",
                None,
            ),
            make_liked_track(
                MusicProvider::Spotify,
                "ttc-1",
                "See You Again",
                "Tyler, The Creator",
                None,
            ),
            make_liked_track(
                MusicProvider::YouTubeMusic,
                "wknd-1",
                "Starboy",
                "The Weeknd feat. Daft Punk",
                None,
            ),
            make_liked_track(
                MusicProvider::Spotify,
                "wp-1",
                "Get Lucky",
                "Daft Punk (with Pharrell)",
                None,
            ),
            make_liked_track(
                MusicProvider::YouTubeMusic,
                "slash-1",
                "Collab Cut",
                "Artist Alpha / Artist Beta",
                None,
            ),
        ];

        // Artist-page exact matching preserves compound names without tearing AC/DC or With Confidence.
        assert_eq!(
            state
                .liked_songs_for_artist(None, "Simon & Garfunkel")
                .iter()
                .map(|t| t.video_id.as_str())
                .collect::<Vec<_>>(),
            vec!["sg-1"]
        );
        assert_eq!(
            state
                .liked_songs_for_artist(None, "Above & Beyond")
                .iter()
                .map(|t| t.video_id.as_str())
                .collect::<Vec<_>>(),
            vec!["ab-1"]
        );
        assert_eq!(
            state
                .liked_songs_for_artist(None, "Zoe Johnston")
                .iter()
                .map(|t| t.video_id.as_str())
                .collect::<Vec<_>>(),
            vec!["ab-1"]
        );
        assert_eq!(
            state
                .liked_songs_for_artist(None, "AC/DC")
                .iter()
                .map(|t| t.video_id.as_str())
                .collect::<Vec<_>>(),
            vec!["acdc-1"]
        );
        assert!(state.liked_songs_for_artist(None, "AC").is_empty());
        assert!(state.liked_songs_for_artist(None, "DC").is_empty());
        assert_eq!(
            state
                .liked_songs_for_artist(None, "Sleeping With Sirens")
                .iter()
                .map(|t| t.video_id.as_str())
                .collect::<Vec<_>>(),
            vec!["sws-1"]
        );
        assert_eq!(
            state
                .liked_songs_for_artist(None, "With Confidence")
                .iter()
                .map(|t| t.video_id.as_str())
                .collect::<Vec<_>>(),
            vec!["wc-1"]
        );
        // Leading "with" is NOT stripped on top-level artist names.
        assert!(state.liked_songs_for_artist(None, "Confidence").is_empty());
        // Leading "with" IS stripped inside parenthetical groups.
        assert_eq!(
            state
                .liked_songs_for_artist(None, "Pharrell")
                .iter()
                .map(|t| t.video_id.as_str())
                .collect::<Vec<_>>(),
            vec!["wp-1"]
        );
        assert_eq!(
            state
                .liked_songs_for_artist(None, "Tyler, The Creator")
                .iter()
                .map(|t| t.video_id.as_str())
                .collect::<Vec<_>>(),
            vec!["ttc-1"]
        );
        // Space-delimited " / " still splits collaborating artists.
        assert_eq!(
            state
                .liked_songs_for_artist(None, "Artist Beta")
                .iter()
                .map(|t| t.video_id.as_str())
                .collect::<Vec<_>>(),
            vec!["slash-1"]
        );

        let search = |q: &str| {
            state
                .liked_matches_for_search(&SearchResults {
                    query: q.to_string(),
                    filter: SearchFilter::All,
                    ..SearchResults::default()
                })
                .expect("expected liked match")
        };

        assert_eq!(search("Simon & Garfunkel").heading, "Liked by Simon & Garfunkel");
        assert_eq!(search("Simon").heading, "Liked by Simon & Garfunkel");
        assert_eq!(search("Above & Beyond").heading, "Liked by Above & Beyond");
        assert_eq!(search("Zoe Johnston").heading, "Liked by Zoë Johnston");
        assert_eq!(search("AC/DC").heading, "Liked by AC/DC");
        assert_eq!(
            search("Sleeping With Sirens").heading,
            "Liked by Sleeping With Sirens"
        );
        assert_eq!(search("With Confidence").heading, "Liked by With Confidence");
        assert_eq!(
            search("Tyler, The Creator").heading,
            "Liked by Tyler, The Creator"
        );
        assert_eq!(search("Tyler").heading, "Liked by Tyler, The Creator");
        assert_eq!(search("Daft Punk").heading, "Liked by Daft Punk");
        assert_eq!(search("Pharrell").heading, "Liked by Pharrell");
    }

    #[test]
    fn liked_matching_folds_diacritics_and_nfd_combining_marks() {
        let mut state = test_state();
        state.library.liked_songs = vec![
            make_liked_track(MusicProvider::Spotify, "bey-1", "Halo", "Beyoncé", None),
            make_liked_track(
                MusicProvider::YouTubeMusic,
                "mc-1",
                "Kickstart My Heart",
                "Mötley Crüe",
                None,
            ),
            make_liked_track(
                MusicProvider::Spotify,
                "mc-nfd",
                "Girls, Girls, Girls",
                "Mo\u{0308}tley Cru\u{0308}e",
                None,
            ),
            make_liked_track(
                MusicProvider::Spotify,
                "bj-1",
                "Hyperballad",
                "Björk",
                None,
            ),
            make_liked_track(
                MusicProvider::YouTubeMusic,
                "rds-1",
                "Innerbloom",
                "RÜFÜS DU SOL",
                None,
            ),
        ];

        assert_eq!(normalize_text("Mo\u{0308}tley"), "motley");
        assert_eq!(normalize_text("Mötley Crüe"), "motley crue");
        assert_eq!(normalize_text("Beyoncé"), "beyonce");
        assert_eq!(normalize_text("RÜFÜS DU SOL"), "rufus du sol");

        let mc_artist = state.liked_songs_for_artist(None, "Motley Crue");
        assert_eq!(
            mc_artist.iter().map(|t| t.video_id.as_str()).collect::<Vec<_>>(),
            vec!["mc-1", "mc-nfd"]
        );

        let search = |q: &str| {
            state
                .liked_matches_for_search(&SearchResults {
                    query: q.to_string(),
                    filter: SearchFilter::All,
                    ..SearchResults::default()
                })
                .expect("expected diacritic match")
        };

        let bey = search("Beyonce");
        assert_eq!(bey.heading, "Liked by Beyoncé");
        assert_eq!(bey.tracks[0].video_id, "bey-1");

        let mc = search("Motley Crue");
        assert_eq!(mc.heading, "Liked by Mötley Crüe");
        assert_eq!(
            mc.tracks.iter().map(|t| t.video_id.as_str()).collect::<Vec<_>>(),
            vec!["mc-1", "mc-nfd"]
        );

        let bj = search("Bjork");
        assert_eq!(bj.heading, "Liked by Björk");
        assert_eq!(bj.tracks[0].video_id, "bj-1");

        let rds = search("Rufus du Sol");
        assert_eq!(rds.heading, "Liked by RÜFÜS DU SOL");
        assert_eq!(rds.tracks[0].video_id, "rds-1");
    }

    #[test]
    fn liked_matching_deduplicates_by_provider_scoped_video_id_and_cross_provider_title_artist() {
        let mut state = test_state();
        state.library.liked_songs = vec![
            make_liked_track(
                MusicProvider::YouTubeMusic,
                "yt-gl",
                "Get Lucky",
                "Daft Punk · Pharrell Williams",
                None,
            ),
            make_liked_track(
                MusicProvider::YouTubeMusic,
                "yt-gl",
                "Get Lucky (Duplicate ID)",
                "Daft Punk",
                None,
            ),
            make_liked_track(
                MusicProvider::Spotify,
                "yt-gl",
                "Something About Us",
                "Daft Punk",
                None,
            ),
            make_liked_track(
                MusicProvider::Spotify,
                "sp-gl",
                "Get Lucky!",
                "Daft Punk, Pharrell Williams",
                None,
            ),
            make_liked_track(
                MusicProvider::Spotify,
                "sp-dc",
                "Digital Love",
                "Daft Punk",
                None,
            ),
        ];

        // Same video_id on a DIFFERENT provider with a different song is NOT deduplicated, while
        // same provider + same video_id and cross-provider normalized (title, artist) ARE deduped.
        let tracks = state.liked_songs_for_artist(None, "Daft Punk");
        let ids: Vec<(MusicProvider, &str)> = tracks
            .iter()
            .map(|t| (t.provider, t.video_id.as_str()))
            .collect();
        assert_eq!(
            ids,
            vec![
                (MusicProvider::YouTubeMusic, "yt-gl"),
                (MusicProvider::Spotify, "yt-gl"),
                (MusicProvider::Spotify, "sp-dc"),
            ]
        );

        // Verify is_track_in_list scopes video_id matching to the same provider.
        let same_provider_same_id = make_liked_track(
            MusicProvider::YouTubeMusic,
            "yt-gl",
            "Different Title",
            "Different Artist",
            None,
        );
        assert!(AppState::is_track_in_list(&same_provider_same_id, &tracks));

        let other_provider_same_id_diff_song = make_liked_track(
            MusicProvider::YouTubeMusic,
            "sp-dc",
            "Completely Different Song",
            "Daft Punk",
            None,
        );
        assert!(!AppState::is_track_in_list(
            &other_provider_same_id_diff_song,
            &tracks
        ));

        let cross_provider_same_song = make_liked_track(
            MusicProvider::Spotify,
            "sp-other",
            "Get Lucky",
            "Daft Punk & Pharrell Williams",
            None,
        );
        assert!(AppState::is_track_in_list(
            &cross_provider_same_song,
            &tracks
        ));

        let distinct = make_liked_track(
            MusicProvider::YouTubeMusic,
            "yt-other",
            "Harder Better Faster Stronger",
            "Daft Punk",
            None,
        );
        assert!(!AppState::is_track_in_list(&distinct, &tracks));
    }

    #[test]
    fn liked_expansion_flags_toggle_and_reset_on_search_and_artist_changes() {
        let mut state = test_state();
        state.load_demo_home();

        assert!(!state.search_liked_songs_expanded);
        state.toggle_search_liked_songs_expanded();
        assert!(state.search_liked_songs_expanded);

        // Changing search filter resets search_liked_songs_expanded.
        state.set_search_filter(SearchFilter::Songs);
        assert!(!state.search_liked_songs_expanded);

        // Submitting a new search resets search_liked_songs_expanded.
        state.toggle_search_liked_songs_expanded();
        assert!(state.search_liked_songs_expanded);
        state.run_quick_search("Daft Punk");
        assert!(!state.search_liked_songs_expanded);

        // Clearing search resets search_liked_songs_expanded.
        state.toggle_search_liked_songs_expanded();
        assert!(state.search_liked_songs_expanded);
        state.clear_search();
        assert!(!state.search_liked_songs_expanded);

        // Switching tabs resets search_liked_songs_expanded.
        state.toggle_search_liked_songs_expanded();
        assert!(state.search_liked_songs_expanded);
        state.select_tab(NavTab::Home);
        assert!(!state.search_liked_songs_expanded);

        // Artist liked songs expansion toggles and resets when navigating collections.
        state.open_collection_for(
            MusicProvider::YouTubeMusic,
            "UC_demo_daft_punk".to_string(),
            BrowseKind::Artist,
        );
        assert!(!state.artist_liked_songs_expanded);
        state.toggle_artist_liked_songs_expanded();
        assert!(state.artist_liked_songs_expanded);

        state.open_collection_for(
            MusicProvider::YouTubeMusic,
            "MPREb_demo_ram".to_string(),
            BrowseKind::Album,
        );
        assert!(!state.artist_liked_songs_expanded);

        state.toggle_artist_liked_songs_expanded();
        assert!(state.artist_liked_songs_expanded);
        state.navigate_back();
        assert!(!state.artist_liked_songs_expanded);
    }

    #[test]
    fn collection_cache_key_normalizes_ytm_mpla_artist_ids() {
        let mpla_key = collection_cache_key(
            MusicProvider::YouTubeMusic,
            "MPLAUC12345",
            BrowseKind::Artist,
        );
        let uc_key = collection_cache_key(
            MusicProvider::YouTubeMusic,
            "UC12345",
            BrowseKind::Artist,
        );
        assert_eq!(mpla_key, uc_key);
        assert_eq!(mpla_key.1, "UC12345");
    }

    #[test]
    fn artist_more_tracks_show_all_fetches_merges_and_updates_cache() {
        let mut state = test_state();
        state.is_demo_scene = false;
        let mut tx = Tx::default();

        let initial_tracks: Vec<Track> = (1..=5)
            .map(|i| {
                let mut t = make_track_for(
                    MusicProvider::YouTubeMusic,
                    &format!("vid-{i}"),
                    &format!("Song {i}"),
                );
                t.artist = "Teebs".to_string();
                t.artist_browse_id = Some("UC_teebs_123".to_string());
                t
            })
            .collect();

        let artist_detail = CollectionDetail {
            provider: MusicProvider::YouTubeMusic,
            browse_id: "UC_teebs_123".to_string(),
            title: "Teebs".to_string(),
            subtitle: "210K monthly audience".to_string(),
            kind: BrowseKind::Artist,
            thumbnail_url: None,
            artist_browse_id: Some("UC_teebs_123".to_string()),
            artist_name: Some("Teebs".to_string()),
            tracks: initial_tracks,
            albums: Vec::new(),
            more_tracks_browse_id: Some("VLOLAK5uy_more".to_string()),
        };

        state.apply_external_collection(artist_detail, false, 0);
        let seq = state.collection_seq;
        let epoch = state.provider_epoch(MusicProvider::YouTubeMusic);
        assert!(!state.artist_top_songs_expanded);
        assert!(!state.is_loading_artist_more_tracks);

        state.toggle_artist_top_songs_expanded();
        assert!(state.artist_top_songs_expanded);
        assert!(state.is_loading_artist_more_tracks);

        let mut dup_track = make_track_for(MusicProvider::YouTubeMusic, "vid-3", "Song 3");
        dup_track.artist = "Teebs".to_string();
        let mut new_empty_artist =
            make_track_for(MusicProvider::YouTubeMusic, "vid-6", "Song 6");
        new_empty_artist.artist = String::new();
        new_empty_artist.artist_browse_id = None;
        let mut new_named_artist =
            make_track_for(MusicProvider::YouTubeMusic, "vid-7", "Song 7");
        new_named_artist.artist = "Teebs & Friends".to_string();
        new_named_artist.artist_browse_id = None;

        state
            .bg_tx
            .send(BgEvent::ArtistMoreTracksLoaded {
                seq,
                epoch,
                artist_browse_id: "UC_teebs_123".to_string(),
                result: Ok(vec![dup_track, new_empty_artist, new_named_artist]),
            })
            .expect("send ArtistMoreTracksLoaded");
        assert!(state.poll(&mut tx));

        assert!(!state.is_loading_artist_more_tracks);
        assert!(state.artist_top_songs_expanded);
        let detail = state.collection.as_ref().expect("active artist detail");
        assert_eq!(detail.more_tracks_browse_id, None);
        let ids: Vec<&str> = detail.tracks.iter().map(|t| t.video_id.as_str()).collect();
        assert_eq!(
            ids,
            vec!["vid-1", "vid-2", "vid-3", "vid-4", "vid-5", "vid-6", "vid-7"]
        );
        assert_eq!(detail.tracks[5].artist, "Teebs");
        assert_eq!(
            detail.tracks[5].artist_browse_id.as_deref(),
            Some("UC_teebs_123")
        );
        assert_eq!(detail.tracks[6].artist, "Teebs & Friends");
        assert_eq!(
            detail.tracks[6].artist_browse_id.as_deref(),
            Some("UC_teebs_123")
        );

        // Navigating away and revisiting serves the cached expanded tracks without more_tracks_browse_id.
        state.open_collection_for(
            MusicProvider::YouTubeMusic,
            "MPREb_other_album".to_string(),
            BrowseKind::Album,
        );
        state.open_collection_for(
            MusicProvider::YouTubeMusic,
            "MPLAUC_teebs_123".to_string(),
            BrowseKind::Artist,
        );
        assert!(!state.is_loading_collection);
        let revisited = state.collection.as_ref().expect("revisited artist detail");
        assert_eq!(revisited.tracks.len(), 7);
        assert_eq!(revisited.more_tracks_browse_id, None);
    }

    #[test]
    fn artist_more_tracks_error_preserves_retry_id_and_collapses_short_list() {
        let mut state = test_state();
        state.is_demo_scene = false;
        let mut tx = Tx::default();

        let initial_tracks: Vec<Track> = (1..=5)
            .map(|i| make_track_for(MusicProvider::YouTubeMusic, &format!("vid-{i}"), &format!("Song {i}")))
            .collect();
        let artist_detail = CollectionDetail {
            provider: MusicProvider::YouTubeMusic,
            browse_id: "UC_retry_artist".to_string(),
            title: "Retry Artist".to_string(),
            subtitle: String::new(),
            kind: BrowseKind::Artist,
            thumbnail_url: None,
            artist_browse_id: Some("UC_retry_artist".to_string()),
            artist_name: Some("Retry Artist".to_string()),
            tracks: initial_tracks,
            albums: Vec::new(),
            more_tracks_browse_id: Some("VLOLAK5uy_retry".to_string()),
        };

        state.apply_external_collection(artist_detail, false, 0);
        let seq = state.collection_seq;
        let epoch = state.provider_epoch(MusicProvider::YouTubeMusic);

        state.toggle_artist_top_songs_expanded();
        assert!(state.artist_top_songs_expanded);
        assert!(state.is_loading_artist_more_tracks);

        state
            .bg_tx
            .send(BgEvent::ArtistMoreTracksLoaded {
                seq,
                epoch,
                artist_browse_id: "UC_retry_artist".to_string(),
                result: Err("network timeout".to_string()),
            })
            .expect("send ArtistMoreTracksLoaded error");
        assert!(state.poll(&mut tx));

        assert!(!state.is_loading_artist_more_tracks);
        assert!(!state.artist_top_songs_expanded);
        assert_eq!(
            state
                .collection
                .as_ref()
                .and_then(|d| d.more_tracks_browse_id.as_deref()),
            Some("VLOLAK5uy_retry")
        );
    }

    fn make_track_with_duration(id: &str, title: &str, duration_secs: f64) -> Track {
        let mut track = make_track(id, title);
        track.duration_secs = Some(duration_secs);
        track
    }

    #[test]
    fn session_signals_natural_end_auto_advance_records_completed_once_without_double_skip() {
        let mut state = test_state();
        let t1 = make_track_with_duration("t1", "Track One", 200.0);
        let t2 = make_track_with_duration("t2", "Track Two", 200.0);
        let t3 = make_track_with_duration("t3", "Track Three", 200.0);

        state.play_tracks_from(vec![t1, t2, t3], 0);
        state.playback.position_secs = 199.0;
        assert!(state.handle_track_ended("t1"));
        assert_eq!(state.queue_index, Some(1));

        let snap = listening_signals_snapshot(&state);
        assert_eq!(snap.signals.len(), 1);
        assert_eq!(snap.signals[0].kind, SessionSignalKind::Completed);
        assert_eq!(snap.signals[0].track.video_id, "t1");
        assert_eq!(snap.signals[0].reason.as_deref(), Some("ended"));
        assert_eq!(snap.summary.completed_count, 1);
        assert_eq!(snap.summary.skipped_early_count, 0);
        assert_eq!(snap.summary.skipped_mid_count, 0);

        state.playback.position_secs = 10.0;
        state.next_track();

        let snap = listening_signals_snapshot(&state);
        assert_eq!(snap.signals.len(), 2);
        assert_eq!(snap.signals[1].kind, SessionSignalKind::SkippedEarly);
        assert_eq!(snap.signals[1].track.video_id, "t2");
        assert_eq!(snap.signals[1].reason.as_deref(), Some("next"));
        assert_eq!(snap.signals[1].played_secs, Some(10.0));
        assert_eq!(snap.signals[1].duration_secs, Some(200.0));
        assert_eq!(snap.summary.completed_count, 1);
        assert_eq!(snap.summary.skipped_early_count, 1);
    }

    #[test]
    fn session_signals_next_track_classifies_early_and_mid_skips() {
        let mut state = test_state();
        let t1 = make_track_with_duration("t1", "Track One", 200.0);
        let t2 = make_track_with_duration("t2", "Track Two", 200.0);
        let t3 = make_track_with_duration("t3", "Track Three", 200.0);

        state.play_tracks_from(vec![t1, t2, t3], 0);
        state.playback.position_secs = 10.0;
        state.next_track();

        state.playback.position_secs = 100.0;
        state.next_track();

        let snap = listening_signals_snapshot(&state);
        assert_eq!(snap.signals.len(), 2);
        assert_eq!(snap.signals[0].kind, SessionSignalKind::SkippedEarly);
        assert_eq!(snap.signals[0].track.video_id, "t1");
        assert_eq!(snap.signals[0].reason.as_deref(), Some("next"));
        assert_eq!(snap.signals[0].played_secs, Some(10.0));
        assert_eq!(snap.signals[0].duration_secs, Some(200.0));

        assert_eq!(snap.signals[1].kind, SessionSignalKind::SkippedMid);
        assert_eq!(snap.signals[1].track.video_id, "t2");
        assert_eq!(snap.signals[1].reason.as_deref(), Some("next"));
        assert_eq!(snap.signals[1].played_secs, Some(100.0));
        assert_eq!(snap.signals[1].duration_secs, Some(200.0));

        assert_eq!(snap.summary.skipped_early_count, 1);
        assert_eq!(snap.summary.skipped_mid_count, 1);
    }

    #[test]
    fn session_signals_prev_track_and_seek_back_record_replay_with_cooldown() {
        let mut state = test_state();
        let t1 = make_track_with_duration("t1", "Track One", 200.0);

        state.play_tracks_from(vec![t1], 0);
        state.playback.position_secs = 25.0;
        state.prev_track();
        assert!(state.playback.position_secs <= f64::EPSILON);

        let snap = listening_signals_snapshot(&state);
        assert_eq!(snap.signals.len(), 1);
        assert_eq!(snap.signals[0].kind, SessionSignalKind::Replayed);
        assert_eq!(snap.signals[0].track.video_id, "t1");
        assert_eq!(snap.signals[0].reason.as_deref(), Some("restart"));
        assert_eq!(snap.signals[0].played_secs, Some(25.0));
        assert_eq!(snap.signals[0].duration_secs, Some(200.0));

        // Immediate backward seek within the 5-second cooldown must not emit a duplicate replay.
        state.playback.position_secs = 40.0;
        state.seek_to(10.0);
        let snap = listening_signals_snapshot(&state);
        assert_eq!(snap.signals.len(), 1);

        // Clearing cooldown allows the next large backward seek to record a seek_back replay.
        state.last_replay_signal_at = None;
        state.playback.position_secs = 50.0;
        state.seek_to(20.0);
        let snap = listening_signals_snapshot(&state);
        assert_eq!(snap.signals.len(), 2);
        assert_eq!(snap.signals[1].kind, SessionSignalKind::Replayed);
        assert_eq!(snap.signals[1].track.video_id, "t1");
        assert_eq!(snap.signals[1].reason.as_deref(), Some("seek_back"));
        assert_eq!(snap.signals[1].played_secs, Some(50.0));
        assert_eq!(snap.signals[1].duration_secs, Some(200.0));
        assert_eq!(snap.summary.replayed_count, 2);
    }

    #[test]
    fn session_signals_like_and_unlike_record_ui_and_ipc_sources() {
        let mut state = test_state();
        let t1 = make_track_with_duration("t1", "Track One", 200.0);

        state.play_tracks_from(vec![t1], 0);
        state.playback.position_secs = 42.0;

        state.toggle_like_track_for(MusicProvider::YouTubeMusic, "t1".to_string(), false);
        state.toggle_like_track_for(MusicProvider::YouTubeMusic, "t1".to_string(), true);

        state.auth = Some(AuthCredentials {
            cookie: "test".to_string(),
            account_label: None,
            auth_user: None,
        });
        let epoch = state.provider_epoch(MusicProvider::YouTubeMusic);
        state.apply_external_like_for(MusicProvider::YouTubeMusic, epoch, "unknown-track", true);

        let snap = listening_signals_snapshot(&state);
        assert_eq!(snap.signals.len(), 3);

        assert_eq!(snap.signals[0].kind, SessionSignalKind::Liked);
        assert_eq!(snap.signals[0].reason.as_deref(), Some("ui"));
        assert_eq!(snap.signals[0].track.video_id, "t1");
        assert!(snap.signals[0].track.is_liked);
        assert_eq!(snap.signals[0].played_secs, Some(42.0));
        assert_eq!(snap.signals[0].duration_secs, Some(200.0));

        assert_eq!(snap.signals[1].kind, SessionSignalKind::Unliked);
        assert_eq!(snap.signals[1].reason.as_deref(), Some("ui"));
        assert_eq!(snap.signals[1].track.video_id, "t1");
        assert!(!snap.signals[1].track.is_liked);
        assert_eq!(snap.signals[1].played_secs, Some(42.0));
        assert_eq!(snap.signals[1].duration_secs, Some(200.0));

        assert_eq!(snap.signals[2].kind, SessionSignalKind::Liked);
        assert_eq!(snap.signals[2].reason.as_deref(), Some("ipc"));
        assert_eq!(snap.signals[2].track.video_id, "unknown-track");
        assert_eq!(snap.signals[2].track.title, "unknown-track");
        assert!(snap.signals[2].track.artist.is_empty());
        assert!(snap.signals[2].track.is_liked);
        assert_eq!(snap.signals[2].played_secs, None);
        assert_eq!(snap.signals[2].duration_secs, None);

        assert_eq!(snap.summary.liked_count, 2);
        assert_eq!(snap.summary.unliked_count, 1);
    }

    #[test]
    fn session_signals_queue_removal_records_reason_without_duplicate_skip() {
        let mut state = test_state();
        let t1 = make_track_with_duration("t1", "Track One", 200.0);
        let t2 = make_track_with_duration("t2", "Track Two", 200.0);
        let t3 = make_track_with_duration("t3", "Track Three", 200.0);
        let t4 = make_track_with_duration("t4", "Track Four", 200.0);

        state.play_tracks_from(vec![t1, t2, t3], 0);
        state.remove_from_queue(2);
        state.remove_from_queue_with_reason(1, "ipc_removed");
        state.enqueue_track(t4);

        state.playback.position_secs = 15.0;
        state.remove_from_queue(0);
        assert_eq!(
            state.current_track().map(|t| t.video_id.as_str()),
            Some("t4")
        );

        let snap = listening_signals_snapshot(&state);
        assert_eq!(snap.signals.len(), 3);

        assert_eq!(snap.signals[0].kind, SessionSignalKind::QueueRemoved);
        assert_eq!(snap.signals[0].track.video_id, "t3");
        assert_eq!(snap.signals[0].reason.as_deref(), Some("user_removed"));
        assert_eq!(snap.signals[0].played_secs, None);
        assert_eq!(snap.signals[0].duration_secs, Some(200.0));

        assert_eq!(snap.signals[1].kind, SessionSignalKind::QueueRemoved);
        assert_eq!(snap.signals[1].track.video_id, "t2");
        assert_eq!(snap.signals[1].reason.as_deref(), Some("ipc_removed"));
        assert_eq!(snap.signals[1].played_secs, None);
        assert_eq!(snap.signals[1].duration_secs, Some(200.0));

        assert_eq!(snap.signals[2].kind, SessionSignalKind::QueueRemoved);
        assert_eq!(snap.signals[2].track.video_id, "t1");
        assert_eq!(snap.signals[2].reason.as_deref(), Some("user_removed"));
        assert_eq!(snap.signals[2].played_secs, Some(15.0));
        assert_eq!(snap.signals[2].duration_secs, Some(200.0));

        assert_eq!(snap.summary.queue_removed_count, 3);
        assert_eq!(snap.summary.skipped_early_count, 0);
        assert_eq!(snap.summary.skipped_mid_count, 0);
    }

    #[test]
    fn session_signals_ended_replay_via_prev_track_tracks_subsequent_departure() {
        let mut state = test_state();
        let t1 = make_track_with_duration("t1", "Only Track", 200.0);

        state.play_tracks_from(vec![t1], 0);
        state.playback.position_secs = 200.0;
        assert!(state.handle_track_ended("t1"));
        assert_eq!(state.playback.status, PlaybackStatus::Ended);

        // Restarting the ended track via prev_track records Replayed and advances play_seq.
        state.prev_track();
        assert_eq!(state.playback.position_secs, 0.0);
        assert_eq!(state.playback.status, PlaybackStatus::Paused);

        // Resuming and skipping or completing the replayed playthrough must still be recorded.
        state.play();
        assert_eq!(state.playback.status, PlaybackStatus::Playing);
        state.playback.position_secs = 200.0;
        assert!(state.handle_track_ended("t1"));

        let snap = listening_signals_snapshot(&state);
        assert_eq!(snap.signals.len(), 3);
        assert_eq!(snap.signals[0].kind, SessionSignalKind::Completed);
        assert_eq!(snap.signals[1].kind, SessionSignalKind::Replayed);
        assert_eq!(snap.signals[1].reason.as_deref(), Some("restart"));
        assert_eq!(snap.signals[2].kind, SessionSignalKind::Completed);
        assert_eq!(snap.signals[2].reason.as_deref(), Some("ended"));
    }

    #[test]
    fn session_signals_ended_auto_advance_to_duplicate_track_does_not_emit_replay() {
        let mut state = test_state();
        let t1 = make_track_with_duration("dup1", "Duplicate Track", 200.0);
        let t1_again = make_track_with_duration("dup1", "Duplicate Track", 200.0);

        state.play_tracks_from(vec![t1, t1_again], 0);
        state.playback.position_secs = 200.0;
        state.playback.status = PlaybackStatus::Ended;
        assert!(state.handle_track_ended("dup1"));
        assert_eq!(state.queue_index, Some(1));

        let snap = listening_signals_snapshot(&state);
        assert_eq!(snap.signals.len(), 1);
        assert_eq!(snap.signals[0].kind, SessionSignalKind::Completed);
        assert_eq!(snap.signals[0].reason.as_deref(), Some("ended"));
        assert_eq!(snap.summary.replayed_count, 0);
    }

    #[test]
    fn session_signals_same_track_restart_preserves_replay_cooldown() {
        let mut state = test_state();
        let t1 = make_track_with_duration("t1", "Track One", 200.0);

        state.play_track_with_options(t1.clone(), false);
        state.playback.position_secs = 40.0;
        state.play_track_with_options(t1, false);
        assert!(state.last_replay_signal_at.is_some());

        // Immediate backward seek within REPLAY_COOLDOWN should be suppressed.
        state.playback.position_secs = 60.0;
        state.seek_to(10.0);

        let snap = listening_signals_snapshot(&state);
        assert_eq!(snap.signals.len(), 1);
        assert_eq!(snap.signals[0].kind, SessionSignalKind::Replayed);
        assert_eq!(snap.signals[0].reason.as_deref(), Some("same_track"));
    }

    #[test]
    fn queue_sources_stay_in_sync_across_all_queue_mutations() {
        let mut state = test_state();
        let mut tx = Tx::default();
        state.assert_queue_sources_in_sync();

        let t1 = make_track("t1", "Track 1");
        let t2 = make_track("t2", "Track 2");
        let t3 = make_track("t3", "Track 3");
        let t4 = make_track("t4", "Track 4");
        let t5 = make_track("t5", "Track 5");
        let t6 = make_track("t6", "Track 6");
        let t7 = make_track("t7", "Track 7");
        let t8 = make_track("t8", "Track 8");
        let t9 = make_track("t9", "Track 9");
        let r1 = make_track("r1", "Radio 1");
        let r2 = make_track("r2", "Radio 2");

        state.play_track_with_options_and_source(t1.clone(), false, QueueSource::Mcp);
        state.assert_queue_sources_in_sync();
        assert_eq!(state.queue_source_kinds(), vec![QueueSource::Mcp]);
        assert_eq!(state.current_track_source, Some(QueueSource::Mcp));

        assert_eq!(state.enqueue_track_with_source(t2.clone(), QueueSource::User), 1);
        state.assert_queue_sources_in_sync();
        assert_eq!(state.queue_source_kinds(), vec![QueueSource::Mcp, QueueSource::User]);

        assert_eq!(state.enqueue_tracks_with_source(Vec::new(), QueueSource::Mcp), 0);
        assert_eq!(
            state.enqueue_tracks_with_source(vec![t3.clone(), t4.clone()], QueueSource::Mcp),
            2
        );
        state.assert_queue_sources_in_sync();
        assert_eq!(
            state.queue_source_kinds(),
            vec![
                QueueSource::Mcp,
                QueueSource::User,
                QueueSource::Mcp,
                QueueSource::Mcp,
            ]
        );

        assert!(!state.play_next_with_source(t5.clone(), QueueSource::User));
        state.assert_queue_sources_in_sync();
        assert_eq!(
            state.queue_source_kinds(),
            vec![
                QueueSource::Mcp,
                QueueSource::User,
                QueueSource::User,
                QueueSource::Mcp,
                QueueSource::Mcp,
            ]
        );

        assert_eq!(
            state.play_next_many_with_source(vec![t6.clone(), t7.clone()], QueueSource::Mcp, false),
            2
        );
        state.assert_queue_sources_in_sync();
        assert_eq!(state.queue_index, Some(0));
        assert_eq!(state.current_track_source, Some(QueueSource::Mcp));
        assert_eq!(
            state.queue_source_kinds(),
            vec![
                QueueSource::Mcp,
                QueueSource::Mcp,
                QueueSource::Mcp,
                QueueSource::User,
                QueueSource::User,
                QueueSource::Mcp,
                QueueSource::Mcp,
            ]
        );

        assert_eq!(
            state.play_next_many_with_source(vec![t8.clone(), t9.clone()], QueueSource::User, true),
            2
        );
        state.assert_queue_sources_in_sync();
        assert_eq!(state.queue_index, Some(1));
        assert_eq!(state.current_track_source, Some(QueueSource::User));
        assert_eq!(state.queue[1].video_id, "t8");

        state
            .bg_tx
            .send(BgEvent::UpNextLoaded {
                queue_seq: state.queue_seq,
                seed_provider: t8.provider,
                seed_video_id: t8.video_id.clone(),
                result: Ok(vec![r1.clone(), r2.clone()]),
            })
            .expect("send UpNextLoaded");
        assert!(state.poll(&mut tx));
        state.assert_queue_sources_in_sync();
        let len = state.queue_meta.len();
        assert_eq!(state.queue_meta[len - 2].source(), QueueSource::Radio);
        assert_eq!(state.queue_meta[len - 1].source(), QueueSource::Radio);

        // Remove before queue_index (index 0 while current is 1).
        state.remove_from_queue(0);
        state.assert_queue_sources_in_sync();
        assert_eq!(state.queue_index, Some(0));
        assert_eq!(state.current_track_source, Some(QueueSource::User));
        assert_eq!(state.queue[0].video_id, "t8");

        // Remove after queue_index (index 2).
        state.remove_from_queue(2);
        state.assert_queue_sources_in_sync();
        assert_eq!(state.queue_index, Some(0));
        assert_eq!(state.current_track_source, Some(QueueSource::User));

        // Remove at queue_index (index 0) advances to next track (t9, User).
        state.remove_from_queue(0);
        state.assert_queue_sources_in_sync();
        assert_eq!(state.queue_index, Some(0));
        assert_eq!(state.queue[0].video_id, "t9");
        assert_eq!(state.current_track_source, Some(QueueSource::User));

        // clear_upcoming_queue truncates queue and queue_meta together.
        state.clear_upcoming_queue();
        state.assert_queue_sources_in_sync();
        assert_eq!(state.queue.len(), 1);
        assert_eq!(state.queue_source_kinds(), vec![QueueSource::User]);

        // clear_entire_queue empties everything.
        state.clear_entire_queue();
        state.assert_queue_sources_in_sync();
        assert!(state.queue.is_empty());
        assert!(state.queue_meta.is_empty());
        assert_eq!(state.queue_index, None);
        assert_eq!(state.current_track_source, None);

        // play_next_many_with_source on empty queue with play_now: false.
        assert_eq!(
            state.play_next_many_with_source(vec![t1.clone(), t2.clone()], QueueSource::Mcp, false),
            2
        );
        state.assert_queue_sources_in_sync();
        assert_eq!(state.queue_index, None);
        assert_eq!(state.current_track_source, None);
        assert_eq!(state.queue_source_kinds(), vec![QueueSource::Mcp, QueueSource::Mcp]);

        // play_next_many_with_source when queue_index is None and play_now: true.
        assert_eq!(
            state.play_next_many_with_source(vec![t3.clone()], QueueSource::User, true),
            1
        );
        state.assert_queue_sources_in_sync();
        assert_eq!(state.queue_index, Some(0));
        assert_eq!(state.current_track_source, Some(QueueSource::User));
        assert_eq!(
            state.queue_source_kinds(),
            vec![QueueSource::User, QueueSource::Mcp, QueueSource::Mcp]
        );

        // play_next_many_with_source on empty queue with play_now: true.
        state.clear_entire_queue();
        assert_eq!(
            state.play_next_many_with_source(vec![t4.clone(), t5.clone()], QueueSource::Mcp, true),
            2
        );
        state.assert_queue_sources_in_sync();
        assert_eq!(state.queue_index, Some(0));
        assert_eq!(state.current_track_source, Some(QueueSource::Mcp));

        // set_queue_with_source with play_now: true.
        state.set_queue_with_source(vec![t1.clone(), t2.clone()], 1, true, QueueSource::Mcp);
        state.assert_queue_sources_in_sync();
        assert_eq!(state.queue_index, Some(1));
        assert_eq!(state.current_track_source, Some(QueueSource::Mcp));

        // set_queue_with_source with play_now: false.
        state.set_queue_with_source(vec![t3.clone(), t4.clone()], 0, false, QueueSource::User);
        state.assert_queue_sources_in_sync();
        assert_eq!(state.queue_index, Some(0));
        assert_eq!(state.current_track_source, Some(QueueSource::User));
        assert_eq!(state.playback.status, PlaybackStatus::Stopped);

        // Remove all remaining items until queue is empty.
        state.remove_from_queue(0);
        state.assert_queue_sources_in_sync();
        state.remove_from_queue(0);
        state.assert_queue_sources_in_sync();
        assert!(state.queue.is_empty());
        assert_eq!(state.queue_index, None);
        assert_eq!(state.current_track_source, None);

        // play_next_with_source on empty queue starts playback with source.
        assert!(state.play_next_with_source(t5, QueueSource::Mcp));
        state.assert_queue_sources_in_sync();
        assert_eq!(state.queue_index, Some(0));
        assert_eq!(state.current_track_source, Some(QueueSource::Mcp));
    }

    #[test]
    fn session_signals_record_queued_by_provenance_for_user_mcp_and_radio() {
        let mut state = test_state();
        let mut tx = Tx::default();

        let u1 = make_track_with_duration("u1", "User Track 1", 200.0);
        let u2 = make_track_with_duration("u2", "User Track 2", 200.0);
        let m1 = make_track_with_duration("m1", "MCP Track 1", 200.0);
        let m2 = make_track_with_duration("m2", "MCP Track 2", 200.0);
        let r1 = make_track_with_duration("r1", "Radio Track 1", 200.0);
        let r2 = make_track_with_duration("r2", "Radio Track 2", 200.0);

        state.play_track_with_options_and_source(u1.clone(), false, QueueSource::User);
        state.enqueue_track_with_source(u2, QueueSource::User);
        state.enqueue_tracks_with_source(vec![m1, m2], QueueSource::Mcp);
        state
            .bg_tx
            .send(BgEvent::UpNextLoaded {
                queue_seq: state.queue_seq,
                seed_provider: u1.provider,
                seed_video_id: u1.video_id.clone(),
                result: Ok(vec![r1, r2]),
            })
            .expect("send UpNextLoaded");
        assert!(state.poll(&mut tx));
        state.assert_queue_sources_in_sync();

        // User track replay + completion.
        state.playback.position_secs = 25.0;
        state.prev_track();
        state.playback.position_secs = 200.0;
        assert!(state.handle_track_ended("u1"));
        assert_eq!(state.queue_index, Some(1));
        assert_eq!(state.current_track_source, Some(QueueSource::User));

        // User track early skip -> advances to m1 (Mcp).
        state.playback.position_secs = 10.0;
        state.next_track();
        assert_eq!(state.queue_index, Some(2));
        assert_eq!(state.current_track_source, Some(QueueSource::Mcp));

        // Likes/unlikes: current track (Mcp), queued-not-current track (Radio), unqueued track (None).
        state.toggle_like_track_for(MusicProvider::YouTubeMusic, "m1".to_string(), false);
        state.toggle_like_track_for(MusicProvider::YouTubeMusic, "r1".to_string(), false);
        state.toggle_like_track_for(
            MusicProvider::YouTubeMusic,
            "unqueued-track".to_string(),
            true,
        );

        // MCP track early skip -> advances to m2 (Mcp).
        state.playback.position_secs = 10.0;
        state.next_track();
        assert_eq!(state.queue_index, Some(3));
        assert_eq!(state.current_track_source, Some(QueueSource::Mcp));

        // MCP track queue removal -> advances to r1 (Radio).
        state.remove_from_queue_with_reason(3, "mcp_removed");
        state.assert_queue_sources_in_sync();
        assert_eq!(state.queue_index, Some(3));
        assert_eq!(state.current_track_source, Some(QueueSource::Radio));

        // Radio track completion -> advances to r2 (Radio).
        state.playback.position_secs = 200.0;
        assert!(state.handle_track_ended("r1"));
        assert_eq!(state.queue_index, Some(4));
        assert_eq!(state.current_track_source, Some(QueueSource::Radio));

        // Radio track queue removal.
        state.remove_from_queue(4);
        state.assert_queue_sources_in_sync();

        let snap = listening_signals_snapshot(&state);
        assert_eq!(snap.signals.len(), 10);

        assert_eq!(snap.signals[0].kind, SessionSignalKind::Replayed);
        assert_eq!(snap.signals[0].track.video_id, "u1");
        assert_eq!(snap.signals[0].queued_by, Some(QueueSource::User));

        assert_eq!(snap.signals[1].kind, SessionSignalKind::Completed);
        assert_eq!(snap.signals[1].track.video_id, "u1");
        assert_eq!(snap.signals[1].queued_by, Some(QueueSource::User));

        assert_eq!(snap.signals[2].kind, SessionSignalKind::SkippedEarly);
        assert_eq!(snap.signals[2].track.video_id, "u2");
        assert_eq!(snap.signals[2].queued_by, Some(QueueSource::User));

        assert_eq!(snap.signals[3].kind, SessionSignalKind::Liked);
        assert_eq!(snap.signals[3].track.video_id, "m1");
        assert_eq!(snap.signals[3].queued_by, Some(QueueSource::Mcp));

        assert_eq!(snap.signals[4].kind, SessionSignalKind::Liked);
        assert_eq!(snap.signals[4].track.video_id, "r1");
        assert_eq!(snap.signals[4].queued_by, Some(QueueSource::Radio));

        assert_eq!(snap.signals[5].kind, SessionSignalKind::Unliked);
        assert_eq!(snap.signals[5].track.video_id, "unqueued-track");
        assert_eq!(snap.signals[5].queued_by, None);

        assert_eq!(snap.signals[6].kind, SessionSignalKind::SkippedEarly);
        assert_eq!(snap.signals[6].track.video_id, "m1");
        assert_eq!(snap.signals[6].queued_by, Some(QueueSource::Mcp));

        assert_eq!(snap.signals[7].kind, SessionSignalKind::QueueRemoved);
        assert_eq!(snap.signals[7].track.video_id, "m2");
        assert_eq!(snap.signals[7].queued_by, Some(QueueSource::Mcp));

        assert_eq!(snap.signals[8].kind, SessionSignalKind::Completed);
        assert_eq!(snap.signals[8].track.video_id, "r1");
        assert_eq!(snap.signals[8].queued_by, Some(QueueSource::Radio));

        assert_eq!(snap.signals[9].kind, SessionSignalKind::QueueRemoved);
        assert_eq!(snap.signals[9].track.video_id, "r2");
        assert_eq!(snap.signals[9].queued_by, Some(QueueSource::Radio));
    }

    #[cfg(target_os = "macos")]
    fn webkit_prebuffer_test_state() -> AppState {
        let mut state = test_state();
        state.is_demo_scene = false;
        state
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn webkit_hover_short_dwell_cancelled_on_exit_does_not_prebuffer() {
        let mut state = webkit_prebuffer_test_state();
        let mut tx = Tx::default();
        let t0 = Instant::now();

        state.set_hover_prebuffer_state(
            MusicProvider::YouTubeMusic,
            "hoverShort1",
            true,
            t0,
            Some(&mut tx),
        );
        state.poll_webkit_prebuffers(t0 + Duration::from_millis(100), Some(&mut tx));
        assert!(state.audio.take_webkit_prebuffer_requests().is_empty());

        state.set_hover_prebuffer_state(
            MusicProvider::YouTubeMusic,
            "hoverShort1",
            false,
            t0 + Duration::from_millis(120),
            Some(&mut tx),
        );
        assert!(state.pending_hover_prebuffer.is_none());

        state.poll_webkit_prebuffers(t0 + Duration::from_millis(500), Some(&mut tx));
        assert!(state.audio.take_webkit_prebuffer_requests().is_empty());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn webkit_hover_sustained_dwell_triggers_once_without_direct_prewarm() {
        let mut state = webkit_prebuffer_test_state();
        let mut tx = Tx::default();
        let t0 = Instant::now();

        state.set_hover_prebuffer_state(
            MusicProvider::YouTubeMusic,
            "hoverLong01",
            true,
            t0,
            Some(&mut tx),
        );
        state.poll_webkit_prebuffers(
            t0 + TRACK_HOVER_PREBUFFER_DELAY - Duration::from_millis(1),
            Some(&mut tx),
        );
        assert!(state.audio.take_webkit_prebuffer_requests().is_empty());

        state.poll_webkit_prebuffers(t0 + TRACK_HOVER_PREBUFFER_DELAY, Some(&mut tx));
        assert_eq!(
            state.audio.take_webkit_prebuffer_requests(),
            vec!["hoverLong01".to_string()]
        );

        // Subsequent polls while still hovered must not re-trigger.
        state.poll_webkit_prebuffers(t0 + Duration::from_millis(600), Some(&mut tx));
        assert!(state.audio.take_webkit_prebuffer_requests().is_empty());

        // Leaving and re-hovering the already-standby track must not re-prebuffer it.
        state.set_hover_prebuffer_state(
            MusicProvider::YouTubeMusic,
            "hoverLong01",
            false,
            t0 + Duration::from_millis(650),
            Some(&mut tx),
        );
        state.set_hover_prebuffer_state(
            MusicProvider::YouTubeMusic,
            "hoverLong01",
            true,
            t0 + Duration::from_millis(700),
            Some(&mut tx),
        );
        state.poll_webkit_prebuffers(t0 + Duration::from_millis(1200), Some(&mut tx));
        assert!(state.audio.take_webkit_prebuffer_requests().is_empty());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn webkit_hover_on_currently_playing_track_is_skipped() {
        let mut state = webkit_prebuffer_test_state();
        let mut tx = Tx::default();
        let t0 = Instant::now();

        state.queue = vec![make_track("playingNow1", "Playing Now")];
        state.queue_meta = vec![QueueSource::User]
            .into_iter()
            .map(QueueEntryMeta::from)
            .collect();
        state.queue_index = Some(0);

        state.set_hover_prebuffer_state(
            MusicProvider::YouTubeMusic,
            "playingNow1",
            true,
            t0,
            Some(&mut tx),
        );
        assert!(state.pending_hover_prebuffer.is_none());

        state.poll_webkit_prebuffers(t0 + Duration::from_millis(500), Some(&mut tx));
        assert!(state.audio.take_webkit_prebuffer_requests().is_empty());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn webkit_hover_cooldown_defers_second_track_until_cooldown_expires() {
        let mut state = webkit_prebuffer_test_state();
        let mut tx = Tx::default();
        let t0 = Instant::now();

        state.set_hover_prebuffer_state(
            MusicProvider::YouTubeMusic,
            "hoverTrackA",
            true,
            t0,
            Some(&mut tx),
        );
        let t_fire_a = t0 + TRACK_HOVER_PREBUFFER_DELAY;
        state.poll_webkit_prebuffers(t_fire_a, Some(&mut tx));
        assert_eq!(
            state.audio.take_webkit_prebuffer_requests(),
            vec!["hoverTrackA".to_string()]
        );

        // Immediately move hover to Track B within the 300ms cooldown window.
        let t_hover_b = t_fire_a + Duration::from_millis(10);
        state.set_hover_prebuffer_state(
            MusicProvider::YouTubeMusic,
            "hoverTrackB",
            true,
            t_hover_b,
            Some(&mut tx),
        );

        // After B's 150ms dwell completes, cooldown from A has not expired yet.
        state.poll_webkit_prebuffers(t_hover_b + TRACK_HOVER_PREBUFFER_DELAY, Some(&mut tx));
        assert!(state.audio.take_webkit_prebuffer_requests().is_empty());

        // Still 1ms before cooldown expiry -> still deferred.
        state.poll_webkit_prebuffers(
            t_fire_a + WEBKIT_PREBUFFER_COOLDOWN - Duration::from_millis(1),
            Some(&mut tx),
        );
        assert!(state.audio.take_webkit_prebuffer_requests().is_empty());

        // At cooldown expiry -> Track B fires.
        state.poll_webkit_prebuffers(t_fire_a + WEBKIT_PREBUFFER_COOLDOWN, Some(&mut tx));
        assert_eq!(
            state.audio.take_webkit_prebuffer_requests(),
            vec!["hoverTrackB".to_string()]
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn webkit_queue_next_delays_then_rearms_in_last_15s_after_hover_override() {
        let mut state = webkit_prebuffer_test_state();
        let mut tx = Tx::default();
        let t0 = Instant::now();

        state.queue = vec![
            make_track("curTrack001", "Current"),
            make_track("nextTrack02", "Next"),
        ];
        state.queue_meta = vec![QueueSource::User, QueueSource::User]
            .into_iter()
            .map(QueueEntryMeta::from)
            .collect();
        state.queue_index = Some(0);
        state.playback.provider = MusicProvider::YouTubeMusic;
        state.playback.track_id = Some("curTrack001".to_string());
        state.playback.status = PlaybackStatus::Playing;
        state.playback.duration_secs = 200.0;
        state.playback.position_secs = 10.0;

        state.prefetch_next_track_at(t0);

        // Before 1.5s delay elapses, next-in-queue must not fire.
        state.poll_webkit_prebuffers(
            t0 + WEBKIT_QUEUE_NEXT_DELAY - Duration::from_millis(1),
            Some(&mut tx),
        );
        assert!(state.audio.take_webkit_prebuffer_requests().is_empty());

        // At 1.5s delay, next-in-queue fires once.
        let t_queue_fired = t0 + WEBKIT_QUEUE_NEXT_DELAY;
        state.poll_webkit_prebuffers(t_queue_fired, Some(&mut tx));
        assert_eq!(
            state.audio.take_webkit_prebuffer_requests(),
            vec!["nextTrack02".to_string()]
        );

        // User hovers another track and overwrites the standby deck, then leaves it.
        let t_hover = t_queue_fired + Duration::from_millis(500);
        state.set_hover_prebuffer_state(
            MusicProvider::YouTubeMusic,
            "hovered0003",
            true,
            t_hover,
            Some(&mut tx),
        );
        let t_hover_fired = t_hover + TRACK_HOVER_PREBUFFER_DELAY;
        state.poll_webkit_prebuffers(t_hover_fired, Some(&mut tx));
        assert_eq!(
            state.audio.take_webkit_prebuffer_requests(),
            vec!["hovered0003".to_string()]
        );
        state.set_hover_prebuffer_state(
            MusicProvider::YouTubeMusic,
            "hovered0003",
            false,
            t_hover_fired + Duration::from_millis(50),
            Some(&mut tx),
        );

        // Before entering the last 15s (20s remaining), re-arm must not fire.
        state.playback.position_secs = 180.0;
        let t_before_rearm = t_hover_fired + Duration::from_millis(500);
        state.poll_webkit_prebuffers(t_before_rearm, Some(&mut tx));
        assert!(state.audio.take_webkit_prebuffer_requests().is_empty());

        // Entering the last 15s (14s remaining) re-arms next-in-queue once.
        state.playback.position_secs = 186.0;
        let t_rearm = t_before_rearm + Duration::from_millis(100);
        state.poll_webkit_prebuffers(t_rearm, Some(&mut tx));
        assert_eq!(
            state.audio.take_webkit_prebuffer_requests(),
            vec!["nextTrack02".to_string()]
        );
        assert_eq!(
            state.queue_end_rearm_done_for_track,
            Some(("curTrack001".to_string(), "nextTrack02".to_string()))
        );

        // Subsequent polls in the last 15s do not re-arm again for the same pair.
        state.last_webkit_prebuffer_video_id = Some("hovered0004".to_string());
        state.poll_webkit_prebuffers(t_rearm + Duration::from_millis(500), Some(&mut tx));
        assert!(state.audio.take_webkit_prebuffer_requests().is_empty());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn webkit_clipboard_offer_updates_standby_bookkeeping_and_rearms_queue_next() {
        let mut state = webkit_prebuffer_test_state();
        let mut tx = Tx::default();
        let t0 = Instant::now();

        state.queue = vec![
            make_track("curTrack001", "Current"),
            make_track("nextTrack02", "Next"),
        ];
        state.queue_meta = vec![QueueSource::User, QueueSource::User]
            .into_iter()
            .map(QueueEntryMeta::from)
            .collect();
        state.queue_index = Some(0);
        state.playback.provider = MusicProvider::YouTubeMusic;
        state.playback.track_id = Some("curTrack001".to_string());
        state.playback.status = PlaybackStatus::Playing;
        state.playback.duration_secs = 200.0;
        state.playback.position_secs = 10.0;

        state.prefetch_next_track_at(t0);
        assert!(state.pending_queue_prebuffer.is_some());

        // Prewarming the currently playing track is skipped and preserves pending queue prebuffer.
        state.prewarm_clipboard_track_at(
            "curTrack001",
            t0 + Duration::from_millis(100),
            Some(&mut tx),
        );
        assert!(state.audio.take_webkit_prebuffer_requests().is_empty());
        assert!(state.pending_queue_prebuffer.is_some());
        assert!(state.last_webkit_prebuffer_video_id.is_none());

        // Opening a clipboard offer prebuffers the track, updates standby bookkeeping,
        // and cancels the pending queue-next prebuffer.
        state.open_media_target_offer(
            ClipboardMediaTarget::Track {
                provider: MusicProvider::YouTubeMusic,
                video_id: "clipTrack03".to_string(),
                playlist_id: None,
                raw_url: "https://music.youtube.com/watch?v=clipTrack03".to_string(),
            },
            true,
            &mut tx,
        );
        assert_eq!(
            state.audio.take_webkit_prebuffer_requests(),
            vec!["clipTrack03".to_string()]
        );
        assert_eq!(
            state.last_webkit_prebuffer_video_id.as_deref(),
            Some("clipTrack03")
        );
        let offer_prebuffer_at = state
            .last_webkit_prebuffer_at
            .expect("clipboard offer should record last_webkit_prebuffer_at");
        assert!(state.pending_queue_prebuffer.is_none());

        // Re-prewarming the same standby track is deduplicated.
        state.prewarm_clipboard_track_at(
            "clipTrack03",
            offer_prebuffer_at + Duration::from_millis(50),
            Some(&mut tx),
        );
        assert!(state.audio.take_webkit_prebuffer_requests().is_empty());

        // After dismissing the offer and entering the last 15s past cooldown,
        // next-in-queue is restored to the standby deck.
        state.dismiss_clipboard_offer();
        state.playback.position_secs = 186.0;
        state.poll_webkit_prebuffers(
            offer_prebuffer_at + WEBKIT_PREBUFFER_COOLDOWN,
            Some(&mut tx),
        );
        assert_eq!(
            state.audio.take_webkit_prebuffer_requests(),
            vec!["nextTrack02".to_string()]
        );
        assert_eq!(
            state.last_webkit_prebuffer_video_id.as_deref(),
            Some("nextTrack02")
        );
        assert_eq!(
            state.queue_end_rearm_done_for_track,
            Some(("curTrack001".to_string(), "nextTrack02".to_string()))
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn webkit_queue_end_rearm_defers_while_hover_active_within_2s_then_fires_on_exit_or_timeout() {
        let setup_last_15s = || {
            let mut state = webkit_prebuffer_test_state();
            state.queue = vec![
                make_track("curTrack001", "Current"),
                make_track("nextTrack02", "Next"),
            ];
            state.queue_meta = vec![QueueSource::User, QueueSource::User]
            .into_iter()
            .map(QueueEntryMeta::from)
            .collect();
            state.queue_index = Some(0);
            state.playback.provider = MusicProvider::YouTubeMusic;
            state.playback.track_id = Some("curTrack001".to_string());
            state.playback.status = PlaybackStatus::Playing;
            state.playback.duration_secs = 200.0;
            state.playback.position_secs = 186.0;
            state.last_webkit_prebuffer_video_id = Some("nextTrack02".to_string());
            state
        };

        // Case 1: Defers while hovered within 2s, then re-arms once pointer exits Track C.
        {
            let mut state = setup_last_15s();
            let mut tx = Tx::default();
            let t0 = Instant::now();

            state.set_hover_prebuffer_state(
                MusicProvider::YouTubeMusic,
                "hoverTrackC",
                true,
                t0,
                Some(&mut tx),
            );
            let t_fire = t0 + TRACK_HOVER_PREBUFFER_DELAY;
            state.poll_webkit_prebuffers(t_fire, Some(&mut tx));
            assert_eq!(
                state.audio.take_webkit_prebuffer_requests(),
                vec!["hoverTrackC".to_string()]
            );

            // Past 300ms cooldown but still <2s since hover started -> must stay deferred.
            let t_mid = t_fire + WEBKIT_PREBUFFER_COOLDOWN + Duration::from_millis(100);
            state.poll_webkit_prebuffers(t_mid, Some(&mut tx));
            assert!(state.audio.take_webkit_prebuffer_requests().is_empty());
            assert!(state.queue_end_rearm_done_for_track.is_none());

            // Pointer exits Track C -> next poll re-arms next-in-queue immediately.
            let t_exit = t_mid + Duration::from_millis(50);
            state.set_hover_prebuffer_state(
                MusicProvider::YouTubeMusic,
                "hoverTrackC",
                false,
                t_exit,
                Some(&mut tx),
            );
            state.poll_webkit_prebuffers(t_exit + Duration::from_millis(100), Some(&mut tx));
            assert_eq!(
                state.audio.take_webkit_prebuffer_requests(),
                vec!["nextTrack02".to_string()]
            );
            assert_eq!(
                state.queue_end_rearm_done_for_track,
                Some(("curTrack001".to_string(), "nextTrack02".to_string()))
            );
        }

        // Case 2: If cursor stays parked on Track C, re-arms once 2s window expires.
        {
            let mut state = setup_last_15s();
            let mut tx = Tx::default();
            let t0 = Instant::now();

            state.set_hover_prebuffer_state(
                MusicProvider::YouTubeMusic,
                "hoverTrackC",
                true,
                t0,
                Some(&mut tx),
            );
            state.poll_webkit_prebuffers(t0 + TRACK_HOVER_PREBUFFER_DELAY, Some(&mut tx));
            assert_eq!(
                state.audio.take_webkit_prebuffer_requests(),
                vec!["hoverTrackC".to_string()]
            );

            // 1ms before 2s -> still deferred.
            state.poll_webkit_prebuffers(
                t0 + Duration::from_secs(2) - Duration::from_millis(1),
                Some(&mut tx),
            );
            assert!(state.audio.take_webkit_prebuffer_requests().is_empty());
            assert!(state.queue_end_rearm_done_for_track.is_none());

            // At 2s -> re-arms next-in-queue even with pointer still parked.
            state.poll_webkit_prebuffers(t0 + Duration::from_secs(2), Some(&mut tx));
            assert_eq!(
                state.audio.take_webkit_prebuffer_requests(),
                vec!["nextTrack02".to_string()]
            );
            assert_eq!(
                state.queue_end_rearm_done_for_track,
                Some(("curTrack001".to_string(), "nextTrack02".to_string()))
            );
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn webkit_sign_out_clears_standby_bookkeeping() {
        let mut state = webkit_prebuffer_test_state();
        state.last_webkit_prebuffer_video_id = Some("standby0001".to_string());
        state.queue_end_rearm_done_for_track =
            Some(("curTrack001".to_string(), "nextTrack02".to_string()));

        state.sign_out();

        assert!(state.last_webkit_prebuffer_video_id.is_none());
        assert!(state.queue_end_rearm_done_for_track.is_none());
    }

    #[test]
    fn nav_forward_round_trip_and_clears_on_fresh_navigation() {
        let mut state = test_state();
        state.active_tab = NavTab::Home;
        assert!(!state.can_navigate_back());
        assert!(!state.can_navigate_forward());

        state.select_tab(NavTab::Queue);
        assert_eq!(state.active_tab, NavTab::Queue);
        assert!(state.can_navigate_back());
        assert!(!state.can_navigate_forward());

        state.navigate_back();
        assert_eq!(state.active_tab, NavTab::Home);
        assert!(state.can_navigate_forward());

        state.navigate_forward();
        assert_eq!(state.active_tab, NavTab::Queue);
        assert!(!state.can_navigate_forward());
        assert!(state.can_navigate_back());

        state.navigate_back();
        assert!(state.can_navigate_forward());
        // Fresh navigation clears forward history.
        state.select_tab(NavTab::Search);
        assert!(!state.can_navigate_forward());
    }

    #[test]
    fn toggle_shuffle_preserves_current_track_and_queue_sources_sync() {
        let mut state = test_state();
        let make = |id: &str| make_track_for(MusicProvider::YouTubeMusic, id, &format!("Track {id}"));
        state.queue = vec![make("a"), make("b"), make("c"), make("d"), make("e")];
        state.queue_meta = vec![
            QueueSource::User,
            QueueSource::Mcp,
            QueueSource::Radio,
            QueueSource::User,
            QueueSource::Mcp,
        ]
            .into_iter()
            .map(QueueEntryMeta::from)
            .collect();
        state.queue_index = Some(1);
        state.sync_current_track_source();

        let before_pairs: Vec<(String, QueueSource)> = state.queue[2..]
            .iter()
            .zip(state.queue_source_kinds()[2..].to_vec())
            .map(|(t, s)| (t.video_id.clone(), s))
            .collect();

        state.toggle_shuffle();
        assert!(state.shuffle_enabled);
        state.assert_queue_sources_in_sync();
        assert_eq!(state.queue[0].video_id, "a");
        assert_eq!(state.queue[1].video_id, "b");
        assert_eq!(state.queue_meta[0].source(), QueueSource::User);
        assert_eq!(state.queue_meta[1].source(), QueueSource::Mcp);

        let mut after_pairs: Vec<(String, QueueSource)> = state.queue[2..]
            .iter()
            .zip(state.queue_source_kinds()[2..].to_vec())
            .map(|(t, s)| (t.video_id.clone(), s))
            .collect();
        let mut expected = before_pairs;
        after_pairs.sort_by(|a, b| a.0.cmp(&b.0));
        expected.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(after_pairs, expected);

        state.toggle_shuffle();
        assert!(!state.shuffle_enabled);
    }

    #[test]
    fn repeat_mode_cycles_and_drives_handle_track_ended() {
        let mut state = test_state();
        let make = |id: &str| make_track_for(MusicProvider::YouTubeMusic, id, &format!("Track {id}"));
        state.queue = vec![make("t1"), make("t2")];
        state.queue_meta = vec![QueueSource::User, QueueSource::User]
            .into_iter()
            .map(QueueEntryMeta::from)
            .collect();
        state.queue_index = Some(1);

        assert_eq!(state.repeat_mode, RepeatMode::Off);
        state.cycle_repeat_mode();
        assert_eq!(state.repeat_mode, RepeatMode::All);

        // Repeat All wraps from last track back to index 0 on natural end.
        assert!(state.handle_track_ended("t2"));
        assert_eq!(state.queue_index, Some(0));
        assert_eq!(state.playback.status, PlaybackStatus::Playing);

        // Repeat One replays current track without advancing index.
        state.cycle_repeat_mode();
        assert_eq!(state.repeat_mode, RepeatMode::One);
        assert!(state.handle_track_ended("t1"));
        assert_eq!(state.queue_index, Some(0));
        assert_eq!(state.playback.status, PlaybackStatus::Playing);

        // Repeat Off stops at end of queue.
        state.cycle_repeat_mode();
        assert_eq!(state.repeat_mode, RepeatMode::Off);
        state.queue_index = Some(1);
        assert!(state.handle_track_ended("t2"));
        assert_eq!(state.playback.status, PlaybackStatus::Ended);
    }

    /// Session signals excluding `queue_replaced` bookkeeping rows.
    fn listening_signals_snapshot(
        state: &AppState,
    ) -> crate::session_signals::SessionSignalsSnapshot {
        let kinds: Vec<SessionSignalKind> = SessionSignalKind::ALL
            .iter()
            .copied()
            .filter(|kind| *kind != SessionSignalKind::QueueReplaced)
            .collect();
        state.session_signals.query(None, None, Some(&kinds))
    }

    fn queue_ids(state: &AppState) -> Vec<String> {
        state.queue.iter().map(|t| t.video_id.clone()).collect()
    }

    fn queue_labels(state: &AppState) -> Vec<String> {
        state.queue_meta.iter().map(|m| m.origin.label()).collect()
    }

    fn tracks(ids: &[&str]) -> Vec<Track> {
        ids.iter().map(|id| make_track(id, &format!("Track {id}"))).collect()
    }

    fn queue_replaced_signals(state: &AppState) -> Vec<crate::session_signals::SessionSignal> {
        state
            .session_signals
            .query(None, Some(200), Some(&[SessionSignalKind::QueueReplaced]))
            .signals
    }

    #[test]
    fn queue_revision_bumps_on_content_changes_but_not_index_moves() {
        let mut state = test_state();
        let mut last = state.queue_revision();
        let mut expect_bump = |state: &AppState, what: &str| {
            let now = state.queue_revision();
            assert!(now > last, "{what} should bump revision ({last} -> {now})");
            last = now;
        };

        state.play_tracks_from(tracks(&["a", "b", "c"]), 0);
        expect_bump(&state, "play_tracks_from");
        state.enqueue_track(make_track("d", "D"));
        expect_bump(&state, "enqueue_track");
        state.enqueue_tracks_with_source(tracks(&["e", "f"]), QueueOrigin::agent(Some("dj")));
        expect_bump(&state, "enqueue_tracks_with_source");
        state.play_next(make_track("g", "G"));
        expect_bump(&state, "play_next");
        state.play_next_many_with_source(tracks(&["h", "i"]), QueueSource::Mcp, false);
        expect_bump(&state, "play_next_many_with_source");
        state.move_queue_entry(5, 1);
        expect_bump(&state, "move_queue_entry");
        state.remove_from_queue(4);
        expect_bump(&state, "remove_from_queue");
        state.shuffle_enabled = false;
        state.toggle_shuffle();
        expect_bump(&state, "toggle_shuffle");
        let shuffled_rev = state.queue_revision();
        state.toggle_shuffle();
        assert_eq!(state.queue_revision(), shuffled_rev, "un-shuffle keeps order");
        state.set_queue_with_source(tracks(&["s1", "s2"]), 0, true, QueueSource::Mcp);
        expect_bump(&state, "set_queue_with_source");
        state.play_track_with_options(make_track("p", "P"), false);
        expect_bump(&state, "play_track_with_options");
        state.enqueue_tracks_with_source(tracks(&["x", "y", "z"]), QueueSource::User);
        expect_bump(&state, "enqueue_tracks_with_source");

        // Index-only changes do not bump.
        let before = state.queue_revision();
        state.next_track();
        state.play_queue_index(3);
        state.prev_track();
        let current_id = state.current_track().unwrap().video_id.clone();
        state.handle_track_ended(&current_id);
        assert_eq!(state.queue_revision(), before);

        state.play_queue_index(1);
        state.clear_upcoming_queue();
        let mut last = before;
        assert!(state.queue_revision() > last);
        last = state.queue_revision();
        state.clear_upcoming_queue();
        assert_eq!(state.queue_revision(), last, "no-op clear keeps revision");
        state.clear_queue_keeping_current(QueueOrigin::agent(None));
        assert!(state.queue_revision() > last);
        last = state.queue_revision();
        state.clear_entire_queue();
        assert!(state.queue_revision() > last);
        state.assert_queue_sources_in_sync();
    }

    #[test]
    fn queue_provenance_tracks_origin_and_added_at_through_mutations() {
        let mut state = test_state();
        state.active_tab = NavTab::LikedSongs;
        let before_ms = now_epoch_ms();
        state.play_tracks_from(tracks(&["l1", "l2", "l3"]), 0);
        assert_eq!(queue_labels(&state), vec!["liked"; 3]);
        assert!(state.queue_meta.iter().all(|m| m.added_at_ms >= before_ms));

        state.enqueue_tracks_with_source(tracks(&["a1", "a2"]), QueueOrigin::agent(Some("dj")));
        state.play_next_many_with_source(
            tracks(&["n1"]),
            QueueOrigin::agent(Some("  discovery\n")),
            false,
        );
        assert_eq!(
            queue_labels(&state),
            vec!["liked", "agent:discovery", "liked", "liked", "agent:dj", "agent:dj"]
        );
        assert_eq!(state.queue_meta[1].source(), QueueSource::Mcp);

        // Move carries metadata with the track and keeps the index on the
        // playing track.
        assert!(state.move_queue_entry(5, 0));
        assert_eq!(queue_ids(&state), vec!["a2", "l1", "n1", "l2", "l3", "a1"]);
        assert_eq!(queue_labels(&state)[0], "agent:dj");
        assert_eq!(state.queue_index, Some(1));
        assert_eq!(state.current_track().unwrap().video_id, "l1");
        assert!(state.move_queue_entry(1, 4));
        assert_eq!(state.queue_index, Some(4));
        assert_eq!(state.current_track().unwrap().video_id, "l1");
        assert!(!state.move_queue_entry(0, 99));
        state.assert_queue_sources_in_sync();

        // Remove keeps meta aligned.
        state.remove_from_queue(0);
        assert_eq!(queue_ids(&state), vec!["n1", "l2", "l3", "l1", "a1"]);
        assert_eq!(
            queue_labels(&state),
            vec!["agent:discovery", "liked", "liked", "liked", "agent:dj"]
        );
        assert_eq!(state.queue_index, Some(3));

        // Shuffle keeps (track, meta) pairs together.
        let pairs_before: HashSet<(String, String)> = queue_ids(&state)
            .into_iter()
            .zip(queue_labels(&state))
            .collect();
        state.queue_index = Some(0);
        state.sync_current_track_source();
        state.shuffle_enabled = false;
        state.toggle_shuffle();
        let pairs_after: HashSet<(String, String)> = queue_ids(&state)
            .into_iter()
            .zip(queue_labels(&state))
            .collect();
        assert_eq!(pairs_before, pairs_after);
        state.assert_queue_sources_in_sync();

        // UI origin follows the open collection kind.
        state.active_tab = NavTab::Collection;
        state.active_collection_kind = Some(BrowseKind::Album);
        state.play_tracks_from(tracks(&["al1"]), 0);
        assert_eq!(queue_labels(&state), vec!["album"]);
        state.active_tab = NavTab::History;
        state.enqueue_track(make_track("h1", "H1"));
        assert_eq!(queue_labels(&state), vec!["album", "history"]);
    }

    #[test]
    fn agent_set_keeps_playing_track_unless_replace_current() {
        let mut state = test_state();
        state.active_tab = NavTab::Queue;
        state.play_tracks_from(tracks(&["old1", "cur", "old2"]), 1);
        state.playback.status = PlaybackStatus::Playing;
        assert!(state.has_active_current_track());
        let rev = state.queue_revision();

        let outcome = state.agent_set_queue(
            tracks(&["n1", "n2", "n3"]),
            0,
            true,
            QueueOrigin::agent(Some("dj")),
            false,
        );
        assert!(outcome.kept_current);
        assert!(!outcome.deduped_current);
        assert_eq!(outcome.added, 3);
        assert_eq!(queue_ids(&state), vec!["cur", "n1", "n2", "n3"]);
        assert_eq!(state.queue_index, Some(0));
        assert_eq!(state.current_track().unwrap().video_id, "cur");
        assert_eq!(state.playback.status, PlaybackStatus::Playing);
        assert_eq!(
            queue_labels(&state),
            vec!["user", "agent:dj", "agent:dj", "agent:dj"],
            "the kept track keeps its original provenance"
        );
        assert!(state.queue_revision() > rev);
        state.assert_queue_sources_in_sync();

        // start_index places the playing track there; a duplicate of the
        // playing track in the new list is dropped.
        let outcome = state.agent_set_queue(
            tracks(&["p1", "cur", "p2", "p3"]),
            2,
            true,
            QueueOrigin::agent(None),
            false,
        );
        assert!(outcome.kept_current);
        assert!(outcome.deduped_current);
        assert_eq!(outcome.added, 3);
        assert_eq!(queue_ids(&state), vec!["p1", "cur", "p2", "p3"]);
        assert_eq!(state.queue_index, Some(1));

        // Paused also counts as protected.
        state.playback.status = PlaybackStatus::Paused;
        let outcome =
            state.agent_set_queue(tracks(&["q1"]), 0, true, QueueOrigin::agent(None), false);
        assert!(outcome.kept_current);
        assert_eq!(queue_ids(&state), vec!["cur", "q1"]);

        // replace_current replaces the playing track.
        state.playback.status = PlaybackStatus::Playing;
        let outcome =
            state.agent_set_queue(tracks(&["r1", "r2"]), 1, true, QueueOrigin::agent(None), true);
        assert!(!outcome.kept_current);
        assert_eq!(queue_ids(&state), vec!["r1", "r2"]);
        assert_eq!(state.current_track().unwrap().video_id, "r2");

        // Nothing playing: set behaves as before.
        state.playback.status = PlaybackStatus::Stopped;
        let outcome =
            state.agent_set_queue(tracks(&["s1", "s2"]), 5, true, QueueOrigin::agent(None), false);
        assert!(!outcome.kept_current);
        assert_eq!(queue_ids(&state), vec!["s1", "s2"]);
        assert_eq!(state.queue_index, Some(1));
        state.assert_queue_sources_in_sync();
    }

    #[test]
    fn clear_queue_keeping_current_leaves_only_the_playing_track() {
        let mut state = test_state();
        state.active_tab = NavTab::Queue;
        state.play_tracks_from(tracks(&["a", "b", "c", "d"]), 2);
        state.clear_queue_keeping_current(QueueOrigin::agent(Some("dj")));
        assert_eq!(queue_ids(&state), vec!["c"]);
        assert_eq!(state.queue_index, Some(0));
        assert_eq!(queue_labels(&state), vec!["user"]);
        state.assert_queue_sources_in_sync();

        // Current is the last entry: everything before it is dropped too.
        state.enqueue_tracks_with_source(tracks(&["e"]), QueueSource::User);
        state.move_queue_entry(0, 1);
        assert_eq!(state.queue_index, Some(1));
        let rev = state.queue_revision();
        state.clear_queue_keeping_current(QueueOrigin::agent(None));
        assert_eq!(queue_ids(&state), vec!["c"]);
        assert!(state.queue_revision() > rev);
    }

    #[test]
    fn whole_queue_replacements_are_logged_as_session_signals() {
        let mut state = test_state();
        state.active_tab = NavTab::LikedSongs;
        state.play_tracks_from(tracks(&["l1", "l2", "l3"]), 1);
        state.enqueue_tracks_with_source(tracks(&["a1", "a2"]), QueueOrigin::agent(Some("dj")));
        state.active_tab = NavTab::History;
        state.play_tracks_from(tracks(&["h1"]), 0);
        state.set_queue_with_source(tracks(&["s1", "s2"]), 0, true, QueueOrigin::agent(Some("dj")));
        state.clear_upcoming_queue();
        state.clear_entire_queue_with_origin(QueueOrigin::agent(None));
        // Clearing an empty queue logs nothing.
        state.clear_entire_queue();

        let signals = queue_replaced_signals(&state);
        let summary: Vec<(String, String, u64, u64)> = signals
            .iter()
            .map(|sig| {
                let change = sig.queue_change.as_ref().expect("queue_change");
                (
                    sig.reason.clone().unwrap_or_default(),
                    change.origin.clone(),
                    change.new_len,
                    change.prev_len,
                )
            })
            .collect();
        assert_eq!(
            summary,
            vec![
                ("play_tracks".to_string(), "liked".to_string(), 3, 0),
                ("play_tracks".to_string(), "history".to_string(), 1, 5),
                ("set".to_string(), "agent:dj".to_string(), 2, 1),
                ("clear_upcoming".to_string(), "user".to_string(), 1, 2),
                ("clear".to_string(), "agent".to_string(), 0, 1),
            ]
        );
        assert_eq!(signals[0].track.video_id, "l2", "track is the new current");
        assert_eq!(signals[2].queued_by, Some(QueueSource::Mcp));
        assert!(signals[4].track.video_id.is_empty());
        let revisions: Vec<u64> = signals
            .iter()
            .map(|s| s.queue_change.as_ref().unwrap().revision)
            .collect();
        assert!(revisions.windows(2).all(|w| w[0] < w[1]));
    }

}
