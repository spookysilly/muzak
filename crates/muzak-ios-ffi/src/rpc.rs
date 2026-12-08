#![forbid(unsafe_code)]

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, TryLockError};

use muzak_core::artist_match::{
    SearchLikedMatches, canonical_video_id, liked_matches_for_search, liked_songs_for_artist,
    normalize_text,
};
use muzak_core::auth::{
    clear_auth_in, load_auth_from, normalize_auth_user, save_auth_to, validate_cookie,
};
use muzak_core::eq::{EqHandle, EqSettings};
use muzak_core::history::{
    LocalPlayEntry, history_path_in, load_local_history_from, merge_history_sections,
    now_epoch_secs, record_local_play, save_local_history_to, sync_like_in_local_history,
};
use muzak_core::innertube::{InnerTubeClient, WebRemixAudioFormat};
use muzak_core::ios_player::{VisionOsStreamCache, prewarm_visionos_visitor_data_async};
use muzak_core::models::{
    AudioQuality, AuthCredentials, BrowseKind, BrowseSummary, CollectionDetail, HistorySection,
    HomeShelf, MusicProvider, PlaylistPrivacy, SearchFilter, ShareTarget, ShelfItem, Track,
    format_codec_label,
};
use muzak_core::spotify::{SpotifyClient, is_valid_spotify_id};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value, json};

use crate::oauth::{PendingSpotifyOAuth, parse_oauth_callback};
use crate::spotify_stream::{
    PCM_READ_EOF, SPOTIFY_CHANNELS, SPOTIFY_SAMPLE_RATE, SpotifyLoadInfo, SpotifyRingBuffer,
    SpotifyStreamPlayer, clear_active_pcm_reader, clear_active_pcm_reader_if,
    set_active_pcm_reader,
};

static GLOBAL_RUNTIME: Mutex<Option<Arc<IosRuntime>>> = Mutex::new(None);

pub fn init_global(data_dir: &str) -> Result<Value, String> {
    let trimmed = data_dir.trim();
    if trimmed.is_empty() {
        return Err("data_dir cannot be empty.".to_string());
    }
    let runtime = Arc::new(IosRuntime::new_with_global(PathBuf::from(trimmed), true)?);
    let status = runtime.auth_status();
    let previous = {
        let mut guard = lock_unpoison(&GLOBAL_RUNTIME);
        clear_active_pcm_reader();
        guard.replace(runtime)
    };
    if let Some(prev) = previous {
        prev.shutdown();
    }
    serde_json::to_value(status).map_err(|err| format!("Failed to serialize auth status: {err}"))
}

pub fn shutdown_global() {
    let existing = {
        let mut guard = lock_unpoison(&GLOBAL_RUNTIME);
        clear_active_pcm_reader();
        guard.take()
    };
    if let Some(runtime) = existing {
        runtime.shutdown();
    }
}

pub fn get_global_runtime() -> Result<Arc<IosRuntime>, String> {
    lock_unpoison(&GLOBAL_RUNTIME)
        .as_ref()
        .cloned()
        .ok_or_else(|| "Muzak iOS runtime is not initialized. Call muzak_ios_init first.".to_string())
}

pub fn call_global_json(req_json: &str) -> String {
    match get_global_runtime() {
        Ok(runtime) => runtime.handle_json_request(req_json),
        Err(err) => serialize_error_envelope(&err),
    }
}

pub fn serialize_ok_envelope<T: Serialize>(result: &T) -> String {
    match serde_json::to_value(result) {
        Ok(val) => serde_json::to_string(&json!({ "ok": true, "result": val }))
            .unwrap_or_else(|err| serialize_error_envelope(&format!("Serialization failed: {err}"))),
        Err(err) => serialize_error_envelope(&format!("Serialization failed: {err}")),
    }
}

pub fn serialize_error_envelope(error: &str) -> String {
    serde_json::to_string(&json!({ "ok": false, "error": error }))
        .unwrap_or_else(|_| r#"{"ok":false,"error":"Internal JSON serialization error."}"#.to_string())
}

struct YtmState {
    client: InnerTubeClient,
    creds: Option<AuthCredentials>,
}

struct LikedCacheInner {
    tracks: Vec<Track>,
    loaded: bool,
    refreshed_this_session: bool,
    refreshing_gen: Option<u64>,
    auth_gen: u64,
    mutation_seq: u64,
    active_fetches: usize,
    pending_overrides: HashMap<String, (u64, Option<Track>)>,
}

struct LikedCacheStore {
    inner: Mutex<LikedCacheInner>,
    path: PathBuf,
}

impl LikedCacheStore {
    fn new(path: PathBuf, hydrate: bool) -> Arc<Self> {
        let (initial_tracks, is_loaded) = if hydrate {
            match load_liked_cache(&path) {
                Some(tracks) => (tracks, true),
                None => (Vec::new(), false),
            }
        } else {
            (Vec::new(), false)
        };
        Arc::new(Self {
            inner: Mutex::new(LikedCacheInner {
                tracks: initial_tracks,
                loaded: is_loaded,
                refreshed_this_session: false,
                refreshing_gen: None,
                auth_gen: 0,
                mutation_seq: 0,
                active_fetches: 0,
                pending_overrides: HashMap::new(),
            }),
            path,
        })
    }

    #[cfg(test)]
    fn is_loaded(&self) -> bool {
        lock_unpoison(&self.inner).loaded
    }

    fn auth_gen(&self) -> u64 {
        lock_unpoison(&self.inner).auth_gen
    }

    fn snapshot(&self) -> Vec<Track> {
        lock_unpoison(&self.inner).tracks.clone()
    }

    fn snapshot_if_loaded(&self) -> Option<Vec<Track>> {
        let inner = lock_unpoison(&self.inner);
        if !inner.loaded {
            return None;
        }
        Some(inner.tracks.clone())
    }

    fn begin_fetch(self: &Arc<Self>) -> LikedFetchGuard {
        let mut inner = lock_unpoison(&self.inner);
        inner.active_fetches += 1;
        LikedFetchGuard {
            store: Arc::clone(self),
            auth_gen: inner.auth_gen,
            started_mutation_seq: inner.mutation_seq,
        }
    }

    fn try_begin_refresh(
        self: &Arc<Self>,
    ) -> Option<(LikedFetchGuard, LikedRefreshResetGuard)> {
        let mut inner = lock_unpoison(&self.inner);
        if inner.refreshed_this_session || inner.refreshing_gen == Some(inner.auth_gen) {
            return None;
        }
        let auth_gen = inner.auth_gen;
        let started_mutation_seq = inner.mutation_seq;
        inner.refreshing_gen = Some(auth_gen);
        inner.active_fetches += 1;
        Some((
            LikedFetchGuard {
                store: Arc::clone(self),
                auth_gen,
                started_mutation_seq,
            },
            LikedRefreshResetGuard {
                store: Arc::clone(self),
                expected_auth_gen: auth_gen,
            },
        ))
    }

    fn invalidate(&self) {
        let mut inner = lock_unpoison(&self.inner);
        inner.auth_gen = inner.auth_gen.wrapping_add(1);
        inner.tracks.clear();
        inner.pending_overrides.clear();
        inner.active_fetches = 0;
        inner.loaded = false;
        inner.refreshed_this_session = false;
        inner.refreshing_gen = None;
        let _ = fs::remove_file(&self.path);
    }

    fn store_if_current_merged(
        &self,
        expected_auth_gen: u64,
        started_mutation_seq: u64,
        mut new_tracks: Vec<Track>,
    ) -> Option<Vec<Track>> {
        let mut inner = lock_unpoison(&self.inner);
        if inner.auth_gen != expected_auth_gen {
            return None;
        }
        let mut overrides: Vec<(u64, &str, Option<&Track>)> = inner
            .pending_overrides
            .iter()
            .filter(|(_, (seq, _))| *seq > started_mutation_seq)
            .map(|(canonical_id, (seq, track))| (*seq, canonical_id.as_str(), track.as_ref()))
            .collect();
        overrides.sort_by_key(|(seq, _, _)| *seq);
        for (_, canonical_id, override_track) in overrides {
            new_tracks.retain(|existing| canonical_video_id(existing) != canonical_id);
            if let Some(track) = override_track {
                new_tracks.insert(0, track.clone());
            }
        }
        inner.tracks = new_tracks.clone();
        inner.loaded = true;
        inner.refreshed_this_session = true;
        let _ = save_liked_cache(&self.path, &inner.tracks);
        Some(new_tracks)
    }

    fn store_if_current(
        &self,
        expected_auth_gen: u64,
        started_mutation_seq: u64,
        new_tracks: Vec<Track>,
    ) -> bool {
        self.store_if_current_merged(expected_auth_gen, started_mutation_seq, new_tracks)
            .is_some()
    }

    fn apply_toggle_like(
        &self,
        expected_auth_gen: u64,
        track: &Track,
        target_canonical: &str,
        liked: bool,
    ) {
        let mut inner = lock_unpoison(&self.inner);
        if inner.auth_gen != expected_auth_gen {
            return;
        }
        inner.mutation_seq = inner.mutation_seq.wrapping_add(1);
        let seq = inner.mutation_seq;
        inner.tracks.retain(|existing| {
            !(existing.provider == track.provider
                && canonical_video_id(existing) == target_canonical)
        });
        if liked {
            inner.tracks.insert(0, track.clone());
        }
        if inner.active_fetches > 0 {
            inner.pending_overrides.insert(
                target_canonical.to_string(),
                (seq, if liked { Some(track.clone()) } else { None }),
            );
        }
        if inner.loaded {
            let _ = save_liked_cache(&self.path, &inner.tracks);
        }
    }
}

struct LikedFetchGuard {
    store: Arc<LikedCacheStore>,
    auth_gen: u64,
    started_mutation_seq: u64,
}

impl LikedFetchGuard {
    fn auth_gen(&self) -> u64 {
        self.auth_gen
    }

    fn started_mutation_seq(&self) -> u64 {
        self.started_mutation_seq
    }
}

impl Drop for LikedFetchGuard {
    fn drop(&mut self) {
        let mut inner = lock_unpoison(&self.store.inner);
        if inner.auth_gen == self.auth_gen {
            inner.active_fetches = inner.active_fetches.saturating_sub(1);
            if inner.active_fetches == 0 {
                inner.pending_overrides.clear();
            }
        }
    }
}

struct LikedRefreshResetGuard {
    store: Arc<LikedCacheStore>,
    expected_auth_gen: u64,
}

impl Drop for LikedRefreshResetGuard {
    fn drop(&mut self) {
        let mut inner = lock_unpoison(&self.store.inner);
        if inner.refreshing_gen == Some(self.expected_auth_gen) {
            inner.refreshing_gen = None;
        }
    }
}

pub struct IosRuntime {
    data_dir: PathBuf,
    is_global: bool,
    is_shutdown: Arc<AtomicBool>,
    spotify_load_gen: AtomicU64,
    ytm_state: Mutex<YtmState>,
    spotify_client: Arc<SpotifyClient>,
    liked_ytm: Arc<LikedCacheStore>,
    liked_spotify: Arc<LikedCacheStore>,
    stream_cache: Arc<VisionOsStreamCache>,
    local_history: Mutex<Vec<LocalPlayEntry>>,
    eq_handle: EqHandle,
    eq_save_lock: Mutex<()>,
    oauth_state: Mutex<Option<PendingSpotifyOAuth>>,
    spotify_stream: Mutex<Option<Arc<SpotifyStreamPlayer>>>,
    pcm_reader: Mutex<Option<Arc<SpotifyRingBuffer>>>,
    tokio_rt: tokio::runtime::Runtime,
}

impl IosRuntime {
    pub fn new(data_dir: PathBuf) -> Result<Self, String> {
        Self::new_with_global(data_dir, false)
    }

    #[cfg(test)]
    fn new_with_stream_cache(
        data_dir: PathBuf,
        stream_cache: Arc<VisionOsStreamCache>,
    ) -> Result<Self, String> {
        Self::new_internal(data_dir, false, stream_cache)
    }

    fn new_with_global(data_dir: PathBuf, is_global: bool) -> Result<Self, String> {
        Self::new_internal(data_dir, is_global, VisionOsStreamCache::new())
    }

    fn new_internal(
        data_dir: PathBuf,
        is_global: bool,
        stream_cache: Arc<VisionOsStreamCache>,
    ) -> Result<Self, String> {
        fs::create_dir_all(&data_dir).map_err(|err| {
            format!(
                "Failed to create data directory {}: {err}",
                data_dir.display()
            )
        })?;

        let tokio_rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .map_err(|err| format!("Failed to initialize Tokio runtime: {err}"))?;

        let ytm_creds = load_auth_from(&data_dir);
        let ytm_client = InnerTubeClient::new(ytm_creds.clone());
        let spotify_client = Arc::new(SpotifyClient::with_config_dir(&data_dir));
        let liked_ytm = LikedCacheStore::new(
            liked_cache_path_in(&data_dir, MusicProvider::YouTubeMusic),
            ytm_client.is_authenticated(),
        );
        let liked_spotify = LikedCacheStore::new(
            liked_cache_path_in(&data_dir, MusicProvider::Spotify),
            spotify_client.is_authenticated(),
        );
        let local_history = load_local_history_from(&history_path_in(&data_dir));
        let initial_eq = load_eq_settings(&data_dir);

        if is_global {
            prewarm_visionos_visitor_data_async();
        }

        Ok(Self {
            data_dir,
            is_global,
            is_shutdown: Arc::new(AtomicBool::new(false)),
            spotify_load_gen: AtomicU64::new(0),
            ytm_state: Mutex::new(YtmState {
                client: ytm_client,
                creds: ytm_creds,
            }),
            spotify_client,
            liked_ytm,
            liked_spotify,
            stream_cache,
            local_history: Mutex::new(local_history),
            eq_handle: EqHandle::new(initial_eq),
            eq_save_lock: Mutex::new(()),
            oauth_state: Mutex::new(None),
            spotify_stream: Mutex::new(None),
            pcm_reader: Mutex::new(None),
            tokio_rt,
        })
    }

    pub fn shutdown(&self) {
        self.is_shutdown.store(true, Ordering::SeqCst);
        self.stream_cache.shutdown();
        self.spotify_stop();
        let pending = lock_unpoison(&self.oauth_state).take();
        if let Some(mut pending) = pending {
            pending.stop_listener();
        }
        self.spotify_client.cancel_sign_in();
    }

    pub fn handle_json_request(&self, req_json: &str) -> String {
        let req: RpcRequest = match serde_json::from_str(req_json) {
            Ok(req) => req,
            Err(err) => return serialize_error_envelope(&format!("Invalid JSON request: {err}")),
        };
        let params = match req.params {
            None | Some(Value::Null) => Value::Object(Map::new()),
            Some(val) => val,
        };
        match self.dispatch(&req.method, params) {
            Ok(result) => serialize_ok_envelope(&result),
            Err(err) => serialize_error_envelope(&err),
        }
    }

    pub fn dispatch(&self, method: &str, params: Value) -> Result<Value, String> {
        match method {
            "auth_status" => to_json(self.auth_status()),
            "ytm_set_cookies" => {
                let p: YtmSetCookiesParams = parse_params(params)?;
                to_json(self.ytm_set_cookies(p)?)
            }
            "ytm_sign_out" => to_json(self.ytm_sign_out()?),
            "spotify_start_oauth" => {
                let p: SpotifyStartOAuthParams = parse_params(params)?;
                to_json(self.spotify_start_oauth(p)?)
            }
            "spotify_complete_oauth" => {
                let p: SpotifyCompleteOAuthParams = parse_params(params)?;
                to_json(self.spotify_complete_oauth(p)?)
            }
            "spotify_sign_out" => to_json(self.spotify_sign_out()?),
            "get_home" => {
                let p: ProviderParams = parse_params(params)?;
                to_json(self.get_home(p.provider)?)
            }
            "search" => {
                let p: SearchParams = parse_params(params)?;
                to_json(self.search(p)?)
            }
            "get_library" => {
                let p: ProviderParams = parse_params(params)?;
                to_json(self.get_library(p.provider)?)
            }
            "get_history" => {
                let p: ProviderParams = parse_params(params)?;
                to_json(self.get_history(p.provider))
            }
            "browse_collection" => {
                let p: BrowseCollectionParams = parse_params(params)?;
                to_json(self.browse_collection(p)?)
            }
            "load_more_artist_tracks" => {
                let p: LoadMoreArtistTracksParams = parse_params(params)?;
                to_json(self.load_more_artist_tracks(p)?)
            }
            "get_up_next" => {
                let p: GetUpNextParams = parse_params(params)?;
                to_json(self.get_up_next(p)?)
            }
            "toggle_like" => {
                let p: ToggleLikeParams = parse_params(params)?;
                to_json(self.toggle_like(p)?)
            }
            "create_playlist" => {
                let p: CreatePlaylistParams = parse_params(params)?;
                to_json(self.create_playlist(p)?)
            }
            "add_to_playlist" => {
                let p: AddToPlaylistParams = parse_params(params)?;
                to_json(self.add_to_playlist(p)?)
            }
            "remove_from_playlist" => {
                let p: RemoveFromPlaylistParams = parse_params(params)?;
                to_json(self.remove_from_playlist(p)?)
            }
            "record_history" => {
                let p: RecordHistoryParams = parse_params(params)?;
                to_json(self.record_history(p.track)?)
            }
            "resolve_stream" => {
                let p: ResolveStreamParams = parse_params(params)?;
                self.resolve_stream(p)
            }
            "ytm_premium_format" => {
                let p: YtmPremiumFormatParams = parse_params(params)?;
                to_json(self.ytm_premium_format(p)?)
            }
            "prewarm_streams" => {
                let p: PrewarmStreamsParams = parse_params(params)?;
                to_json(self.prewarm_streams(p))
            }
            "get_eq" => to_json(self.eq_handle.get()),
            "set_eq" => {
                let settings: EqSettings = parse_params(params)?;
                to_json(self.set_eq(settings)?)
            }
            "share_url" => {
                let p: ShareUrlParams = parse_params(params)?;
                to_json(self.share_url(p))
            }
            other => Err(format!("Unknown RPC method: '{other}'")),
        }
    }

    pub fn spotify_load(
        &self,
        track_id: &str,
        quality: Option<&str>,
        start_position_ms: u32,
    ) -> Result<SpotifyLoadInfo, String> {
        if self.is_shutdown.load(Ordering::Acquire) {
            return Err("Muzak iOS runtime has been shut down.".to_string());
        }
        let load_gen = self.spotify_load_gen.fetch_add(1, Ordering::AcqRel) + 1;
        self.stop_current_spotify_stream();

        let parsed_quality = quality
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .and_then(AudioQuality::parse)
            .unwrap_or(AudioQuality::Best);

        let (stream, info) = SpotifyStreamPlayer::load(
            &self.spotify_client,
            self.tokio_rt.handle(),
            track_id,
            parsed_quality,
            start_position_ms,
        )?;

        let previous = {
            let mut guard = lock_unpoison(&self.spotify_stream);
            if self.is_shutdown.load(Ordering::Acquire)
                || self.spotify_load_gen.load(Ordering::Acquire) != load_gen
            {
                drop(guard);
                stream.stop();
                return Err("Spotify load was superseded or runtime shut down.".to_string());
            }
            let ring = stream.ring();
            self.install_pcm_reader(ring);
            guard.replace(stream)
        };
        if let Some(prev) = previous {
            prev.stop();
        }
        Ok(info)
    }

    pub fn spotify_read_pcm(&self, out: &mut [f32]) -> i32 {
        if out.is_empty() {
            return 0;
        }
        let guard = match self.pcm_reader.try_lock() {
            Ok(guard) => guard,
            Err(TryLockError::Poisoned(err)) => err.into_inner(),
            Err(TryLockError::WouldBlock) => return 0,
        };
        match guard.as_ref() {
            Some(ring) => ring.read_nonblocking(out),
            None => PCM_READ_EOF,
        }
    }

    pub fn spotify_seek(&self, position_ms: u32) -> bool {
        let stream = lock_unpoison(&self.spotify_stream).clone();
        match stream {
            Some(player) => player.seek(position_ms),
            None => false,
        }
    }

    pub fn spotify_set_paused(&self, paused: bool) {
        let stream = lock_unpoison(&self.spotify_stream).clone();
        if let Some(player) = stream {
            player.set_paused(paused);
        }
    }

    pub fn spotify_stop(&self) {
        self.spotify_load_gen.fetch_add(1, Ordering::AcqRel);
        self.stop_current_spotify_stream();
    }

    fn stop_current_spotify_stream(&self) {
        let existing = {
            let mut guard = lock_unpoison(&self.spotify_stream);
            let existing = guard.take();
            if let Some(ref player) = existing {
                self.clear_pcm_reader_if(&player.ring());
            } else {
                self.clear_local_pcm_reader();
            }
            existing
        };
        if let Some(player) = existing {
            player.stop();
        }
    }

    fn install_pcm_reader(&self, ring: Arc<SpotifyRingBuffer>) {
        if self.is_global {
            set_active_pcm_reader(Arc::clone(&ring));
        }
        let previous = lock_unpoison(&self.pcm_reader).replace(ring);
        drop(previous);
    }

    fn clear_pcm_reader_if(&self, ring: &Arc<SpotifyRingBuffer>) {
        if self.is_global {
            clear_active_pcm_reader_if(ring);
        }
        let previous = {
            let mut guard = lock_unpoison(&self.pcm_reader);
            if guard.as_ref().is_some_and(|active| Arc::ptr_eq(active, ring)) {
                guard.take()
            } else {
                None
            }
        };
        drop(previous);
    }

    fn clear_local_pcm_reader(&self) {
        let previous = lock_unpoison(&self.pcm_reader).take();
        drop(previous);
    }

    pub fn spotify_duration_ms(&self) -> u32 {
        let stream = lock_unpoison(&self.spotify_stream).clone();
        stream.map_or(0, |player| player.duration_ms())
    }

    fn ytm_client_clone(&self) -> InnerTubeClient {
        lock_unpoison(&self.ytm_state).client.clone()
    }

    fn auth_status(&self) -> AuthStatusResult {
        let (ytm_authenticated, account_label, auth_user) = {
            let guard = lock_unpoison(&self.ytm_state);
            let authenticated = guard.client.is_authenticated();
            let (label, user) = match guard.creds.as_ref() {
                Some(creds) => (creds.account_label.clone(), creds.auth_user.clone()),
                None => (None, None),
            };
            (authenticated, label, user)
        };

        AuthStatusResult {
            ytm: YtmAuthStatus {
                authenticated: ytm_authenticated,
                account_label,
                auth_user,
            },
            spotify: SpotifyAuthStatus {
                authenticated: self.spotify_client.is_authenticated(),
                account_label: self.spotify_client.account_label(),
            },
        }
    }

    fn ytm_set_cookies(&self, params: YtmSetCookiesParams) -> Result<AuthStatusResult, String> {
        let cleaned_cookie = validate_cookie(&params.cookie)?;
        let account_label = params
            .account_label
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let explicit_auth_user = params
            .auth_user
            .as_deref()
            .and_then(normalize_auth_user)
            .map(ToOwned::to_owned);

        let mut creds = AuthCredentials {
            cookie: cleaned_cookie,
            account_label,
            auth_user: explicit_auth_user.clone(),
        };

        if explicit_auth_user.is_none() {
            let probe_client = InnerTubeClient::new(Some(creds.clone()));
            creds.auth_user = probe_client.resolve_auth_user();
        }

        save_auth_to(&self.data_dir, &creds)?;

        let new_client = InnerTubeClient::new(Some(creds.clone()));
        {
            let mut state = lock_unpoison(&self.ytm_state);
            state.client = new_client;
            state.creds = Some(creds);
        }
        self.invalidate_liked_cache(MusicProvider::YouTubeMusic);

        Ok(self.auth_status())
    }

    fn ytm_sign_out(&self) -> Result<AuthStatusResult, String> {
        clear_auth_in(&self.data_dir)?;
        {
            let mut state = lock_unpoison(&self.ytm_state);
            state.client = InnerTubeClient::new(None);
            state.creds = None;
        }
        self.invalidate_liked_cache(MusicProvider::YouTubeMusic);
        Ok(self.auth_status())
    }

    fn spotify_start_oauth(
        &self,
        params: SpotifyStartOAuthParams,
    ) -> Result<crate::oauth::SpotifyOAuthStartResult, String> {
        // Stop any existing loopback listener first so port 8898 is free before re-binding.
        let previous = lock_unpoison(&self.oauth_state).take();
        if let Some(mut previous) = previous {
            previous.stop_listener();
        }

        let (pending, start_result) = PendingSpotifyOAuth::start(params.redirect_uri.as_deref())?;
        let replaced = lock_unpoison(&self.oauth_state).replace(pending);
        if let Some(mut replaced) = replaced {
            replaced.stop_listener();
        }
        Ok(start_result)
    }

    fn spotify_complete_oauth(
        &self,
        params: SpotifyCompleteOAuthParams,
    ) -> Result<AuthStatusResult, String> {
        let parsed = parse_oauth_callback(
            params.callback_url.as_deref(),
            params.code.as_deref(),
            params.state.as_deref(),
        )?;

        let (client_id, redirect_uri, code_verifier, expected_state) = {
            let guard = lock_unpoison(&self.oauth_state);
            let pending = guard.as_ref().ok_or_else(|| {
                "No pending Spotify OAuth flow. Call spotify_start_oauth first.".to_string()
            })?;
            (
                pending.client_id.clone(),
                pending.redirect_uri.clone(),
                pending.code_verifier.clone(),
                pending.state.clone(),
            )
        };

        if parsed.state.as_deref() != Some(expected_state.as_str()) {
            return Err("Spotify OAuth state missing or mismatched.".to_string());
        }

        let _summary = self.spotify_client.complete_oauth_code_sign_in(
            &client_id,
            &redirect_uri,
            &parsed.code,
            &code_verifier,
        )?;

        let completed = {
            let mut guard = lock_unpoison(&self.oauth_state);
            if guard
                .as_ref()
                .is_some_and(|pending| pending.state == expected_state)
            {
                guard.take()
            } else {
                None
            }
        };
        if let Some(mut pending) = completed {
            pending.stop_listener();
        }
        self.invalidate_liked_cache(MusicProvider::Spotify);

        Ok(self.auth_status())
    }

    fn spotify_sign_out(&self) -> Result<AuthStatusResult, String> {
        self.spotify_stop();
        let pending = lock_unpoison(&self.oauth_state).take();
        if let Some(mut pending) = pending {
            pending.stop_listener();
        }
        self.spotify_client.sign_out_spotify()?;
        self.invalidate_liked_cache(MusicProvider::Spotify);
        Ok(self.auth_status())
    }

    fn get_home(&self, provider: MusicProvider) -> Result<GetHomeResult, String> {
        let mut shelves = match provider {
            MusicProvider::YouTubeMusic => self.ytm_client_clone().fetch_home()?,
            MusicProvider::Spotify => self.spotify_client.fetch_home()?,
        };
        if let Some(lookup) = self.liked_lookup_if_loaded(provider) {
            for shelf in &mut shelves {
                for item in &mut shelf.items {
                    if let ShelfItem::Track(track) = item {
                        track.is_liked = lookup.contains(track);
                    }
                }
            }
        }
        Ok(GetHomeResult { shelves })
    }

    fn search(&self, params: SearchParams) -> Result<SearchResponse, String> {
        let (filter, filter_name) = parse_search_filter(params.filter.as_deref())?;
        let mut results = match params.provider {
            MusicProvider::YouTubeMusic => self.ytm_client_clone().search(&params.query, filter)?,
            MusicProvider::Spotify => self.spotify_client.search(&params.query, filter)?,
        };

        self.trigger_liked_cache_refresh_if_needed(params.provider);

        let cached_liked = self.snapshot_liked_cache(params.provider);
        let liked_matches = liked_matches_for_search(&cached_liked, &results);

        if let Some(lookup) = self.liked_lookup_if_loaded(params.provider) {
            for track in &mut results.songs {
                track.is_liked = lookup.contains(track);
            }
            if let Some(ShelfItem::Track(ref mut track)) = results.top_result {
                track.is_liked = lookup.contains(track);
            }
        }

        Ok(SearchResponse {
            query: results.query,
            filter: filter_name.to_string(),
            top_result: results.top_result,
            songs: results.songs,
            albums: results.albums,
            artists: results.artists,
            playlists: results.playlists,
            liked_matches,
        })
    }

    fn get_library(&self, provider: MusicProvider) -> Result<GetLibraryResult, String> {
        let fetch_guard = self.liked_store(provider).begin_fetch();
        let mut library = match provider {
            MusicProvider::YouTubeMusic => self.ytm_client_clone().fetch_library()?,
            MusicProvider::Spotify => self.spotify_client.fetch_library()?,
        };
        if let Some(merged_liked_songs) = self.liked_store(provider).store_if_current_merged(
            fetch_guard.auth_gen(),
            fetch_guard.started_mutation_seq(),
            library.liked_songs.clone(),
        ) {
            library.liked_songs = merged_liked_songs;
        }
        drop(fetch_guard);
        Ok(GetLibraryResult {
            liked_songs: library.liked_songs,
            playlists: library.playlists,
            albums: library.albums,
            artists: library.artists,
        })
    }

    fn get_history(&self, provider: MusicProvider) -> GetHistoryResult {
        let cloud_sections = match provider {
            MusicProvider::YouTubeMusic => {
                let client = self.ytm_client_clone();
                if client.is_authenticated() {
                    client.fetch_history().unwrap_or_default()
                } else {
                    Vec::new()
                }
            }
            MusicProvider::Spotify => {
                if self.spotify_client.is_authenticated() {
                    self.spotify_client.fetch_history().unwrap_or_default()
                } else {
                    Vec::new()
                }
            }
        };

        let local_filtered: Vec<LocalPlayEntry> = {
            let guard = lock_unpoison(&self.local_history);
            guard
                .iter()
                .filter(|entry| entry.track.provider == provider)
                .cloned()
                .collect()
        };

        let mut sections = merge_history_sections(&local_filtered, &cloud_sections, now_epoch_secs());
        if let Some(lookup) = self.liked_lookup_if_loaded(provider) {
            for section in &mut sections {
                for track in &mut section.tracks {
                    track.is_liked = lookup.contains(track);
                }
            }
        }

        GetHistoryResult { sections }
    }

    fn browse_collection(
        &self,
        params: BrowseCollectionParams,
    ) -> Result<BrowseCollectionResult, String> {
        let mut detail = match params.provider {
            MusicProvider::YouTubeMusic => self
                .ytm_client_clone()
                .browse_collection(&params.browse_id)?,
            MusicProvider::Spotify => self
                .spotify_client
                .browse_collection(&params.browse_id, params.kind.unwrap_or(BrowseKind::Album))?,
        };

        self.trigger_liked_cache_refresh_if_needed(params.provider);

        if let Some(lookup) = self.liked_lookup_if_loaded(params.provider) {
            for track in &mut detail.tracks {
                track.is_liked = lookup.contains(track);
            }
        }

        let liked_songs = if detail.kind == BrowseKind::Artist {
            let cached = self.snapshot_liked_cache(params.provider);
            liked_songs_for_artist(
                &cached,
                Some((detail.provider, detail.browse_id.as_str())),
                &detail.title,
            )
        } else {
            Vec::new()
        };

        Ok(BrowseCollectionResult {
            detail,
            liked_songs,
        })
    }

    fn load_more_artist_tracks(
        &self,
        params: LoadMoreArtistTracksParams,
    ) -> Result<TracksResult, String> {
        let mut detail = match params.provider {
            MusicProvider::YouTubeMusic => self
                .ytm_client_clone()
                .browse_collection(&params.browse_id)?,
            MusicProvider::Spotify => self
                .spotify_client
                .browse_collection(&params.browse_id, BrowseKind::Artist)?,
        };

        if let Some(lookup) = self.liked_lookup_if_loaded(params.provider) {
            for track in &mut detail.tracks {
                track.is_liked = lookup.contains(track);
            }
        }

        Ok(TracksResult {
            tracks: detail.tracks,
        })
    }

    fn get_up_next(&self, params: GetUpNextParams) -> Result<TracksResult, String> {
        let mut tracks = match params.provider {
            MusicProvider::YouTubeMusic => self
                .ytm_client_clone()
                .fetch_up_next(&params.video_id, params.playlist_id.as_deref())?,
            MusicProvider::Spotify => self.spotify_client.fetch_up_next(&params.video_id)?,
        };

        if let Some(lookup) = self.liked_lookup_if_loaded(params.provider) {
            for track in &mut tracks {
                track.is_liked = lookup.contains(track);
            }
        }

        Ok(TracksResult { tracks })
    }

    fn toggle_like(&self, params: ToggleLikeParams) -> Result<ToggleLikeResult, String> {
        let mut track = params.track;
        let liked = params.liked;
        let auth_gen = self.auth_gen(track.provider);

        match track.provider {
            MusicProvider::YouTubeMusic => {
                self.ytm_client_clone().set_like(&track.video_id, liked)?;
            }
            MusicProvider::Spotify => {
                self.spotify_client.set_like(&track.video_id, liked)?;
            }
        }

        track.is_liked = liked;
        let target_canonical = canonical_video_id(&track).to_string();

        self.liked_store(track.provider)
            .apply_toggle_like(auth_gen, &track, &target_canonical, liked);

        {
            let mut history = lock_unpoison(&self.local_history);
            let changed_raw =
                sync_like_in_local_history(&mut history, track.provider, &track.video_id, liked);
            let changed_canonical = if target_canonical != track.video_id {
                sync_like_in_local_history(&mut history, track.provider, &target_canonical, liked)
            } else {
                false
            };
            if changed_raw || changed_canonical {
                let _ = save_local_history_to(&history_path_in(&self.data_dir), &history);
            }
        }

        Ok(ToggleLikeResult { liked })
    }

    fn create_playlist(&self, params: CreatePlaylistParams) -> Result<CreatePlaylistResult, String> {
        let description = params.description.as_deref().unwrap_or_default();
        let playlist = match params.provider {
            MusicProvider::YouTubeMusic => self.ytm_client_clone().create_playlist(
                &params.title,
                description,
                params.privacy,
                &params.video_ids,
            )?,
            MusicProvider::Spotify => self.spotify_client.create_playlist(
                &params.title,
                description,
                params.privacy.is_spotify_public(),
                &params.video_ids,
            )?,
        };
        Ok(CreatePlaylistResult { playlist })
    }

    fn add_to_playlist(&self, params: AddToPlaylistParams) -> Result<AddToPlaylistResult, String> {
        let added = match params.provider {
            MusicProvider::YouTubeMusic => self
                .ytm_client_clone()
                .add_to_playlist(&params.playlist_id, &params.video_ids)?,
            MusicProvider::Spotify => self
                .spotify_client
                .add_to_playlist(&params.playlist_id, &params.video_ids)?,
        };
        Ok(AddToPlaylistResult { added })
    }

    fn remove_from_playlist(
        &self,
        params: RemoveFromPlaylistParams,
    ) -> Result<RemoveFromPlaylistResult, String> {
        let removed = match params.provider {
            MusicProvider::YouTubeMusic => {
                let pairs: Vec<(String, String)> = params
                    .items
                    .into_iter()
                    .map(|item| (item.video_id, item.set_video_id.unwrap_or_default()))
                    .collect();
                self.ytm_client_clone()
                    .remove_from_playlist(&params.playlist_id, &pairs)?
            }
            MusicProvider::Spotify => {
                let ids: Vec<String> = params
                    .items
                    .into_iter()
                    .map(|item| item.video_id)
                    .collect();
                self.spotify_client
                    .remove_from_playlist(&params.playlist_id, &ids)?
            }
        };
        Ok(RemoveFromPlaylistResult { removed })
    }

    fn record_history(&self, track: Track) -> Result<RecordHistoryResult, String> {
        let mut history = lock_unpoison(&self.local_history);
        record_local_play(&mut history, track, now_epoch_secs());
        save_local_history_to(&history_path_in(&self.data_dir), &history)?;
        Ok(RecordHistoryResult { recorded: true })
    }

    fn resolve_stream(&self, params: ResolveStreamParams) -> Result<Value, String> {
        let track = params.track;
        let quality = params.quality;

        match track.provider {
            MusicProvider::YouTubeMusic => {
                let stream = self.stream_cache.resolve(
                    &track.video_id,
                    quality,
                    params.bypass_cache,
                )?;
                let codec = if stream.codec.eq_ignore_ascii_case("HE-AAC") {
                    "HE-AAC".to_string()
                } else {
                    format_codec_label(&stream.codec).unwrap_or_else(|| stream.codec.clone())
                };
                let duration_secs = stream.duration_secs.or(track.duration_secs);
                Ok(json!({
                    "kind": "http",
                    "url": stream.url,
                    "fallback_url": stream.fallback_url,
                    "user_agent": stream.user_agent,
                    "codec": codec,
                    "bitrate_kbps": stream.bitrate_kbps,
                    "duration_secs": duration_secs,
                    "ext": stream.ext,
                }))
            }
            MusicProvider::Spotify => {
                if !self.spotify_client.is_authenticated() {
                    return Err("Sign in to Spotify to play Spotify tracks.".to_string());
                }
                let id = canonical_video_id(&track);
                if !is_valid_spotify_id(id) {
                    return Err("Invalid Spotify track ID.".to_string());
                }
                let bitrate_kbps: u32 = match quality {
                    AudioQuality::Best => 320,
                    AudioQuality::High => 160,
                    AudioQuality::Standard => 96,
                };
                Ok(json!({
                    "kind": "spotify_pcm",
                    "track_id": id,
                    "sample_rate": SPOTIFY_SAMPLE_RATE,
                    "channels": SPOTIFY_CHANNELS,
                    "codec": "Vorbis",
                    "bitrate_kbps": bitrate_kbps,
                    "duration_secs": track.duration_secs,
                }))
            }
        }
    }

    fn prewarm_streams(&self, params: PrewarmStreamsParams) -> PrewarmStreamsResult {
        if self.is_shutdown.load(Ordering::Acquire) {
            return PrewarmStreamsResult { queued: 0 };
        }
        let queued = self
            .stream_cache
            .enqueue_prewarm(params.video_ids, params.quality);
        PrewarmStreamsResult { queued }
    }

    fn ytm_premium_format(
        &self,
        params: YtmPremiumFormatParams,
    ) -> Result<WebRemixAudioFormat, String> {
        let trimmed = params.video_id.trim();
        if trimmed.is_empty() {
            return Err("video_id cannot be empty.".to_string());
        }
        self.ytm_client_clone().fetch_web_remix_audio_format(
            trimmed,
            params.quality,
            params.signature_timestamp,
        )
    }

    fn set_eq(&self, settings: EqSettings) -> Result<EqSettings, String> {
        let norm = settings.normalized();
        let _save_guard = lock_unpoison(&self.eq_save_lock);
        self.eq_handle.set(norm.clone());
        save_eq_settings(&self.data_dir, &norm)?;
        Ok(norm)
    }

    fn share_url(&self, params: ShareUrlParams) -> ShareUrlResult {
        let url = if let Some(track) = params.track {
            ShareTarget::from_track(&track).share_url()
        } else if let Some(browse) = params.browse {
            ShareTarget::from_browse(&browse).share_url()
        } else {
            None
        };
        ShareUrlResult { url }
    }

    fn liked_store(&self, provider: MusicProvider) -> &Arc<LikedCacheStore> {
        match provider {
            MusicProvider::YouTubeMusic => &self.liked_ytm,
            MusicProvider::Spotify => &self.liked_spotify,
        }
    }

    #[cfg(test)]
    fn is_liked_loaded(&self, provider: MusicProvider) -> bool {
        self.liked_store(provider).is_loaded()
    }

    fn snapshot_liked_cache(&self, provider: MusicProvider) -> Vec<Track> {
        self.liked_store(provider).snapshot()
    }

    fn auth_gen(&self, provider: MusicProvider) -> u64 {
        self.liked_store(provider).auth_gen()
    }

    fn invalidate_liked_cache(&self, provider: MusicProvider) {
        self.liked_store(provider).invalidate();
    }

    #[cfg(test)]
    fn store_liked_cache_if_current(
        &self,
        provider: MusicProvider,
        expected_auth_gen: u64,
        started_mutation_seq: u64,
        tracks: Vec<Track>,
    ) -> bool {
        self.liked_store(provider)
            .store_if_current(expected_auth_gen, started_mutation_seq, tracks)
    }

    fn trigger_liked_cache_refresh_if_needed(&self, provider: MusicProvider) {
        if self.is_shutdown.load(Ordering::Acquire) {
            return;
        }
        let store = self.liked_store(provider);
        let Some((fetch_guard, refresh_guard)) = store.try_begin_refresh() else {
            return;
        };

        match provider {
            MusicProvider::YouTubeMusic => {
                let client = self.ytm_client_clone();
                if !client.is_authenticated() || store.auth_gen() != fetch_guard.auth_gen() {
                    return;
                }
                let store_clone = Arc::clone(store);
                let is_shutdown = Arc::clone(&self.is_shutdown);
                let _ = std::thread::Builder::new()
                    .name("ios-liked-refresh".to_string())
                    .spawn(move || {
                        let _refresh_guard = refresh_guard;
                        let fetch_guard = fetch_guard;
                        if let Ok(library) = client.fetch_library()
                            && !is_shutdown.load(Ordering::Acquire)
                        {
                            store_clone.store_if_current(
                                fetch_guard.auth_gen(),
                                fetch_guard.started_mutation_seq(),
                                library.liked_songs,
                            );
                        }
                    });
            }
            MusicProvider::Spotify => {
                if !self.spotify_client.is_authenticated()
                    || store.auth_gen() != fetch_guard.auth_gen()
                {
                    return;
                }
                let store_clone = Arc::clone(store);
                let is_shutdown = Arc::clone(&self.is_shutdown);
                let spotify_client = Arc::clone(&self.spotify_client);
                let _ = std::thread::Builder::new()
                    .name("ios-liked-refresh".to_string())
                    .spawn(move || {
                        let _refresh_guard = refresh_guard;
                        let fetch_guard = fetch_guard;
                        if let Ok(library) = spotify_client.fetch_library()
                            && !is_shutdown.load(Ordering::Acquire)
                        {
                            store_clone.store_if_current(
                                fetch_guard.auth_gen(),
                                fetch_guard.started_mutation_seq(),
                                library.liked_songs,
                            );
                        }
                    });
            }
        }
    }

    fn liked_lookup_if_loaded(&self, provider: MusicProvider) -> Option<LikedLookup> {
        let tracks = self.liked_store(provider).snapshot_if_loaded()?;
        Some(LikedLookup::from_tracks(&tracks))
    }
}

struct LikedLookup {
    by_id: HashSet<(MusicProvider, String)>,
    by_title_artist: HashSet<(String, String)>,
}

impl LikedLookup {
    fn from_tracks(tracks: &[Track]) -> Self {
        let mut by_id = HashSet::with_capacity(tracks.len());
        let mut by_title_artist = HashSet::with_capacity(tracks.len());
        for track in tracks {
            let vid = canonical_video_id(track);
            if !vid.is_empty() {
                by_id.insert((track.provider, vid.to_string()));
            }
            let title = normalize_text(&track.title);
            if !title.is_empty() {
                let artist = normalize_text(&track.artist);
                by_title_artist.insert((title, artist));
            }
        }
        Self {
            by_id,
            by_title_artist,
        }
    }

    fn contains(&self, track: &Track) -> bool {
        let vid = canonical_video_id(track);
        if !vid.is_empty() && self.by_id.contains(&(track.provider, vid.to_string())) {
            return true;
        }
        let title = normalize_text(&track.title);
        if !title.is_empty() {
            let artist = normalize_text(&track.artist);
            return self.by_title_artist.contains(&(title, artist));
        }
        false
    }
}

fn liked_cache_path_in(dir: &Path, provider: MusicProvider) -> PathBuf {
    let filename = match provider {
        MusicProvider::YouTubeMusic => "liked-cache-ytm.json",
        MusicProvider::Spotify => "liked-cache-spotify.json",
    };
    dir.join(filename)
}

fn load_liked_cache(path: &Path) -> Option<Vec<Track>> {
    let raw = fs::read_to_string(path).ok()?;
    serde_json::from_str::<Vec<Track>>(&raw).ok()
}

fn save_liked_cache(path: &Path, tracks: &[Track]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|err| {
            format!("Failed to create data directory {}: {err}", parent.display())
        })?;
    }
    let json = serde_json::to_string(tracks)
        .map_err(|err| format!("Failed to serialize liked cache: {err}"))?;

    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = path.with_extension(format!("tmp.{}.{seq}", std::process::id()));
    fs::write(&tmp_path, json.as_bytes())
        .map_err(|err| format!("Failed to write {}: {err}", tmp_path.display()))?;
    if let Err(err) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!("Failed to save {}: {err}", path.display()));
    }
    Ok(())
}

fn eq_path_in(dir: &Path) -> PathBuf {
    dir.join("eq.json")
}

fn load_eq_settings(dir: &Path) -> EqSettings {
    let path = eq_path_in(dir);
    let Ok(raw) = fs::read_to_string(&path) else {
        return EqSettings::default();
    };
    serde_json::from_str::<EqSettings>(&raw)
        .map(|s| s.normalized())
        .unwrap_or_default()
}

fn save_eq_settings(dir: &Path, settings: &EqSettings) -> Result<(), String> {
    fs::create_dir_all(dir)
        .map_err(|err| format!("Failed to create data directory {}: {err}", dir.display()))?;
    let path = eq_path_in(dir);
    let json = serde_json::to_string_pretty(settings)
        .map_err(|err| format!("Failed to serialize EQ settings: {err}"))?;

    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = path.with_extension(format!("tmp.{}.{seq}", std::process::id()));
    fs::write(&tmp_path, json.as_bytes())
        .map_err(|err| format!("Failed to write {}: {err}", tmp_path.display()))?;
    if let Err(err) = fs::rename(&tmp_path, &path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!("Failed to save {}: {err}", path.display()));
    }
    Ok(())
}

fn parse_search_filter(raw: Option<&str>) -> Result<(SearchFilter, &'static str), String> {
    let Some(value) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok((SearchFilter::All, "all"));
    };
    match value.to_ascii_lowercase().as_str() {
        "all" => Ok((SearchFilter::All, "all")),
        "songs" => Ok((SearchFilter::Songs, "songs")),
        "albums" => Ok((SearchFilter::Albums, "albums")),
        "artists" => Ok((SearchFilter::Artists, "artists")),
        "playlists" => Ok((SearchFilter::Playlists, "playlists")),
        other => Err(format!(
            "Invalid search filter '{other}'. Expected one of: all, songs, albums, artists, playlists."
        )),
    }
}

fn deserialize_optional_browse_kind<'de, D>(deserializer: D) -> Result<Option<BrowseKind>, D::Error>
where
    D: Deserializer<'de>,
{
    let opt = Option::<String>::deserialize(deserializer)?;
    let Some(raw) = opt else {
        return Ok(None);
    };
    match raw.trim().to_ascii_lowercase().as_str() {
        "" => Ok(None),
        "album" => Ok(Some(BrowseKind::Album)),
        "artist" => Ok(Some(BrowseKind::Artist)),
        "playlist" => Ok(Some(BrowseKind::Playlist)),
        other => Err(serde::de::Error::custom(format!(
            "Invalid browse kind '{other}'. Expected Album, Artist, or Playlist."
        ))),
    }
}

fn parse_params<T: for<'de> Deserialize<'de>>(params: Value) -> Result<T, String> {
    serde_json::from_value(params).map_err(|err| format!("Invalid RPC params: {err}"))
}

fn to_json<T: Serialize>(value: T) -> Result<Value, String> {
    serde_json::to_value(value).map_err(|err| format!("Failed to serialize RPC result: {err}"))
}

fn lock_unpoison<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Deserialize)]
struct RpcRequest {
    method: String,
    #[serde(default)]
    params: Option<Value>,
}

#[derive(Debug, Serialize)]
struct AuthStatusResult {
    ytm: YtmAuthStatus,
    spotify: SpotifyAuthStatus,
}

#[derive(Debug, Serialize)]
struct YtmAuthStatus {
    authenticated: bool,
    account_label: Option<String>,
    auth_user: Option<String>,
}

#[derive(Debug, Serialize)]
struct SpotifyAuthStatus {
    authenticated: bool,
    account_label: Option<String>,
}

#[derive(Deserialize)]
struct YtmSetCookiesParams {
    cookie: String,
    #[serde(default)]
    account_label: Option<String>,
    #[serde(default)]
    auth_user: Option<String>,
}

#[derive(Default, Deserialize)]
struct SpotifyStartOAuthParams {
    #[serde(default)]
    redirect_uri: Option<String>,
}

#[derive(Default, Deserialize)]
struct SpotifyCompleteOAuthParams {
    #[serde(default)]
    callback_url: Option<String>,
    #[serde(default)]
    code: Option<String>,
    #[serde(default)]
    state: Option<String>,
}

#[derive(Default, Deserialize)]
struct ProviderParams {
    #[serde(default)]
    provider: MusicProvider,
}

#[derive(Deserialize)]
struct SearchParams {
    query: String,
    #[serde(default)]
    filter: Option<String>,
    #[serde(default)]
    provider: MusicProvider,
}

#[derive(Serialize)]
struct GetHomeResult {
    shelves: Vec<HomeShelf>,
}

#[derive(Serialize)]
struct SearchResponse {
    query: String,
    filter: String,
    top_result: Option<ShelfItem>,
    songs: Vec<Track>,
    albums: Vec<BrowseSummary>,
    artists: Vec<BrowseSummary>,
    playlists: Vec<BrowseSummary>,
    liked_matches: Option<SearchLikedMatches>,
}

#[derive(Serialize)]
struct GetLibraryResult {
    liked_songs: Vec<Track>,
    playlists: Vec<BrowseSummary>,
    albums: Vec<BrowseSummary>,
    artists: Vec<BrowseSummary>,
}

#[derive(Serialize)]
struct GetHistoryResult {
    sections: Vec<HistorySection>,
}

#[derive(Deserialize)]
struct BrowseCollectionParams {
    browse_id: String,
    #[serde(default)]
    provider: MusicProvider,
    #[serde(default, deserialize_with = "deserialize_optional_browse_kind")]
    kind: Option<BrowseKind>,
}

#[derive(Serialize)]
struct BrowseCollectionResult {
    detail: CollectionDetail,
    liked_songs: Vec<Track>,
}

#[derive(Deserialize)]
struct LoadMoreArtistTracksParams {
    browse_id: String,
    #[serde(default)]
    provider: MusicProvider,
}

#[derive(Deserialize)]
struct GetUpNextParams {
    video_id: String,
    #[serde(default)]
    playlist_id: Option<String>,
    #[serde(default)]
    provider: MusicProvider,
}

#[derive(Serialize)]
struct TracksResult {
    tracks: Vec<Track>,
}

#[derive(Deserialize)]
struct ToggleLikeParams {
    track: Track,
    liked: bool,
}

#[derive(Serialize)]
struct ToggleLikeResult {
    liked: bool,
}

#[derive(Deserialize)]
struct CreatePlaylistParams {
    title: String,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    privacy: PlaylistPrivacy,
    #[serde(default)]
    video_ids: Vec<String>,
    #[serde(default)]
    provider: MusicProvider,
}

#[derive(Serialize)]
struct CreatePlaylistResult {
    playlist: BrowseSummary,
}

#[derive(Deserialize)]
struct AddToPlaylistParams {
    playlist_id: String,
    video_ids: Vec<String>,
    #[serde(default)]
    provider: MusicProvider,
}

#[derive(Serialize)]
struct AddToPlaylistResult {
    added: usize,
}

#[derive(Deserialize)]
struct RemovePlaylistItem {
    video_id: String,
    #[serde(default)]
    set_video_id: Option<String>,
}

#[derive(Deserialize)]
struct RemoveFromPlaylistParams {
    playlist_id: String,
    items: Vec<RemovePlaylistItem>,
    #[serde(default)]
    provider: MusicProvider,
}

#[derive(Serialize)]
struct RemoveFromPlaylistResult {
    removed: usize,
}

#[derive(Deserialize)]
struct RecordHistoryParams {
    track: Track,
}

#[derive(Serialize)]
struct RecordHistoryResult {
    recorded: bool,
}

#[derive(Deserialize)]
struct ResolveStreamParams {
    track: Track,
    #[serde(default)]
    quality: AudioQuality,
    #[serde(default)]
    bypass_cache: bool,
}

#[derive(Deserialize)]
struct PrewarmStreamsParams {
    video_ids: Vec<String>,
    #[serde(default)]
    quality: AudioQuality,
}

#[derive(Deserialize)]
struct YtmPremiumFormatParams {
    video_id: String,
    #[serde(default)]
    quality: AudioQuality,
    #[serde(default)]
    signature_timestamp: Option<u64>,
}

#[derive(Serialize)]
struct PrewarmStreamsResult {
    queued: usize,
}

#[derive(Default, Deserialize)]
struct ShareUrlParams {
    #[serde(default)]
    track: Option<Track>,
    #[serde(default)]
    browse: Option<BrowseSummary>,
}

#[derive(Serialize)]
struct ShareUrlResult {
    url: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use muzak_core::eq::EqPreset;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn unique_test_dir(tag: &str) -> PathBuf {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        std::env::temp_dir().join(format!(
            "muzak-ios-ffi-rpc-{tag}-{}-{nanos}-{seq}",
            std::process::id()
        ))
    }

    fn sample_track(provider: MusicProvider, id: &str, title: &str, artist: &str) -> Track {
        Track {
            provider,
            video_id: id.to_string(),
            title: title.to_string(),
            artist: artist.to_string(),
            artist_browse_id: None,
            album: Some("Test Album".to_string()),
            album_browse_id: None,
            duration_text: Some("3:15".to_string()),
            duration_secs: Some(195.0),
            thumbnail_url: Some("https://img.example/cover.jpg".to_string()),
            playlist_id: None,
            set_video_id: None,
            is_liked: false,
        }
    }

    #[test]
    fn unknown_method_and_invalid_json_return_error_envelope() {
        let dir = unique_test_dir("errors");
        let rt = IosRuntime::new(dir.clone()).expect("runtime init");

        let bad_json: Value =
            serde_json::from_str(&rt.handle_json_request("{not valid json")).expect("envelope");
        assert_eq!(bad_json["ok"], false);
        assert!(
            bad_json["error"]
                .as_str()
                .unwrap_or("")
                .contains("Invalid JSON request")
        );

        let unknown: Value =
            serde_json::from_str(&rt.handle_json_request(r#"{"method":"does_not_exist"}"#))
                .expect("envelope");
        assert_eq!(unknown["ok"], false);
        assert!(
            unknown["error"]
                .as_str()
                .unwrap_or("")
                .contains("Unknown RPC method")
        );

        rt.shutdown();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn eq_get_set_normalizes_and_persists_across_restarts() {
        let dir = unique_test_dir("eq");
        {
            let rt = IosRuntime::new(dir.clone()).expect("runtime init");
            let initial: Value =
                serde_json::from_str(&rt.handle_json_request(r#"{"method":"get_eq"}"#))
                    .expect("get_eq envelope");
            assert_eq!(initial["ok"], true);
            assert_eq!(initial["result"]["enabled"], false);
            assert_eq!(initial["result"]["preset"], "flat");

            let mut settings = EqSettings::default();
            settings.apply_preset(EqPreset::BassBoost);
            settings.preamp_db = 99.0; // out of bounds -> should clamp to 12.0

            let req = json!({ "method": "set_eq", "params": settings }).to_string();
            let set_resp: Value =
                serde_json::from_str(&rt.handle_json_request(&req)).expect("set_eq envelope");
            assert_eq!(set_resp["ok"], true);
            assert_eq!(set_resp["result"]["enabled"], true);
            assert_eq!(set_resp["result"]["preset"], "bass_boost");
            assert_eq!(set_resp["result"]["preamp_db"], 12.0);
            assert!(dir.join("eq.json").exists());
            rt.shutdown();
        }

        {
            let rt2 = IosRuntime::new(dir.clone()).expect("runtime reload");
            let loaded: Value =
                serde_json::from_str(&rt2.handle_json_request(r#"{"method":"get_eq"}"#))
                    .expect("get_eq after reload");
            assert_eq!(loaded["ok"], true);
            assert_eq!(loaded["result"]["enabled"], true);
            assert_eq!(loaded["result"]["preset"], "bass_boost");
            assert_eq!(loaded["result"]["preamp_db"], 12.0);
            rt2.shutdown();
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn record_history_persists_and_appears_in_get_history() {
        let dir = unique_test_dir("history");
        let ytm_track = sample_track(MusicProvider::YouTubeMusic, "dQw4w9WgXcQ", "Song A", "Artist A");
        let sp_track = sample_track(
            MusicProvider::Spotify,
            "4cOdK2wGLETKBW3PvgPWqT",
            "Song B",
            "Artist B",
        );

        {
            let rt = IosRuntime::new(dir.clone()).expect("runtime init");
            let req1 = json!({ "method": "record_history", "params": { "track": ytm_track } });
            let resp1: Value =
                serde_json::from_str(&rt.handle_json_request(&req1.to_string())).expect("resp1");
            assert_eq!(resp1["ok"], true);
            assert_eq!(resp1["result"]["recorded"], true);

            let req2 = json!({ "method": "record_history", "params": { "track": sp_track } });
            let resp2: Value =
                serde_json::from_str(&rt.handle_json_request(&req2.to_string())).expect("resp2");
            assert_eq!(resp2["ok"], true);

            let hist_ytm: Value = serde_json::from_str(
                &rt.handle_json_request(r#"{"method":"get_history","params":{"provider":"youtube_music"}}"#),
            )
            .expect("ytm history");
            assert_eq!(hist_ytm["ok"], true);
            assert_eq!(hist_ytm["result"]["sections"][0]["title"], "Today");
            assert_eq!(hist_ytm["result"]["sections"][0]["tracks"].as_array().unwrap().len(), 1);
            assert_eq!(hist_ytm["result"]["sections"][0]["tracks"][0]["video_id"], "dQw4w9WgXcQ");

            let hist_sp: Value = serde_json::from_str(
                &rt.handle_json_request(r#"{"method":"get_history","params":{"provider":"spotify"}}"#),
            )
            .expect("spotify history");
            assert_eq!(hist_sp["ok"], true);
            assert_eq!(hist_sp["result"]["sections"][0]["tracks"].as_array().unwrap().len(), 1);
            assert_eq!(
                hist_sp["result"]["sections"][0]["tracks"][0]["video_id"],
                "4cOdK2wGLETKBW3PvgPWqT"
            );

            rt.shutdown();
        }

        // Verify persistence across reload.
        {
            let rt2 = IosRuntime::new(dir.clone()).expect("runtime reload");
            let hist: Value =
                serde_json::from_str(&rt2.handle_json_request(r#"{"method":"get_history"}"#))
                    .expect("reloaded history");
            assert_eq!(hist["ok"], true);
            assert_eq!(hist["result"]["sections"][0]["tracks"][0]["video_id"], "dQw4w9WgXcQ");
            rt2.shutdown();
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn share_url_works_for_tracks_and_browse_summaries() {
        let dir = unique_test_dir("share");
        let rt = IosRuntime::new(dir.clone()).expect("runtime init");

        let ytm_track = sample_track(MusicProvider::YouTubeMusic, "abc123XYZ", "Title", "Artist");
        let req_track = json!({ "method": "share_url", "params": { "track": ytm_track } });
        let resp_track: Value =
            serde_json::from_str(&rt.handle_json_request(&req_track.to_string())).expect("resp");
        assert_eq!(resp_track["ok"], true);
        assert_eq!(
            resp_track["result"]["url"],
            "https://music.youtube.com/watch?v=abc123XYZ"
        );

        let sp_browse = BrowseSummary {
            provider: MusicProvider::Spotify,
            browse_id: "spotify:album:4aawyAB9vmqN3uQ7FjRGTy".to_string(),
            title: "Album".to_string(),
            subtitle: "Artist".to_string(),
            kind: BrowseKind::Album,
            thumbnail_url: None,
            playlist_id: None,
            artist_browse_id: None,
            artist_name: None,
        };
        let req_browse = json!({ "method": "share_url", "params": { "browse": sp_browse } });
        let resp_browse: Value =
            serde_json::from_str(&rt.handle_json_request(&req_browse.to_string())).expect("resp");
        assert_eq!(resp_browse["ok"], true);
        assert_eq!(
            resp_browse["result"]["url"],
            "https://open.spotify.com/album/4aawyAB9vmqN3uQ7FjRGTy"
        );

        let empty_resp: Value =
            serde_json::from_str(&rt.handle_json_request(r#"{"method":"share_url"}"#))
                .expect("empty share_url");
        assert_eq!(empty_resp["ok"], true);
        assert!(empty_resp["result"]["url"].is_null());

        rt.shutdown();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn ytm_auth_cookies_and_sign_out_round_trip_with_explicit_auth_user() {
        let dir = unique_test_dir("ytm-auth");
        let rt = IosRuntime::new(dir.clone()).expect("runtime init");

        let initial: Value =
            serde_json::from_str(&rt.handle_json_request(r#"{"method":"auth_status"}"#))
                .expect("initial auth");
        assert_eq!(initial["ok"], true);
        assert_eq!(initial["result"]["ytm"]["authenticated"], false);
        assert_eq!(initial["result"]["spotify"]["authenticated"], false);

        // Invalid cookie fails.
        let invalid: Value = serde_json::from_str(
            &rt.handle_json_request(
                r#"{"method":"ytm_set_cookies","params":{"cookie":"SID=no_sapisid"}}"#,
            ),
        )
        .expect("invalid cookie resp");
        assert_eq!(invalid["ok"], false);

        // Valid cookie with explicit auth_user skips network probe and saves locally.
        let valid: Value = serde_json::from_str(
            &rt.handle_json_request(
                r#"{"method":"ytm_set_cookies","params":{"cookie":"SAPISID=abc/123","account_label":"tester@example.com","auth_user":"0"}}"#,
            ),
        )
        .expect("valid cookie resp");
        assert_eq!(valid["ok"], true);
        assert_eq!(valid["result"]["ytm"]["authenticated"], true);
        assert_eq!(valid["result"]["ytm"]["account_label"], "tester@example.com");
        assert_eq!(valid["result"]["ytm"]["auth_user"], "0");

        let signed_out: Value =
            serde_json::from_str(&rt.handle_json_request(r#"{"method":"ytm_sign_out"}"#))
                .expect("sign out resp");
        assert_eq!(signed_out["ok"], true);
        assert_eq!(signed_out["result"]["ytm"]["authenticated"], false);
        assert!(signed_out["result"]["ytm"]["account_label"].is_null());

        rt.shutdown();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn spotify_oauth_start_and_state_mismatch_rejection() {
        let dir = unique_test_dir("spotify-oauth");
        let rt = IosRuntime::new(dir.clone()).expect("runtime init");

        // Use custom non-conflicting redirect URI so parallel tests don't collide on 8898.
        let start: Value = serde_json::from_str(
            &rt.handle_json_request(
                r#"{"method":"spotify_start_oauth","params":{"redirect_uri":"http://127.0.0.1:0/login"}}"#,
            ),
        )
        .expect("start oauth");
        assert_eq!(start["ok"], true);
        assert_eq!(start["result"]["callback_scheme"], "muzak");
        assert!(
            start["result"]["auth_url"]
                .as_str()
                .unwrap_or("")
                .starts_with("https://accounts.spotify.com/authorize?")
        );
        assert!(!start["result"]["state"].as_str().unwrap_or("").is_empty());

        let mismatch: Value = serde_json::from_str(
            &rt.handle_json_request(
                r#"{"method":"spotify_complete_oauth","params":{"callback_url":"muzak://spotify-callback?code=abc&state=wrong_state"}}"#,
            ),
        )
        .expect("state mismatch");
        assert_eq!(mismatch["ok"], false);
        assert!(
            mismatch["error"]
                .as_str()
                .unwrap_or("")
                .contains("state missing or mismatched")
        );

        // Missing state parameter in callback URL must also be rejected (CSRF protection).
        let missing_in_url: Value = serde_json::from_str(
            &rt.handle_json_request(
                r#"{"method":"spotify_complete_oauth","params":{"callback_url":"muzak://spotify-callback?code=abc"}}"#,
            ),
        )
        .expect("missing state in url");
        assert_eq!(missing_in_url["ok"], false);
        assert!(
            missing_in_url["error"]
                .as_str()
                .unwrap_or("")
                .contains("state missing or mismatched")
        );

        // Raw code without state must also be rejected.
        let missing_raw: Value = serde_json::from_str(
            &rt.handle_json_request(
                r#"{"method":"spotify_complete_oauth","params":{"code":"abc"}}"#,
            ),
        )
        .expect("missing raw state");
        assert_eq!(missing_raw["ok"], false);
        assert!(
            missing_raw["error"]
                .as_str()
                .unwrap_or("")
                .contains("state missing or mismatched")
        );

        rt.shutdown();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn create_playlist_params_accepts_null_missing_or_string_description() {
        let with_null: CreatePlaylistParams =
            parse_params(json!({ "title": "Mix", "description": null }))
                .expect("null description should deserialize");
        assert_eq!(with_null.description, None);

        let with_omitted: CreatePlaylistParams =
            parse_params(json!({ "title": "Mix" })).expect("omitted description should deserialize");
        assert_eq!(with_omitted.description, None);

        let with_str: CreatePlaylistParams =
            parse_params(json!({ "title": "Mix", "description": "Chill" }))
                .expect("string description should deserialize");
        assert_eq!(with_str.description.as_deref(), Some("Chill"));
    }

    #[test]
    fn stale_library_fetch_cannot_repopulate_liked_cache_after_sign_out() {
        let dir = unique_test_dir("auth-gen");
        let rt = IosRuntime::new(dir.clone()).expect("runtime init");
        let track = sample_track(MusicProvider::YouTubeMusic, "dQw4w9WgXcQ", "Song", "Artist");

        let stale_gen = rt.auth_gen(MusicProvider::YouTubeMusic);
        rt.invalidate_liked_cache(MusicProvider::YouTubeMusic);

        assert!(!rt.store_liked_cache_if_current(
            MusicProvider::YouTubeMusic,
            stale_gen,
            0,
            vec![track.clone()],
        ));
        assert!(!rt.is_liked_loaded(MusicProvider::YouTubeMusic));
        assert!(rt.snapshot_liked_cache(MusicProvider::YouTubeMusic).is_empty());

        let current_gen = rt.auth_gen(MusicProvider::YouTubeMusic);
        assert!(rt.store_liked_cache_if_current(
            MusicProvider::YouTubeMusic,
            current_gen,
            0,
            vec![track],
        ));
        assert!(rt.is_liked_loaded(MusicProvider::YouTubeMusic));
        assert_eq!(rt.snapshot_liked_cache(MusicProvider::YouTubeMusic).len(), 1);

        rt.shutdown();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn spotify_load_is_rejected_after_shutdown() {
        let dir = unique_test_dir("load-after-shutdown");
        let rt = IosRuntime::new(dir.clone()).expect("runtime init");
        rt.shutdown();
        let err = rt
            .spotify_load("4cOdK2wGLETKBW3PvgPWqT", None, 0)
            .expect_err("load after shutdown must fail");
        assert!(err.contains("shut down"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolve_stream_spotify_requires_auth() {
        let dir = unique_test_dir("resolve-spotify");
        let rt = IosRuntime::new(dir.clone()).expect("runtime init");
        let sp_track = sample_track(
            MusicProvider::Spotify,
            "4cOdK2wGLETKBW3PvgPWqT",
            "Song",
            "Artist",
        );
        let req = json!({ "method": "resolve_stream", "params": { "track": sp_track, "quality": "best" } });
        let resp: Value =
            serde_json::from_str(&rt.handle_json_request(&req.to_string())).expect("resp");
        assert_eq!(resp["ok"], false);
        assert!(resp["error"].as_str().unwrap_or("").contains("Sign in to Spotify"));

        rt.shutdown();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolve_stream_uses_cache_supports_bypass_and_prewarm_streams_rpc() {
        use muzak_core::ios_player::{VISIONOS_USER_AGENT, VisionOsPlaybackStream};
        use std::sync::atomic::AtomicUsize;
        use std::sync::mpsc;
        use std::time::Duration;

        let dir = unique_test_dir("stream-cache-rpc");
        let calls = Arc::new(AtomicUsize::new(0));
        let (done_tx, done_rx) = mpsc::channel::<String>();
        let calls_clone = Arc::clone(&calls);

        let cache = VisionOsStreamCache::with_resolver(move |video_id, _quality| {
            let n = calls_clone.fetch_add(1, Ordering::SeqCst) + 1;
            let stream = VisionOsPlaybackStream {
                video_id: video_id.to_string(),
                url: format!("https://manifest.googlevideo.com/{video_id}/v{n}/index.m3u8"),
                fallback_url: Some(format!(
                    "https://rr1.googlevideo.com/videoplayback?id={video_id}&itag=140&v={n}"
                )),
                user_agent: VISIONOS_USER_AGENT.to_string(),
                codec: "AAC".to_string(),
                bitrate_kbps: Some(128),
                duration_secs: Some(195.0),
                ext: "m3u8".to_string(),
            };
            let _ = done_tx.send(video_id.to_string());
            Ok(stream)
        });

        let rt = IosRuntime::new_with_stream_cache(dir.clone(), cache).expect("runtime init");

        // Prewarm two distinct tracks (with a duplicate and blank entry).
        let prewarm_req = json!({
            "method": "prewarm_streams",
            "params": {
                "video_ids": ["vid_a", "vid_b", "vid_a", "   "],
                "quality": "best"
            }
        });
        let prewarm_resp: Value =
            serde_json::from_str(&rt.handle_json_request(&prewarm_req.to_string()))
                .expect("prewarm resp");
        assert_eq!(prewarm_resp["ok"], true);
        assert_eq!(prewarm_resp["result"]["queued"], 2);

        // Wait for both prewarms to resolve.
        let mut prewarmed = HashSet::new();
        for _ in 0..2 {
            prewarmed.insert(
                done_rx
                    .recv_timeout(Duration::from_secs(5))
                    .expect("prewarm resolved"),
            );
        }
        assert!(prewarmed.contains("vid_a"));
        assert!(prewarmed.contains("vid_b"));

        // Allow worker to insert into cache before asserting a cache hit.
        let track_a = sample_track(MusicProvider::YouTubeMusic, "vid_a", "Song A", "Artist A");
        let resolve_req = json!({
            "method": "resolve_stream",
            "params": { "track": track_a, "quality": "best" }
        });

        // Resolve vid_a: either joins in-flight completion or hits cache; total calls stays 2.
        let resolve_resp: Value =
            serde_json::from_str(&rt.handle_json_request(&resolve_req.to_string()))
                .expect("resolve resp");
        assert_eq!(resolve_resp["ok"], true);
        assert_eq!(resolve_resp["result"]["kind"], "http");
        assert_eq!(resolve_resp["result"]["ext"], "m3u8");
        assert!(
            resolve_resp["result"]["fallback_url"]
                .as_str()
                .unwrap_or("")
                .contains("itag=140")
        );
        let initial_url = resolve_resp["result"]["url"].as_str().unwrap().to_string();
        assert_eq!(calls.load(Ordering::SeqCst), 2);

        // Second resolve_stream with bypass_cache: true forces fresh resolution.
        let bypass_req = json!({
            "method": "resolve_stream",
            "params": { "track": track_a, "quality": "best", "bypass_cache": true }
        });
        let bypass_resp: Value =
            serde_json::from_str(&rt.handle_json_request(&bypass_req.to_string()))
                .expect("bypass resp");
        assert_eq!(bypass_resp["ok"], true);
        let refreshed_url = bypass_resp["result"]["url"].as_str().unwrap().to_string();
        assert_ne!(refreshed_url, initial_url);
        assert_eq!(calls.load(Ordering::SeqCst), 3);

        // Subsequent resolve_stream (default bypass_cache=false) returns refreshed cached stream.
        let cached_after_bypass: Value =
            serde_json::from_str(&rt.handle_json_request(&resolve_req.to_string()))
                .expect("cached after bypass");
        assert_eq!(cached_after_bypass["ok"], true);
        assert_eq!(cached_after_bypass["result"]["url"], refreshed_url);
        assert_eq!(calls.load(Ordering::SeqCst), 3);

        rt.shutdown();
        let after_shutdown: Value = serde_json::from_str(&rt.handle_json_request(
            r#"{"method":"prewarm_streams","params":{"video_ids":["vid_c"]}}"#,
        ))
        .expect("prewarm after shutdown");
        assert_eq!(after_shutdown["ok"], true);
        assert_eq!(after_shutdown["result"]["queued"], 0);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn liked_cache_persists_hydrates_on_cold_start_and_deletes_on_sign_out() {
        let dir = unique_test_dir("liked-cache-persist");
        fs::create_dir_all(&dir).expect("create test dir");

        let creds = AuthCredentials {
            cookie: "SAPISID=abc/123".to_string(),
            account_label: Some("tester@example.com".to_string()),
            auth_user: Some("0".to_string()),
        };
        save_auth_to(&dir, &creds).expect("save ytm auth");

        let track1 = sample_track(MusicProvider::YouTubeMusic, "vid111", "Liked One", "Artist 1");
        let track2 = sample_track(MusicProvider::YouTubeMusic, "vid222", "Liked Two", "Artist 2");
        let cache_path = liked_cache_path_in(&dir, MusicProvider::YouTubeMusic);
        save_liked_cache(&cache_path, std::slice::from_ref(&track1)).expect("write liked cache");
        assert!(cache_path.exists());

        // Cold start hydrates immediately when authenticated.
        {
            let rt = IosRuntime::new(dir.clone()).expect("cold runtime init");
            assert!(rt.is_liked_loaded(MusicProvider::YouTubeMusic));
            let hydrated = rt.snapshot_liked_cache(MusicProvider::YouTubeMusic);
            assert_eq!(hydrated.len(), 1);
            assert_eq!(hydrated[0].video_id, "vid111");

            // Storing updated liked cache persists to disk.
            let current_gen = rt.auth_gen(MusicProvider::YouTubeMusic);
            assert!(rt.store_liked_cache_if_current(
                MusicProvider::YouTubeMusic,
                current_gen,
                0,
                vec![track1.clone(), track2.clone()],
            ));
            rt.shutdown();
        }

        // Second cold start sees the persisted 2-track cache, and sign-out deletes the file.
        {
            let rt2 = IosRuntime::new(dir.clone()).expect("second cold runtime init");
            assert!(rt2.is_liked_loaded(MusicProvider::YouTubeMusic));
            let hydrated = rt2.snapshot_liked_cache(MusicProvider::YouTubeMusic);
            assert_eq!(hydrated.len(), 2);
            assert_eq!(hydrated[1].video_id, "vid222");

            let sign_out: Value =
                serde_json::from_str(&rt2.handle_json_request(r#"{"method":"ytm_sign_out"}"#))
                    .expect("sign out resp");
            assert_eq!(sign_out["ok"], true);
            assert!(!cache_path.exists());
            assert!(!rt2.is_liked_loaded(MusicProvider::YouTubeMusic));
            assert!(rt2.snapshot_liked_cache(MusicProvider::YouTubeMusic).is_empty());
            rt2.shutdown();
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn toggle_like_during_in_flight_fetch_is_not_clobbered_by_stale_snapshot() {
        let dir = unique_test_dir("liked-toggle-race");
        fs::create_dir_all(&dir).expect("create test dir");
        let cache_path = liked_cache_path_in(&dir, MusicProvider::YouTubeMusic);
        let store = LikedCacheStore::new(cache_path.clone(), false);

        let existing_a = sample_track(MusicProvider::YouTubeMusic, "vid_a", "Song A", "Artist A");
        let existing_b = sample_track(MusicProvider::YouTubeMusic, "vid_b", "Song B", "Artist B");
        let mut added_c = sample_track(MusicProvider::YouTubeMusic, "vid_c", "Song C", "Artist C");
        added_c.is_liked = true;
        let mut added_d = sample_track(MusicProvider::YouTubeMusic, "vid_d", "Song D", "Artist D");
        added_d.is_liked = true;

        // Seed initial state before the concurrent fetch begins.
        let initial_gen = store.auth_gen();
        assert!(store.store_if_current(
            initial_gen,
            0,
            vec![existing_a.clone(), existing_b.clone()],
        ));

        // Start a library fetch (captures auth_gen and started_mutation_seq).
        let fetch_guard = store.begin_fetch();

        // While fetch is in flight: unlike vid_a, like vid_c, then like vid_d.
        store.apply_toggle_like(initial_gen, &existing_a, "vid_a", false);
        store.apply_toggle_like(initial_gen, &added_c, "vid_c", true);
        store.apply_toggle_like(initial_gen, &added_d, "vid_d", true);

        // The in-flight fetch returns the older pre-toggle snapshot [vid_a, vid_b].
        let merged = store
            .store_if_current_merged(
                fetch_guard.auth_gen(),
                fetch_guard.started_mutation_seq(),
                vec![existing_a, existing_b],
            )
            .expect("store should succeed for current auth_gen");

        // Post-merge order must reflect deterministic replay: vid_d, vid_c, vid_b (vid_a removed).
        let merged_ids: Vec<&str> = merged.iter().map(|t| t.video_id.as_str()).collect();
        assert_eq!(merged_ids, vec!["vid_d", "vid_c", "vid_b"]);

        let snap_ids: Vec<String> = store.snapshot().into_iter().map(|t| t.video_id).collect();
        assert_eq!(snap_ids, vec!["vid_d", "vid_c", "vid_b"]);

        let disk_ids: Vec<String> = load_liked_cache(&cache_path)
            .expect("persisted cache")
            .into_iter()
            .map(|t| t.video_id)
            .collect();
        assert_eq!(disk_ids, vec!["vid_d", "vid_c", "vid_b"]);

        // Dropping the last fetch guard clears pending_overrides.
        drop(fetch_guard);
        {
            let inner = lock_unpoison(&store.inner);
            assert_eq!(inner.active_fetches, 0);
            assert!(inner.pending_overrides.is_empty());
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn liked_cache_refresh_scopes_to_auth_gen_and_runs_once_after_hydration() {
        let dir = unique_test_dir("liked-refresh-gen");
        fs::create_dir_all(&dir).expect("create test dir");
        let cache_path = liked_cache_path_in(&dir, MusicProvider::YouTubeMusic);
        let track1 = sample_track(MusicProvider::YouTubeMusic, "vid1", "Song 1", "Artist 1");
        let track2 = sample_track(MusicProvider::YouTubeMusic, "vid2", "Song 2", "Artist 2");
        save_liked_cache(&cache_path, std::slice::from_ref(&track1)).expect("write cache");

        // Cold-start hydrated cache is immediately loaded, yet still allows one session refresh.
        let store = LikedCacheStore::new(cache_path, true);
        assert!(store.is_loaded());
        assert_eq!(store.snapshot().len(), 1);

        let (fetch_a, reset_a) = store
            .try_begin_refresh()
            .expect("hydrated cache must trigger one background refresh");
        assert!(
            store.try_begin_refresh().is_none(),
            "duplicate refresh for same auth_gen must be suppressed"
        );

        // Account switch (invalidate) clears refreshing_gen immediately even while Account A's
        // guards are still alive, allowing Account B to start refreshing without waiting.
        store.invalidate();
        assert!(!store.is_loaded());
        assert_ne!(store.auth_gen(), fetch_a.auth_gen());

        let (fetch_b, reset_b) = store
            .try_begin_refresh()
            .expect("Account B must be able to refresh immediately after invalidate");
        assert!(store.try_begin_refresh().is_none());

        // Account A finishing/dropping must not store stale data or clear Account B's guards.
        assert!(!store.store_if_current(
            fetch_a.auth_gen(),
            fetch_a.started_mutation_seq(),
            vec![track1],
        ));
        drop(reset_a);
        drop(fetch_a);
        assert!(
            store.try_begin_refresh().is_none(),
            "Account A guard drop must not clear Account B refreshing_gen"
        );
        {
            let inner = lock_unpoison(&store.inner);
            assert_eq!(inner.active_fetches, 1);
            assert_eq!(inner.refreshing_gen, Some(fetch_b.auth_gen()));
        }

        // Account B completes its refresh; subsequent triggers in this session are skipped.
        assert!(store.store_if_current(
            fetch_b.auth_gen(),
            fetch_b.started_mutation_seq(),
            vec![track2],
        ));
        drop(reset_b);
        drop(fetch_b);
        assert!(store.is_loaded());
        assert!(
            store.try_begin_refresh().is_none(),
            "already refreshed this session"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn ytm_premium_format_errors_when_unauthenticated_or_empty_video_id() {
        let dir = unique_test_dir("ytm-premium-format");
        let rt = IosRuntime::new(dir.clone()).expect("runtime init");

        let with_sts: YtmPremiumFormatParams = parse_params(json!({
            "video_id": "dQw4w9WgXcQ",
            "quality": "best",
            "signature_timestamp": 20789
        }))
        .expect("params with signature_timestamp");
        assert_eq!(with_sts.signature_timestamp, Some(20789));

        let without_sts: YtmPremiumFormatParams = parse_params(json!({
            "video_id": "dQw4w9WgXcQ"
        }))
        .expect("params without signature_timestamp");
        assert_eq!(without_sts.signature_timestamp, None);

        let unauth_resp: Value = serde_json::from_str(&rt.handle_json_request(
            r#"{"method":"ytm_premium_format","params":{"video_id":"dQw4w9WgXcQ","quality":"best","signature_timestamp":20789}}"#,
        ))
        .expect("unauth envelope");
        assert_eq!(unauth_resp["ok"], false);
        assert!(
            unauth_resp["error"]
                .as_str()
                .unwrap_or("")
                .contains("Sign in with YouTube Music cookies")
        );

        let empty_id_resp: Value = serde_json::from_str(&rt.handle_json_request(
            r#"{"method":"ytm_premium_format","params":{"video_id":"   "}}"#,
        ))
        .expect("empty id envelope");
        assert_eq!(empty_id_resp["ok"], false);
        assert!(
            empty_id_resp["error"]
                .as_str()
                .unwrap_or("")
                .contains("video_id cannot be empty")
        );

        rt.shutdown();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn get_library_result_serializes_liked_songs_playlists_albums_and_artists() {
        let track = sample_track(
            MusicProvider::YouTubeMusic,
            "vid_lib_1",
            "Liked Song",
            "Artist One",
        );
        let playlist = BrowseSummary {
            provider: MusicProvider::YouTubeMusic,
            browse_id: "VLPL123".to_string(),
            title: "My Playlist".to_string(),
            subtitle: "Playlist · 12 tracks".to_string(),
            kind: BrowseKind::Playlist,
            thumbnail_url: Some("https://img.example/pl.jpg".to_string()),
            playlist_id: Some("PL123".to_string()),
            artist_browse_id: None,
            artist_name: None,
        };
        let album = BrowseSummary {
            provider: MusicProvider::YouTubeMusic,
            browse_id: "MPREb_123".to_string(),
            title: "Saved Album".to_string(),
            subtitle: "Album · Artist One".to_string(),
            kind: BrowseKind::Album,
            thumbnail_url: Some("https://img.example/alb.jpg".to_string()),
            playlist_id: None,
            artist_browse_id: Some("UC123".to_string()),
            artist_name: Some("Artist One".to_string()),
        };
        let artist = BrowseSummary {
            provider: MusicProvider::YouTubeMusic,
            browse_id: "UC123".to_string(),
            title: "Artist One".to_string(),
            subtitle: "Artist".to_string(),
            kind: BrowseKind::Artist,
            thumbnail_url: Some("https://img.example/art.jpg".to_string()),
            playlist_id: None,
            artist_browse_id: None,
            artist_name: None,
        };

        let result = GetLibraryResult {
            liked_songs: vec![track],
            playlists: vec![playlist],
            albums: vec![album],
            artists: vec![artist],
        };

        let val = to_json(result).expect("serialize GetLibraryResult");
        assert_eq!(val["liked_songs"].as_array().unwrap().len(), 1);
        assert_eq!(val["liked_songs"][0]["video_id"], "vid_lib_1");
        assert_eq!(val["playlists"].as_array().unwrap().len(), 1);
        assert_eq!(val["playlists"][0]["browse_id"], "VLPL123");
        assert_eq!(val["albums"].as_array().unwrap().len(), 1);
        assert_eq!(val["albums"][0]["browse_id"], "MPREb_123");
        assert_eq!(val["albums"][0]["kind"], "Album");
        assert_eq!(val["artists"].as_array().unwrap().len(), 1);
        assert_eq!(val["artists"][0]["browse_id"], "UC123");
        assert_eq!(val["artists"][0]["kind"], "Artist");
    }
}
