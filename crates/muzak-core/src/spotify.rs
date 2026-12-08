use std::collections::HashSet;
use std::fs;
use std::io::{ErrorKind, Read as _, Write as _};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use librespot_core::authentication::Credentials;
use librespot_core::cache::Cache;
use librespot_core::{FileId, Session, SessionConfig, SpotifyId, SpotifyUri};
use librespot_metadata::Metadata as _;
use librespot_metadata::image::{ImageSize, Images};
use librespot_oauth::{OAuthClientBuilder, OAuthError, OAuthToken};
use reqwest::Method;
use reqwest::StatusCode;
use reqwest::header::AUTHORIZATION;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::{Notify, Semaphore};
use url::Url;

use crate::models::{
    BrowseKind, BrowseSummary, CollectionDetail, HistorySection, HomeShelf, LibraryData,
    MusicProvider, SearchFilter, SearchResults, ShelfItem, ShelfLayout, Track, format_seconds,
};

const DEFAULT_SPOTIFY_CLIENT_ID: &str = "65b708073fc0480ea92a077233ca87bd";
const DEFAULT_SPOTIFY_REDIRECT_URI: &str = "http://127.0.0.1:8898/login";
const SPOTIFY_API_BASE: &str = "https://api.spotify.com/v1";
const SPOTIFY_TOKEN_URL: &str = "https://accounts.spotify.com/api/token";
const SPOTIFY_OEMBED_URL: &str = "https://open.spotify.com/oembed";
const DEFAULT_OAUTH_EXPIRES_IN_SECS: u64 = 3600;

const SPOTIFY_SCOPES: &[&str] = &[
    "streaming",
    "user-read-private",
    "user-library-read",
    "user-library-modify",
    "playlist-read-private",
    "playlist-read-collaborative",
    "playlist-modify-private",
    "playlist-modify-public",
    "user-read-recently-played",
    "user-top-read",
    "user-follow-read",
];

const SIGN_IN_TIMEOUT: Duration = Duration::from_secs(180);
const TOKEN_EXPIRY_MARGIN: Duration = Duration::from_secs(60);
const SESSION_CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
const OAUTH_REFRESH_TIMEOUT: Duration = Duration::from_secs(20);
const METADATA_FETCH_TIMEOUT: Duration = Duration::from_secs(15);
const SPCLIENT_TRACK_BATCH_TIMEOUT: Duration = Duration::from_secs(10);
const SPCLIENT_TRACK_CONCURRENCY: usize = 8;

const SECS_PER_DAY: u64 = 86_400;
const SECS_PER_TWO_DAYS: u64 = 172_800;
const SECS_PER_WEEK: u64 = 604_800;

const MAX_COLLECTION_TRACKS: usize = 200;
const MAX_PAGINATION_PAGES: usize = 10;
const MAX_SPOTIFY_LIKED_PAGES: usize = 50;
const MAX_SPOTIFY_SHELF_PAGES: usize = 20;
const MAX_FALLBACK_METADATA_TRACKS: usize = 50;
const MAX_UP_NEXT_TRACKS: usize = 20;

#[derive(Clone, Serialize, Deserialize)]
pub struct SpotifyAuthCredentials {
    pub username: Option<String>,
    pub display_name: Option<String>,
    pub client_id: String,
    pub redirect_uri: String,
    pub refresh_token: String,
    #[serde(default)]
    pub librespot_credentials: Option<Credentials>,
}

impl std::fmt::Debug for SpotifyAuthCredentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SpotifyAuthCredentials")
            .field("username", &self.username)
            .field("display_name", &self.display_name)
            .field("client_id", &self.client_id)
            .field("redirect_uri", &self.redirect_uri)
            .field("refresh_token", &"<redacted>")
            .field("librespot_credentials", &"<redacted>")
            .finish()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpotifyAuthSummary {
    pub display_name: Option<String>,
    pub username: Option<String>,
}

#[derive(Clone)]
struct CachedAccessToken {
    access_token: String,
    expires_at: Instant,
}

struct ActiveSignIn {
    id: u64,
    cancelled: Arc<AtomicBool>,
    notify: Arc<Notify>,
    callback_addr: SocketAddr,
    callback_path: String,
}

struct ActiveSignInGuard {
    inner: Arc<SpotifyClientInner>,
    id: u64,
    finished: Arc<AtomicBool>,
    notify: Arc<Notify>,
}

impl Drop for ActiveSignInGuard {
    fn drop(&mut self) {
        self.finished.store(true, Ordering::SeqCst);
        self.notify.notify_waiters();
        let mut guard = lock_unpoisoned(&self.inner.active_sign_in);
        if guard.as_ref().is_some_and(|active| active.id == self.id) {
            *guard = None;
        }
    }
}

struct TempDirGuard(PathBuf);

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct SpotifyClientInner {
    runtime: tokio::runtime::Runtime,
    http: reqwest::blocking::Client,
    config_path: PathBuf,
    auth: Mutex<Option<SpotifyAuthCredentials>>,
    auth_generation: AtomicU64,
    cached_token: Mutex<Option<CachedAccessToken>>,
    session: Mutex<Option<Session>>,
    session_connect_lock: Mutex<()>,
    token_refresh_lock: Mutex<()>,
    active_sign_in: Mutex<Option<ActiveSignIn>>,
}

#[derive(Clone)]
pub struct SpotifyClient {
    inner: Arc<SpotifyClientInner>,
}

impl Default for SpotifyClient {
    fn default() -> Self {
        Self::new()
    }
}

pub fn default_spotify_client_id() -> &'static str {
    DEFAULT_SPOTIFY_CLIENT_ID
}

pub fn spotify_oauth_scopes() -> &'static [&'static str] {
    SPOTIFY_SCOPES
}

pub fn spotify_config_path_in(dir: &Path) -> PathBuf {
    dir.join("spotify-auth.json")
}

pub fn spotify_config_path() -> PathBuf {
    let home = std::env::var_os("HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    spotify_config_path_in(&home.join(".config").join("youtube-rune"))
}

pub fn has_saved_credentials_at(path: &Path) -> bool {
    load_spotify_credentials_from(path).is_some_and(|creds| has_usable_auth(&creds))
}

pub fn has_saved_credentials() -> bool {
    has_saved_credentials_at(&spotify_config_path())
}

pub fn parse_spotify_collection_id(browse_id: &str, fallback: BrowseKind) -> (BrowseKind, String) {
    let trimmed = browse_id.trim();
    if trimmed.is_empty() {
        return (fallback, String::new());
    }

    if let Some((kind, id)) = parse_spotify_collection_uri(trimmed) {
        return (kind, id);
    }

    if let Some((kind, id)) = parse_spotify_collection_url(trimmed) {
        return (kind, id);
    }

    (fallback, trimmed.to_string())
}

pub fn format_spotify_image_url(file_id: &str) -> Option<String> {
    let trimmed = file_id.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.starts_with("https://") || trimmed.starts_with("http://") {
        return Some(trimmed.to_string());
    }
    let hex = trimmed
        .strip_prefix("spotify:image:")
        .or_else(|| trimmed.strip_prefix("SPOTIFY:IMAGE:"))
        .unwrap_or(trimmed)
        .trim();
    if hex.is_empty()
        || !hex.bytes().all(|b| b.is_ascii_hexdigit())
        || hex.bytes().all(|b| b == b'0')
    {
        return None;
    }
    Some(format!(
        "https://i.scdn.co/image/{}",
        hex.to_ascii_lowercase()
    ))
}

impl SpotifyClient {
    pub fn new() -> Self {
        Self::with_config_path(spotify_config_path())
    }

    pub fn with_config_dir(dir: &Path) -> Self {
        Self::with_config_path(spotify_config_path_in(dir))
    }

    pub fn with_config_path(config_path: PathBuf) -> Self {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .thread_name("spotify-rt")
            .build()
            .expect("failed to initialize Spotify Tokio runtime");

        let http = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(20))
            .build()
            .unwrap_or_else(|_| reqwest::blocking::Client::new());

        let saved_auth = load_spotify_credentials_from(&config_path);

        Self {
            inner: Arc::new(SpotifyClientInner {
                runtime,
                http,
                config_path,
                auth: Mutex::new(saved_auth),
                auth_generation: AtomicU64::new(0),
                cached_token: Mutex::new(None),
                session: Mutex::new(None),
                session_connect_lock: Mutex::new(()),
                token_refresh_lock: Mutex::new(()),
                active_sign_in: Mutex::new(None),
            }),
        }
    }

    pub fn is_authenticated(&self) -> bool {
        let auth = lock_unpoisoned(&self.inner.auth);
        auth.as_ref().is_some_and(has_usable_auth)
    }

    pub fn account_label(&self) -> Option<String> {
        let auth = lock_unpoisoned(&self.inner.auth);
        let creds = auth.as_ref().filter(|c| has_usable_auth(c))?;
        if let Some(display) = non_empty_trimmed(creds.display_name.as_deref()) {
            return Some(display.to_string());
        }
        if let Some(user) = non_empty_trimmed(creds.username.as_deref()) {
            return Some(user.to_string());
        }
        Some("Spotify".to_string())
    }

    pub fn sign_in_spotify(&self) -> Result<SpotifyAuthSummary, String> {
        let client_id = configured_client_id();
        let redirect_uri = configured_redirect_uri();
        let callback_addr = redirect_socket_addr(&redirect_uri)
            .filter(|a| a.ip().is_loopback())
            .ok_or_else(|| {
                format!(
                    "Invalid Spotify redirect URI '{redirect_uri}': must be an http://127.0.0.1:<port>/... loopback URL."
                )
            })?;
        let callback_path = redirect_callback_path(&redirect_uri);

        static SIGN_IN_SEQ: AtomicU64 = AtomicU64::new(1);
        let sign_in_id = SIGN_IN_SEQ.fetch_add(1, Ordering::Relaxed);
        let cancelled = Arc::new(AtomicBool::new(false));
        let timed_out = Arc::new(AtomicBool::new(false));
        let finished = Arc::new(AtomicBool::new(false));
        let notify = Arc::new(Notify::new());

        {
            let mut active_guard = lock_unpoisoned(&self.inner.active_sign_in);
            if active_guard.is_some() {
                return Err("Spotify sign-in is already in progress.".to_string());
            }
            *active_guard = Some(ActiveSignIn {
                id: sign_in_id,
                cancelled: Arc::clone(&cancelled),
                notify: Arc::clone(&notify),
                callback_addr,
                callback_path: callback_path.clone(),
            });
        }

        let _guard = ActiveSignInGuard {
            inner: Arc::clone(&self.inner),
            id: sign_in_id,
            finished: Arc::clone(&finished),
            notify: Arc::clone(&notify),
        };

        let watchdog_cancelled = Arc::clone(&cancelled);
        let watchdog_timed_out = Arc::clone(&timed_out);
        let watchdog_finished = Arc::clone(&finished);
        let watchdog_notify = Arc::clone(&notify);
        let watchdog_path = callback_path;
        self.inner.runtime.spawn(async move {
            let notified = watchdog_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if !watchdog_cancelled.load(Ordering::SeqCst)
                && !watchdog_finished.load(Ordering::SeqCst)
                && tokio::time::timeout(SIGN_IN_TIMEOUT, notified)
                    .await
                    .is_err()
                && !watchdog_finished.load(Ordering::SeqCst)
                && !watchdog_cancelled.load(Ordering::SeqCst)
            {
                watchdog_timed_out.store(true, Ordering::SeqCst);
            }

            if watchdog_finished.load(Ordering::SeqCst) {
                return;
            }

            if watchdog_cancelled.load(Ordering::SeqCst)
                || watchdog_timed_out.load(Ordering::SeqCst)
            {
                for _ in 0..12 {
                    if watchdog_finished.load(Ordering::SeqCst) {
                        break;
                    }
                    let path_clone = watchdog_path.clone();
                    let woke = tokio::task::spawn_blocking(move || {
                        unblock_oauth_listener(callback_addr, &path_clone)
                    })
                    .await
                    .unwrap_or(false);
                    if woke {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            }
        });

        let oauth_client =
            OAuthClientBuilder::new(&client_id, &redirect_uri, SPOTIFY_SCOPES.to_vec())
                .open_in_browser()
                .with_custom_message(
                    "Spotify connected! You can close this tab and return to Muzak.",
                )
                .build()
                .map_err(|err| format!("Failed to configure Spotify OAuth client: {err}"))?;

        if cancelled.load(Ordering::SeqCst) {
            return Err("Spotify sign-in cancelled.".to_string());
        }
        if timed_out.load(Ordering::SeqCst) {
            return Err("Spotify sign-in timed out after 3 minutes.".to_string());
        }

        let token = match oauth_client.get_access_token() {
            Ok(token) => {
                if cancelled.load(Ordering::SeqCst) {
                    return Err("Spotify sign-in cancelled.".to_string());
                }
                if timed_out.load(Ordering::SeqCst) {
                    return Err("Spotify sign-in timed out after 3 minutes.".to_string());
                }
                token
            }
            Err(err) => {
                if cancelled.load(Ordering::SeqCst) {
                    return Err("Spotify sign-in cancelled.".to_string());
                }
                if timed_out.load(Ordering::SeqCst) {
                    return Err("Spotify sign-in timed out after 3 minutes.".to_string());
                }
                return Err(format_oauth_error(&err));
            }
        };

        self.finalize_oauth_sign_in(
            client_id,
            redirect_uri,
            token.access_token,
            token.refresh_token,
            token.expires_at,
            || {
                if cancelled.load(Ordering::SeqCst) {
                    return Err("Spotify sign-in cancelled.".to_string());
                }
                if timed_out.load(Ordering::SeqCst) {
                    return Err("Spotify sign-in timed out after 3 minutes.".to_string());
                }
                Ok(())
            },
        )
    }

    pub fn complete_oauth_code_sign_in(
        &self,
        client_id: &str,
        redirect_uri: &str,
        code: &str,
        code_verifier: &str,
    ) -> Result<SpotifyAuthSummary, String> {
        let client_id = client_id.trim();
        if client_id.is_empty() {
            return Err("Spotify OAuth client_id cannot be empty.".to_string());
        }
        let redirect_uri = redirect_uri.trim();
        if redirect_uri.is_empty() {
            return Err("Spotify OAuth redirect_uri cannot be empty.".to_string());
        }
        Url::parse(redirect_uri).map_err(|_| {
            format!("Invalid Spotify OAuth redirect_uri '{redirect_uri}': must be a valid URL.")
        })?;
        let code = code.trim();
        if code.is_empty() {
            return Err("Spotify OAuth authorization code cannot be empty.".to_string());
        }
        let code_verifier = code_verifier.trim();
        if code_verifier.is_empty() {
            return Err("Spotify OAuth code_verifier cannot be empty.".to_string());
        }

        let start_gen = self.inner.auth_generation.load(Ordering::Acquire);
        let check_auth_gen = || {
            if self.inner.auth_generation.load(Ordering::Acquire) != start_gen {
                Err("Spotify sign-in cancelled.".to_string())
            } else {
                Ok(())
            }
        };

        let resp = self
            .inner
            .http
            .post(SPOTIFY_TOKEN_URL)
            .form(&[
                ("grant_type", "authorization_code"),
                ("code", code),
                ("redirect_uri", redirect_uri),
                ("client_id", client_id),
                ("code_verifier", code_verifier),
            ])
            .send()
            .map_err(|err| format!("Spotify OAuth token exchange request failed: {err}"))?;
        let status = resp.status();
        let body = resp
            .text()
            .map_err(|err| format!("Failed to read Spotify OAuth token response: {err}"))?;
        if !status.is_success() {
            return Err(format_spotify_oauth_token_error(status, &body));
        }

        let (access_token, refresh_token, expires_in) =
            parse_spotify_oauth_token_response(&body)?;
        check_auth_gen()?;
        let expires_at = Instant::now()
            .checked_add(expires_in)
            .unwrap_or_else(|| Instant::now() + Duration::from_secs(DEFAULT_OAUTH_EXPIRES_IN_SECS));

        self.finalize_oauth_sign_in(
            client_id.to_string(),
            redirect_uri.to_string(),
            access_token,
            refresh_token,
            expires_at,
            check_auth_gen,
        )
    }

    fn finalize_oauth_sign_in(
        &self,
        client_id: String,
        redirect_uri: String,
        access_token: String,
        refresh_token: String,
        expires_at: Instant,
        abort_check: impl Fn() -> Result<(), String>,
    ) -> Result<SpotifyAuthSummary, String> {
        let profile = self.fetch_user_profile_with_token(&access_token).ok();
        abort_check()?;
        if let Some(ref profile) = profile
            && matches!(profile.product.as_deref(), Some("free" | "open"))
        {
            return Err("Spotify playback requires a Spotify Premium account.".to_string());
        }

        let (session, reusable_credentials) = self.connect_session_with_credentials(
            &client_id,
            Credentials::with_access_token(&access_token),
        )?;

        let session_username = non_empty_trimmed(Some(session.username().as_str()))
            .filter(|name| !name.eq_ignore_ascii_case("UNKNOWN"))
            .map(ToOwned::to_owned);
        let profile_id = profile
            .as_ref()
            .and_then(|p| non_empty_trimmed(p.id.as_deref()).map(ToOwned::to_owned));
        let reusable_username = reusable_credentials
            .as_ref()
            .and_then(|c| non_empty_trimmed(c.username.as_deref()).map(ToOwned::to_owned));

        let username = session_username.or(profile_id).or(reusable_username);
        let display_name = profile
            .as_ref()
            .and_then(|p| non_empty_trimmed(p.display_name.as_deref()).map(ToOwned::to_owned))
            .or_else(|| username.clone());

        let persisted = SpotifyAuthCredentials {
            username: username.clone(),
            display_name: display_name.clone(),
            client_id,
            redirect_uri,
            refresh_token,
            librespot_credentials: reusable_credentials,
        };

        let previous_session = {
            let mut auth_guard = lock_unpoisoned(&self.inner.auth);
            if let Err(err) = abort_check() {
                drop(auth_guard);
                session.shutdown();
                return Err(err);
            }
            if let Err(err) = save_spotify_credentials_to(&self.inner.config_path, &persisted) {
                drop(auth_guard);
                session.shutdown();
                return Err(err);
            }
            self.inner.auth_generation.fetch_add(1, Ordering::AcqRel);
            *auth_guard = Some(persisted);
            *lock_unpoisoned(&self.inner.cached_token) = Some(CachedAccessToken {
                access_token,
                expires_at,
            });
            lock_unpoisoned(&self.inner.session).replace(session)
        };
        if let Some(previous) = previous_session {
            previous.shutdown();
        }

        Ok(SpotifyAuthSummary {
            display_name,
            username,
        })
    }

    pub fn cancel_sign_in(&self) {
        let active_guard = lock_unpoisoned(&self.inner.active_sign_in);
        if let Some(active) = active_guard.as_ref() {
            active.cancelled.store(true, Ordering::SeqCst);
            active.notify.notify_waiters();
            let addr = active.callback_addr;
            let path = active.callback_path.clone();
            self.inner.runtime.spawn_blocking(move || {
                let _ = unblock_oauth_listener(addr, &path);
            });
        }
    }

    pub fn sign_out_spotify(&self) -> Result<(), String> {
        self.cancel_sign_in();
        let (previous_session, clear_result) = {
            let mut auth_guard = lock_unpoisoned(&self.inner.auth);
            self.inner.auth_generation.fetch_add(1, Ordering::AcqRel);
            *auth_guard = None;
            *lock_unpoisoned(&self.inner.cached_token) = None;
            let previous_session = lock_unpoisoned(&self.inner.session).take();
            let clear_result = clear_spotify_credentials_at(&self.inner.config_path);
            (previous_session, clear_result)
        };
        if let Some(session) = previous_session {
            session.shutdown();
        }
        clear_result
    }

    pub fn ensure_session(&self) -> Result<Session, String> {
        if let Some(existing) = self.existing_valid_session() {
            return Ok(existing);
        }

        let (auth_gen, stored_err) = {
            let _connect_guard = lock_unpoisoned(&self.inner.session_connect_lock);
            if let Some(existing) = self.existing_valid_session() {
                return Ok(existing);
            }

            let (auth_gen, auth) = self.snapshot_auth()?;
            let mut stored_err: Option<String> = None;
            if let Some(ref saved_creds) = auth.librespot_credentials {
                match self.connect_session_with_credentials(&auth.client_id, saved_creds.clone()) {
                    Ok((session, reusable)) => {
                        return self.commit_connected_session(auth_gen, session, reusable);
                    }
                    Err(err) => {
                        stored_err = Some(err);
                    }
                }
            }
            (auth_gen, stored_err)
        };

        let (token_auth_gen, client_id, access_token) = {
            let _refresh_guard = lock_unpoisoned(&self.inner.token_refresh_lock);
            if let Some(existing) = self.existing_valid_session() {
                return Ok(existing);
            }
            let (cur_gen, auth) = self.snapshot_auth()?;
            if cur_gen != auth_gen {
                return Err("Spotify session was signed out.".to_string());
            }
            let token = self
                .refresh_oauth_token_only(cur_gen, &auth)
                .map_err(|refresh_err| match stored_err {
                    Some(ref stored) => format!(
                        "Failed to reconnect Spotify session ({stored}); OAuth refresh failed: {refresh_err}"
                    ),
                    None => format!("Failed to refresh Spotify session token: {refresh_err}"),
                })?;
            (cur_gen, auth.client_id, token.access_token)
        };

        let _connect_guard = lock_unpoisoned(&self.inner.session_connect_lock);
        if let Some(existing) = self.existing_valid_session() {
            return Ok(existing);
        }
        if self.inner.auth_generation.load(Ordering::Acquire) != token_auth_gen {
            return Err("Spotify session was signed out.".to_string());
        }

        let (session, reusable) = self.connect_session_with_credentials(
            &client_id,
            Credentials::with_access_token(&access_token),
        )?;

        self.commit_connected_session(token_auth_gen, session, reusable)
    }

    pub fn access_token(&self) -> Result<String, String> {
        if let Some(token) = self.valid_cached_access_token() {
            return Ok(token);
        }

        let (auth_gen, oauth_err) = {
            let _refresh_guard = lock_unpoisoned(&self.inner.token_refresh_lock);
            if let Some(token) = self.valid_cached_access_token() {
                return Ok(token);
            }

            let (auth_gen, auth) = self.snapshot_auth()?;
            if !auth.refresh_token.trim().is_empty() {
                match self.refresh_oauth_token_only(auth_gen, &auth) {
                    Ok(token) => return Ok(token.access_token),
                    Err(err) => (auth_gen, Some(err)),
                }
            } else {
                (auth_gen, None)
            }
        };

        let session = self.ensure_session().map_err(|session_err| {
            if let Some(ref err) = oauth_err {
                format!("Failed to refresh Spotify token ({err}); session fallback failed: {session_err}")
            } else {
                session_err
            }
        })?;

        let login5_token = self
            .inner
            .runtime
            .block_on(async {
                tokio::time::timeout(METADATA_FETCH_TIMEOUT, session.login5().auth_token()).await
            })
            .map_err(|_| "Timed out acquiring Spotify login5 access token.".to_string())?
            .map_err(|err| {
                if let Some(ref oauth) = oauth_err {
                    format!(
                        "Failed to refresh Spotify token ({oauth}); login5 fallback failed: {err}"
                    )
                } else {
                    format!("Failed to acquire Spotify access token via login5: {err}")
                }
            })?;

        let elapsed = login5_token
            .timestamp
            .elapsed()
            .unwrap_or(Duration::ZERO);
        let remaining = login5_token.expires_in.saturating_sub(elapsed);
        let expires_at = Instant::now() + remaining;

        {
            let auth_guard = lock_unpoisoned(&self.inner.auth);
            if self.inner.auth_generation.load(Ordering::Acquire) != auth_gen
                || !auth_guard.as_ref().is_some_and(has_usable_auth)
            {
                return Err("Spotify session was signed out.".to_string());
            }
            *lock_unpoisoned(&self.inner.cached_token) = Some(CachedAccessToken {
                access_token: login5_token.access_token.clone(),
                expires_at,
            });
        }

        Ok(login5_token.access_token)
    }

    pub fn fetch_home(&self) -> Result<Vec<HomeShelf>, String> {
        if !self.is_authenticated() {
            return Err("Sign in to Spotify to load your home feed.".to_string());
        }

        let mut shelves = Vec::new();
        let mut any_success = false;
        let mut last_err: Option<String> = None;

        match self.api_get_json(&["me", "player", "recently-played"], &[("limit", "12")]) {
            Ok(resp) => {
                any_success = true;
                let mut seen = HashSet::new();
                let mut items = Vec::new();
                if let Some(arr) = resp.get("items").and_then(Value::as_array) {
                    for entry in arr {
                        if let Some(track) = entry
                            .get("track")
                            .and_then(|v| parse_spotify_track_json(v, None, None, None, None, false))
                            && seen.insert(track.video_id.clone())
                        {
                            items.push(ShelfItem::Track(track));
                        }
                    }
                }
                if !items.is_empty() {
                    shelves.push(HomeShelf {
                        title: "Recently played".to_string(),
                        layout: ShelfLayout::TrackList,
                        items,
                    });
                }
            }
            Err(err) => last_err = Some(err),
        }

        let top_tracks_resp = match self.api_get_json(
            &["me", "top", "tracks"],
            &[("limit", "10"), ("time_range", "short_term")],
        ) {
            Ok(resp)
                if resp
                    .get("items")
                    .and_then(Value::as_array)
                    .is_some_and(|arr| !arr.is_empty()) =>
            {
                Ok(resp)
            }
            Ok(_) | Err(_) => self.api_get_json(
                &["me", "top", "tracks"],
                &[("limit", "10"), ("time_range", "medium_term")],
            ),
        };

        match top_tracks_resp {
            Ok(resp) => {
                any_success = true;
                let mut seen = HashSet::new();
                let mut items = Vec::new();
                if let Some(arr) = resp.get("items").and_then(Value::as_array) {
                    for entry in arr {
                        if let Some(track) =
                            parse_spotify_track_json(entry, None, None, None, None, false)
                            && seen.insert(track.video_id.clone())
                        {
                            items.push(ShelfItem::Track(track));
                        }
                    }
                }
                if !items.is_empty() {
                    shelves.push(HomeShelf {
                        title: "Top tracks".to_string(),
                        layout: ShelfLayout::TrackList,
                        items,
                    });
                }
            }
            Err(err) => last_err = Some(err),
        }

        match self.api_get_json(&["me", "playlists"], &[("limit", "12")]) {
            Ok(resp) => {
                any_success = true;
                let mut items = Vec::new();
                if let Some(arr) = resp.get("items").and_then(Value::as_array) {
                    for entry in arr {
                        if let Some(summary) = parse_spotify_playlist_summary_json(entry) {
                            items.push(ShelfItem::Browse(summary));
                        }
                    }
                }
                if !items.is_empty() {
                    shelves.push(HomeShelf {
                        title: "Your playlists".to_string(),
                        layout: ShelfLayout::CardGrid,
                        items,
                    });
                }
            }
            Err(err) => last_err = Some(err),
        }

        let top_artists_resp = match self.api_get_json(
            &["me", "top", "artists"],
            &[("limit", "10"), ("time_range", "short_term")],
        ) {
            Ok(resp)
                if resp
                    .get("items")
                    .and_then(Value::as_array)
                    .is_some_and(|arr| !arr.is_empty()) =>
            {
                Ok(resp)
            }
            Ok(_) | Err(_) => self.api_get_json(
                &["me", "top", "artists"],
                &[("limit", "10"), ("time_range", "medium_term")],
            ),
        };

        match top_artists_resp {
            Ok(resp) => {
                any_success = true;
                let mut items = Vec::new();
                if let Some(arr) = resp.get("items").and_then(Value::as_array) {
                    for entry in arr {
                        if let Some(summary) = parse_spotify_artist_summary_json(entry) {
                            items.push(ShelfItem::Browse(summary));
                        }
                    }
                }
                if !items.is_empty() {
                    shelves.push(HomeShelf {
                        title: "Top artists".to_string(),
                        layout: ShelfLayout::CardGrid,
                        items,
                    });
                }
            }
            Err(err) => last_err = Some(err),
        }

        if !any_success {
            return Err(
                last_err.unwrap_or_else(|| "Failed to load Spotify home shelves.".to_string())
            );
        }

        self.enrich_liked_flags_in_shelves(&mut shelves);
        Ok(shelves)
    }

    pub fn search(&self, query: &str, filter: SearchFilter) -> Result<SearchResults, String> {
        let trimmed = query.trim();
        let mut results = SearchResults {
            query: trimmed.to_string(),
            filter,
            ..Default::default()
        };
        if trimmed.is_empty() {
            return Ok(results);
        }
        if !self.is_authenticated() {
            return Err("Sign in to Spotify to search the Spotify catalog.".to_string());
        }

        let search_type = match filter {
            SearchFilter::All => "track,album,artist,playlist",
            SearchFilter::Songs => "track",
            SearchFilter::Albums => "album",
            SearchFilter::Artists => "artist",
            SearchFilter::Playlists => "playlist",
        };

        let resp = self.api_get_json(
            &["search"],
            &[("q", trimmed), ("type", search_type), ("limit", "20")],
        )?;

        if let Some(items) = resp.pointer("/tracks/items").and_then(Value::as_array) {
            let mut seen = HashSet::new();
            for item in items {
                if let Some(track) = parse_spotify_track_json(item, None, None, None, None, false)
                    && seen.insert(track.video_id.clone())
                {
                    results.songs.push(track);
                }
            }
        }

        if let Some(items) = resp.pointer("/albums/items").and_then(Value::as_array) {
            let mut seen = HashSet::new();
            for item in items {
                if let Some(summary) = parse_spotify_album_summary_json(item)
                    && seen.insert(summary.browse_id.clone())
                {
                    results.albums.push(summary);
                }
            }
        }

        if let Some(items) = resp.pointer("/artists/items").and_then(Value::as_array) {
            let mut seen = HashSet::new();
            for item in items {
                if let Some(summary) = parse_spotify_artist_summary_json(item)
                    && seen.insert(summary.browse_id.clone())
                {
                    results.artists.push(summary);
                }
            }
        }

        if let Some(items) = resp.pointer("/playlists/items").and_then(Value::as_array) {
            let mut seen = HashSet::new();
            for item in items {
                if let Some(summary) = parse_spotify_playlist_summary_json(item)
                    && seen.insert(summary.browse_id.clone())
                {
                    results.playlists.push(summary);
                }
            }
        }

        results.top_result = results
            .songs
            .first()
            .cloned()
            .map(ShelfItem::Track)
            .or_else(|| results.artists.first().cloned().map(ShelfItem::Browse))
            .or_else(|| results.albums.first().cloned().map(ShelfItem::Browse))
            .or_else(|| results.playlists.first().cloned().map(ShelfItem::Browse));

        Ok(results)
    }

    pub fn browse_collection(
        &self,
        browse_id: &str,
        fallback_kind: BrowseKind,
    ) -> Result<CollectionDetail, String> {
        if !self.is_authenticated() {
            return Err("Sign in to Spotify to view this collection.".to_string());
        }

        let (kind, raw_id) = parse_spotify_collection_id(browse_id, fallback_kind);
        if raw_id.is_empty() {
            return Err("Invalid Spotify collection ID.".to_string());
        }

        match kind {
            BrowseKind::Album => self.browse_album(&raw_id),
            BrowseKind::Playlist => self.browse_playlist(&raw_id),
            BrowseKind::Artist => self.browse_artist(&raw_id),
        }
    }

    pub fn fetch_library(&self) -> Result<LibraryData, String> {
        if !self.is_authenticated() {
            return Err("Sign in to Spotify to load your library.".to_string());
        }

        let (liked_result, playlists_result, albums_result, artists_result) =
            std::thread::scope(|scope| {
                let playlists_handle = scope.spawn(|| self.fetch_library_playlists());
                let albums_handle = scope.spawn(|| self.fetch_library_albums());
                let artists_handle = scope.spawn(|| self.fetch_library_followed_artists());

                let liked_result = self.fetch_library_liked_songs();

                let playlists_result = playlists_handle.join().unwrap_or_else(|_| {
                    Err("Spotify playlists fetch thread panicked.".to_string())
                });
                let albums_result = albums_handle
                    .join()
                    .unwrap_or_else(|_| Err("Spotify albums fetch thread panicked.".to_string()));
                let artists_result = artists_handle
                    .join()
                    .unwrap_or_else(|_| Err("Spotify artists fetch thread panicked.".to_string()));

                (liked_result, playlists_result, albums_result, artists_result)
            });

        let mut library = LibraryData::default();
        let mut liked_track_artists: Vec<SpotifyArtistCandidate> = Vec::new();
        let mut any_success = false;
        let mut last_err: Option<String> = None;

        match liked_result {
            Ok((tracks, candidates)) => {
                any_success = true;
                library.liked_songs = tracks;
                liked_track_artists = candidates;
            }
            Err(err) => last_err = Some(err),
        }

        match playlists_result {
            Ok(playlists) => {
                any_success = true;
                library.playlists = playlists;
            }
            Err(err) => last_err = Some(err),
        }

        match albums_result {
            Ok(albums) => {
                any_success = true;
                library.albums = albums;
            }
            Err(err) => last_err = Some(err),
        }

        if !any_success {
            return Err(last_err.unwrap_or_else(|| "Failed to load Spotify library.".to_string()));
        }

        library.artists = artists_result.unwrap_or_default();
        if library.artists.is_empty() {
            library.artists = derive_spotify_library_artists(
                &library.albums,
                &liked_track_artists,
                &library.liked_songs,
            );
        }

        Ok(library)
    }

    fn fetch_library_liked_songs(
        &self,
    ) -> Result<(Vec<Track>, Vec<SpotifyArtistCandidate>), String> {
        let mut tracks = Vec::new();
        let mut artist_candidates = Vec::new();
        let mut seen = HashSet::new();
        paginate_spotify_offset_pages(
            MAX_SPOTIFY_LIKED_PAGES,
            |offset| {
                let offset_str = offset.to_string();
                self.api_get_json(&["me", "tracks"], &[("limit", "50"), ("offset", &offset_str)])
            },
            |resp| {
                collect_spotify_liked_tracks(resp, &mut tracks, &mut artist_candidates, &mut seen)
            },
        )?;
        Ok((tracks, artist_candidates))
    }

    fn fetch_library_playlists(&self) -> Result<Vec<BrowseSummary>, String> {
        let mut playlists = Vec::new();
        let mut seen = HashSet::new();
        paginate_spotify_offset_pages(
            MAX_SPOTIFY_SHELF_PAGES,
            |offset| {
                let offset_str = offset.to_string();
                self.api_get_json(
                    &["me", "playlists"],
                    &[("limit", "50"), ("offset", &offset_str)],
                )
            },
            |resp| collect_spotify_playlists(resp, &mut playlists, &mut seen),
        )?;
        Ok(playlists)
    }

    fn fetch_library_albums(&self) -> Result<Vec<BrowseSummary>, String> {
        let mut albums = Vec::new();
        let mut seen = HashSet::new();
        paginate_spotify_offset_pages(
            MAX_SPOTIFY_SHELF_PAGES,
            |offset| {
                let offset_str = offset.to_string();
                self.api_get_json(&["me", "albums"], &[("limit", "50"), ("offset", &offset_str)])
            },
            |resp| collect_spotify_saved_albums(resp, &mut albums, &mut seen),
        )?;
        Ok(albums)
    }

    fn fetch_library_followed_artists(&self) -> Result<Vec<BrowseSummary>, String> {
        paginate_spotify_followed_artists(MAX_SPOTIFY_SHELF_PAGES, |after| match after {
            Some(cursor) => self.api_get_json(
                &["me", "following"],
                &[("type", "artist"), ("limit", "50"), ("after", cursor)],
            ),
            None => self.api_get_json(&["me", "following"], &[("type", "artist"), ("limit", "50")]),
        })
    }

    pub fn fetch_history(&self) -> Result<Vec<HistorySection>, String> {
        if !self.is_authenticated() {
            return Err("Sign in to Spotify to load listening history.".to_string());
        }

        let resp = self.api_get_json(&["me", "player", "recently-played"], &[("limit", "50")])?;
        let mut entries = Vec::new();
        if let Some(items) = resp.get("items").and_then(Value::as_array) {
            for item in items {
                let played_at = item
                    .get("played_at")
                    .and_then(Value::as_str)
                    .and_then(parse_iso8601_epoch_secs);
                if let Some(track) = item
                    .get("track")
                    .and_then(|v| parse_spotify_track_json(v, None, None, None, None, false))
                {
                    entries.push((played_at, track));
                }
            }
        }

        Ok(group_recently_played(entries, now_epoch_secs()))
    }

    pub fn fetch_up_next(&self, track_id: &str) -> Result<Vec<Track>, String> {
        if !self.is_authenticated() {
            return Err("Sign in to Spotify to load up next tracks.".to_string());
        }

        let seed_id = parse_spotify_track_id(track_id);
        if seed_id.is_empty() {
            return Err("Invalid Spotify track ID.".to_string());
        }

        let mut seen = HashSet::new();
        seen.insert(seed_id.clone());
        let mut results = Vec::new();

        let mut artist_ids: Vec<String> = Vec::new();
        let mut album_id: Option<String> = None;

        if let Ok(track_json) = self.api_get_json(&["tracks", &seed_id], &[]) {
            if let Some(artists) = track_json.get("artists").and_then(Value::as_array) {
                for artist in artists {
                    if let Some(id) = artist
                        .get("id")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|id| is_valid_spotify_id(id))
                    {
                        artist_ids.push(id.to_string());
                    }
                }
            }
            album_id = track_json
                .pointer("/album/id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|id| is_valid_spotify_id(id))
                .map(ToOwned::to_owned);
        } else if let Ok(session) = self.ensure_session()
            && let Ok(spotify_id) = SpotifyId::from_base62(&seed_id)
        {
            let uri = SpotifyUri::Track { id: spotify_id };
            if let Ok(meta) = self.fetch_spclient_track(&session, &uri) {
                for artist in meta.artists.iter() {
                    if let Ok(id) = artist.id.to_id() {
                        artist_ids.push(id);
                    }
                }
                if let Ok(id) = meta.album.id.to_id() {
                    album_id = Some(id);
                }
            }
        }

        for artist_id in artist_ids.iter().take(2) {
            if results.len() >= MAX_UP_NEXT_TRACKS {
                break;
            }
            if let Ok(top_resp) = self.fetch_artist_top_tracks_json(artist_id)
                && let Some(tracks) = top_resp.get("tracks").and_then(Value::as_array)
            {
                for item in tracks {
                    if results.len() >= MAX_UP_NEXT_TRACKS {
                        break;
                    }
                    if let Some(track) =
                        parse_spotify_track_json(item, None, None, None, None, false)
                        && seen.insert(track.video_id.clone())
                    {
                        results.push(track);
                    }
                }
            }
        }

        if results.len() < MAX_UP_NEXT_TRACKS
            && let Some(ref album_id) = album_id
            && let Ok(album_detail) = self.browse_album(album_id)
        {
            for track in album_detail.tracks {
                if results.len() >= MAX_UP_NEXT_TRACKS {
                    break;
                }
                if seen.insert(track.video_id.clone()) {
                    results.push(track);
                }
            }
        }

        if results.len() < MAX_UP_NEXT_TRACKS
            && let Ok(top_resp) = self.api_get_json(
                &["me", "top", "tracks"],
                &[("limit", "20"), ("time_range", "short_term")],
            )
            && let Some(items) = top_resp.get("items").and_then(Value::as_array)
        {
            for item in items {
                if results.len() >= MAX_UP_NEXT_TRACKS {
                    break;
                }
                if let Some(track) =
                    parse_spotify_track_json(item, None, None, None, None, false)
                    && seen.insert(track.video_id.clone())
                {
                    results.push(track);
                }
            }
        }

        if results.len() < MAX_UP_NEXT_TRACKS
            && let Ok(saved_resp) = self.api_get_json(&["me", "tracks"], &[("limit", "20")])
            && let Some(items) = saved_resp.get("items").and_then(Value::as_array)
        {
            for entry in items {
                if results.len() >= MAX_UP_NEXT_TRACKS {
                    break;
                }
                if let Some(track) = entry
                    .get("track")
                    .and_then(|v| parse_spotify_track_json(v, None, None, None, None, true))
                    && seen.insert(track.video_id.clone())
                {
                    results.push(track);
                }
            }
        }

        results.truncate(MAX_UP_NEXT_TRACKS);
        Ok(results)
    }

    pub fn set_like(&self, track_id: &str, liked: bool) -> Result<(), String> {
        if !self.is_authenticated() {
            return Err("Sign in to Spotify to save or remove liked songs.".to_string());
        }

        let raw_id = parse_spotify_track_id(track_id);
        if !is_valid_spotify_id(&raw_id) {
            return Err("Invalid Spotify track ID.".to_string());
        }

        let method = if liked { Method::PUT } else { Method::DELETE };
        let url = build_spotify_api_url(&["me", "tracks"], &[("ids", raw_id.as_str())])?;
        self.api_request_empty(method, url)
    }

    pub fn create_playlist(
        &self,
        title: &str,
        description: &str,
        is_public: bool,
        track_ids: &[String],
    ) -> Result<BrowseSummary, String> {
        if !self.is_authenticated() {
            return Err("Sign in to Spotify to create playlists.".to_string());
        }

        let trimmed_title = title.trim();
        if trimmed_title.is_empty() {
            return Err("Playlist title cannot be empty.".to_string());
        }

        let cleaned_track_ids: Vec<String> = track_ids
            .iter()
            .map(|id| id.trim().to_string())
            .filter(|id| !id.is_empty())
            .collect();
        if !cleaned_track_ids.is_empty() {
            let _ = normalize_spotify_track_uris(&cleaned_track_ids)?;
        }

        let url = build_spotify_api_url(&["me", "playlists"], &[])?;
        let body = build_create_playlist_body(trimmed_title, description.trim(), is_public);
        let resp = self.api_request_json(Method::POST, url, Some(&body))?;

        let mut summary = parse_spotify_playlist_summary_json(&resp)
            .or_else(|| {
                let id = non_empty_trimmed(resp.get("id").and_then(Value::as_str))?;
                if !is_valid_spotify_id(id) {
                    return None;
                }
                let name = non_empty_trimmed(resp.get("name").and_then(Value::as_str))
                    .unwrap_or(trimmed_title)
                    .to_string();
                let owner = non_empty_trimmed(
                    resp.pointer("/owner/display_name")
                        .and_then(Value::as_str)
                        .or_else(|| resp.pointer("/owner/id").and_then(Value::as_str)),
                );
                Some(BrowseSummary {
                    provider: MusicProvider::Spotify,
                    browse_id: format!("spotify:playlist:{id}"),
                    title: name,
                    subtitle: format_playlist_subtitle(owner, Some(0)),
                    kind: BrowseKind::Playlist,
                    thumbnail_url: pick_best_web_image(resp.get("images")),
                    playlist_id: Some(id.to_string()),
                    artist_browse_id: None,
                    artist_name: None,
                })
            })
            .ok_or_else(|| "Spotify did not return a valid playlist ID.".to_string())?;

        if !cleaned_track_ids.is_empty() {
            let added = self.add_to_playlist(&summary.browse_id, &cleaned_track_ids)?;
            let owner = non_empty_trimmed(
                resp.pointer("/owner/display_name")
                    .and_then(Value::as_str)
                    .or_else(|| resp.pointer("/owner/id").and_then(Value::as_str)),
            );
            summary.subtitle = format_playlist_subtitle(owner, Some(added as u64));
        }

        Ok(summary)
    }

    pub fn add_to_playlist(
        &self,
        playlist_id: &str,
        track_ids: &[String],
    ) -> Result<usize, String> {
        if !self.is_authenticated() {
            return Err("Sign in to Spotify to edit playlists.".to_string());
        }

        let (kind, raw_playlist_id) = parse_spotify_collection_id(playlist_id, BrowseKind::Playlist);
        if kind != BrowseKind::Playlist || !is_valid_spotify_id(&raw_playlist_id) {
            return Err("Invalid Spotify playlist ID.".to_string());
        }

        let uris = normalize_spotify_track_uris(track_ids)?;
        for chunk in uris.chunks(100) {
            let url = build_spotify_api_url(&["playlists", &raw_playlist_id, "tracks"], &[])?;
            let body = build_add_tracks_body(chunk);
            let _ = self.api_request_json(Method::POST, url, Some(&body))?;
        }

        Ok(uris.len())
    }

    pub fn remove_from_playlist(
        &self,
        playlist_id: &str,
        track_ids: &[String],
    ) -> Result<usize, String> {
        if !self.is_authenticated() {
            return Err("Sign in to Spotify to edit playlists.".to_string());
        }

        let (kind, raw_playlist_id) = parse_spotify_collection_id(playlist_id, BrowseKind::Playlist);
        if kind != BrowseKind::Playlist || !is_valid_spotify_id(&raw_playlist_id) {
            return Err("Invalid Spotify playlist ID.".to_string());
        }

        let uris = normalize_spotify_track_uris(track_ids)?;
        for chunk in uris.chunks(100) {
            let url = build_spotify_api_url(&["playlists", &raw_playlist_id, "tracks"], &[])?;
            let body = build_remove_tracks_body(chunk);
            let _ = self.api_request_json(Method::DELETE, url, Some(&body))?;
        }

        Ok(uris.len())
    }

    pub fn fetch_track_metadata(&self, track_id: &str) -> Result<Track, String> {
        let raw_id = parse_spotify_track_id(track_id);
        if raw_id.is_empty() {
            return Err("Invalid Spotify track ID.".to_string());
        }

        if self.is_authenticated() {
            let web_err = match self.api_get_json(&["tracks", &raw_id], &[]) {
                Ok(resp) => {
                    if let Some(track) =
                        parse_spotify_track_json(&resp, None, None, None, None, false)
                    {
                        return Ok(track);
                    }
                    "Spotify returned incomplete track metadata.".to_string()
                }
                Err(err) => err,
            };

            if let Ok(session) = self.ensure_session()
                && let Ok(spotify_id) = SpotifyId::from_base62(&raw_id)
            {
                let uri = SpotifyUri::Track { id: spotify_id };
                if let Ok(meta) = self.fetch_spclient_track(&session, &uri) {
                    return Ok(track_from_librespot_metadata(&meta, None, None, None));
                }
            }

            if let Ok(oembed_track) = self.fetch_oembed_track_metadata(&raw_id) {
                return Ok(oembed_track);
            }

            return Err(web_err);
        }

        self.fetch_oembed_track_metadata(&raw_id).map_err(|err| {
            format!("Sign in to Spotify to load full track metadata ({err})")
        })
    }

    fn browse_album(&self, raw_id: &str) -> Result<CollectionDetail, String> {
        let canonical_id = format!("spotify:album:{raw_id}");
        let web_err = match self.api_get_json(&["albums", raw_id], &[]) {
            Ok(resp) => {
                let title = non_empty_trimmed(resp.get("name").and_then(Value::as_str))
                    .unwrap_or("Album")
                    .to_string();
                let (artist_browse_id, first_artist_name) =
                    first_artist_id_and_name(resp.get("artists"));
                let artists = join_artist_names(resp.get("artists"));
                let artist_name =
                    first_artist_name.or_else(|| (!artists.is_empty()).then(|| artists.clone()));
                let release_year = extract_release_year(&resp);
                let subtitle = match (artists.is_empty(), release_year) {
                    (false, Some(year)) => format!("{artists} · {year}"),
                    (false, None) => artists,
                    (true, Some(year)) => format!("Album · {year}"),
                    (true, None) => "Album".to_string(),
                };
                let thumbnail_url = pick_best_web_image(resp.get("images"));

                let mut tracks = Vec::new();
                let mut seen = HashSet::new();
                if let Some(items) = resp.pointer("/tracks/items").and_then(Value::as_array) {
                    for item in items {
                        if let Some(mut track) = parse_spotify_track_json(
                            item,
                            Some(&title),
                            Some(raw_id),
                            thumbnail_url.as_deref(),
                            None,
                            false,
                        ) && seen.insert(track.video_id.clone())
                        {
                            if track.artist_browse_id.is_none() {
                                track.artist_browse_id = artist_browse_id.clone();
                            }
                            tracks.push(track);
                        }
                    }
                }

                let mut next_url = resp
                    .pointer("/tracks/next")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned);
                let mut pages_fetched = 0usize;
                while let Some(url_str) = next_url.take() {
                    if tracks.len() >= MAX_COLLECTION_TRACKS || pages_fetched >= MAX_PAGINATION_PAGES
                    {
                        break;
                    }
                    let Ok(parsed_url) = Url::parse(&url_str) else {
                        break;
                    };
                    if !is_allowed_spotify_api_url(&parsed_url) {
                        break;
                    }
                    pages_fetched += 1;
                    let Ok(page) = self.api_get_url_json(parsed_url) else {
                        break;
                    };
                    if let Some(items) = page.get("items").and_then(Value::as_array) {
                        for item in items {
                            if tracks.len() >= MAX_COLLECTION_TRACKS {
                                break;
                            }
                            if let Some(mut track) = parse_spotify_track_json(
                                item,
                                Some(&title),
                                Some(raw_id),
                                thumbnail_url.as_deref(),
                                None,
                                false,
                            ) && seen.insert(track.video_id.clone())
                            {
                                if track.artist_browse_id.is_none() {
                                    track.artist_browse_id = artist_browse_id.clone();
                                }
                                tracks.push(track);
                            }
                        }
                    }
                    next_url = page
                        .get("next")
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned);
                }

                return Ok(CollectionDetail {
                    provider: MusicProvider::Spotify,
                    browse_id: canonical_id,
                    title,
                    subtitle,
                    kind: BrowseKind::Album,
                    thumbnail_url,
                    artist_browse_id,
                    artist_name,
                    tracks,
                    albums: Vec::new(),
                    more_tracks_browse_id: None,
                });
            }
            Err(err) => err,
        };

        let session = self.ensure_session().map_err(|_| web_err.clone())?;
        let spotify_id = SpotifyId::from_base62(raw_id).map_err(|_| web_err.clone())?;
        let uri = SpotifyUri::Album { id: spotify_id };
        let album = self
            .inner
            .runtime
            .block_on(async {
                tokio::time::timeout(
                    METADATA_FETCH_TIMEOUT,
                    librespot_metadata::Album::get(&session, &uri),
                )
                .await
            })
            .map_err(|_| web_err.clone())?
            .map_err(|_| web_err)?;

        let title = if album.name.trim().is_empty() {
            "Album".to_string()
        } else {
            album.name.clone()
        };
        let (artist_browse_id, first_artist_name) =
            first_librespot_artist_id_and_name(&album.artists);
        let artists: Vec<&str> = album
            .artists
            .iter()
            .map(|a| a.name.trim())
            .filter(|n| !n.is_empty())
            .collect();
        let artist_name =
            first_artist_name.or_else(|| (!artists.is_empty()).then(|| artists.join(", ")));
        let subtitle = if artists.is_empty() {
            "Album".to_string()
        } else {
            artists.join(", ")
        };
        let thumbnail_url =
            pick_best_metadata_image(&album.covers).or_else(|| pick_best_metadata_image(&album.cover_group));

        let track_uris: Vec<SpotifyUri> = album
            .tracks()
            .take(MAX_FALLBACK_METADATA_TRACKS)
            .cloned()
            .collect();
        let mut tracks = self.resolve_spclient_tracks(
            &session,
            &track_uris,
            Some(&title),
            Some(canonical_id.as_str()),
            thumbnail_url.as_deref(),
            None,
        );
        for track in &mut tracks {
            if track.album_browse_id.is_none() {
                track.album_browse_id = Some(canonical_id.clone());
            }
            if track.artist_browse_id.is_none() {
                track.artist_browse_id = artist_browse_id.clone();
            }
        }

        Ok(CollectionDetail {
            provider: MusicProvider::Spotify,
            browse_id: canonical_id,
            title,
            subtitle,
            kind: BrowseKind::Album,
            thumbnail_url,
            artist_browse_id,
            artist_name,
            tracks,
            albums: Vec::new(),
            more_tracks_browse_id: None,
        })
    }

    fn browse_playlist(&self, raw_id: &str) -> Result<CollectionDetail, String> {
        let canonical_id = format!("spotify:playlist:{raw_id}");
        let web_err = match self.api_get_json(&["playlists", raw_id], &[]) {
            Ok(resp) => {
                let title = non_empty_trimmed(resp.get("name").and_then(Value::as_str))
                    .unwrap_or("Playlist")
                    .to_string();
                let owner = non_empty_trimmed(
                    resp.pointer("/owner/display_name")
                        .and_then(Value::as_str)
                        .or_else(|| resp.pointer("/owner/id").and_then(Value::as_str)),
                );
                let total = resp
                    .pointer("/tracks/total")
                    .or_else(|| resp.pointer("/items/total"))
                    .and_then(Value::as_u64);
                let subtitle = format_playlist_subtitle(owner, total);
                let thumbnail_url = pick_best_web_image(resp.get("images"));

                let mut tracks = Vec::new();
                let mut seen = HashSet::new();

                let tracks_obj = resp.get("tracks").or_else(|| resp.get("items"));
                if let Some(items) = tracks_obj
                    .and_then(|t| t.get("items"))
                    .and_then(Value::as_array)
                {
                    collect_playlist_items(items, &canonical_id, &mut seen, &mut tracks);
                }

                let mut next_url = tracks_obj
                    .and_then(|t| t.get("next"))
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned);
                let mut pages_fetched = 0usize;
                while let Some(url_str) = next_url.take() {
                    if tracks.len() >= MAX_COLLECTION_TRACKS || pages_fetched >= MAX_PAGINATION_PAGES
                    {
                        break;
                    }
                    let Ok(parsed_url) = Url::parse(&url_str) else {
                        break;
                    };
                    if !is_allowed_spotify_api_url(&parsed_url) {
                        break;
                    }
                    pages_fetched += 1;
                    let Ok(page) = self.api_get_url_json(parsed_url) else {
                        break;
                    };
                    if let Some(items) = page.get("items").and_then(Value::as_array) {
                        collect_playlist_items(items, &canonical_id, &mut seen, &mut tracks);
                    }
                    next_url = page
                        .get("next")
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned);
                }

                return Ok(CollectionDetail {
                    provider: MusicProvider::Spotify,
                    browse_id: canonical_id,
                    title,
                    subtitle,
                    kind: BrowseKind::Playlist,
                    thumbnail_url,
                    artist_browse_id: None,
                    artist_name: None,
                    tracks,
                    albums: Vec::new(),
                    more_tracks_browse_id: None,
                });
            }
            Err(err) => err,
        };

        let session = self.ensure_session().map_err(|_| web_err.clone())?;
        let spotify_id = SpotifyId::from_base62(raw_id).map_err(|_| web_err.clone())?;
        let uri = SpotifyUri::Playlist {
            user: None,
            id: spotify_id,
        };
        let playlist = self
            .inner
            .runtime
            .block_on(async {
                tokio::time::timeout(
                    METADATA_FETCH_TIMEOUT,
                    librespot_metadata::Playlist::get(&session, &uri),
                )
                .await
            })
            .map_err(|_| web_err.clone())?
            .map_err(|_| web_err)?;

        let title = if playlist.name().trim().is_empty() {
            "Playlist".to_string()
        } else {
            playlist.name().to_string()
        };
        let owner = match &playlist.id {
            SpotifyUri::Playlist { user: Some(u), .. } if !u.trim().is_empty() => Some(u.as_str()),
            _ => None,
        };
        let total = u64::try_from(playlist.length).ok();
        let subtitle = format_playlist_subtitle(owner, total);

        let thumbnail_url = playlist
            .attributes
            .picture_sizes
            .iter()
            .find_map(|pic| non_empty_trimmed(Some(pic.url.as_str())).map(ToOwned::to_owned))
            .or_else(|| {
                if playlist.attributes.picture.is_empty() {
                    None
                } else {
                    FileId::from_raw(&playlist.attributes.picture)
                        .to_base16()
                        .ok()
                        .and_then(|hex| format_spotify_image_url(&hex))
                }
            });

        let track_uris: Vec<SpotifyUri> = playlist
            .tracks()
            .filter(|uri| matches!(uri, SpotifyUri::Track { .. }))
            .take(MAX_FALLBACK_METADATA_TRACKS)
            .cloned()
            .collect();

        let tracks = self.resolve_spclient_tracks(
            &session,
            &track_uris,
            None,
            None,
            None,
            Some(canonical_id.as_str()),
        );

        Ok(CollectionDetail {
            provider: MusicProvider::Spotify,
            browse_id: canonical_id,
            title,
            subtitle,
            kind: BrowseKind::Playlist,
            thumbnail_url,
            artist_browse_id: None,
            artist_name: None,
            tracks,
            albums: Vec::new(),
            more_tracks_browse_id: None,
        })
    }

    fn browse_artist(&self, raw_id: &str) -> Result<CollectionDetail, String> {
        let canonical_id = format!("spotify:artist:{raw_id}");
        let web_err = match self.api_get_json(&["artists", raw_id], &[]) {
            Ok(artist_resp) => {
                let title = non_empty_trimmed(artist_resp.get("name").and_then(Value::as_str))
                    .unwrap_or("Artist")
                    .to_string();
                let subtitle = format_artist_subtitle(&artist_resp);
                let thumbnail_url = pick_best_web_image(artist_resp.get("images"));

                let mut tracks = Vec::new();
                let mut seen = HashSet::new();
                if let Ok(top_resp) = self.fetch_artist_top_tracks_json(raw_id)
                    && let Some(arr) = top_resp.get("tracks").and_then(Value::as_array)
                {
                    for item in arr {
                        if let Some(mut track) =
                            parse_spotify_track_json(item, None, None, None, None, false)
                            && seen.insert(track.video_id.clone())
                        {
                            if track.artist_browse_id.is_none() {
                                track.artist_browse_id = Some(canonical_id.clone());
                            }
                            tracks.push(track);
                        }
                    }
                }

                let albums = self
                    .fetch_artist_albums_json(raw_id)
                    .map(|resp| parse_spotify_artist_albums_json(&resp, &canonical_id, &title))
                    .unwrap_or_default();

                return Ok(CollectionDetail {
                    provider: MusicProvider::Spotify,
                    browse_id: canonical_id.clone(),
                    title: title.clone(),
                    subtitle,
                    kind: BrowseKind::Artist,
                    thumbnail_url,
                    artist_browse_id: Some(canonical_id),
                    artist_name: Some(title),
                    tracks,
                    albums,
                    more_tracks_browse_id: None,
                });
            }
            Err(err) => err,
        };

        let session = self.ensure_session().map_err(|_| web_err.clone())?;
        let spotify_id = SpotifyId::from_base62(raw_id).map_err(|_| web_err.clone())?;
        let uri = SpotifyUri::Artist { id: spotify_id };
        let artist = self
            .inner
            .runtime
            .block_on(async {
                tokio::time::timeout(
                    METADATA_FETCH_TIMEOUT,
                    librespot_metadata::Artist::get(&session, &uri),
                )
                .await
            })
            .map_err(|_| web_err.clone())?
            .map_err(|_| web_err)?;

        let title = if artist.name.trim().is_empty() {
            "Artist".to_string()
        } else {
            artist.name.clone()
        };
        let thumbnail_url = pick_best_metadata_image(&artist.portrait_group)
            .or_else(|| pick_best_metadata_image(&artist.portraits));

        let country = session.country();
        let mut top_uris = artist.top_tracks.for_country(&country).0;
        if top_uris.is_empty()
            && let Some(first) = artist.top_tracks.0.first()
        {
            top_uris = first.tracks.0.clone();
        }
        top_uris.truncate(MAX_FALLBACK_METADATA_TRACKS);

        let mut tracks =
            self.resolve_spclient_tracks(&session, &top_uris, None, None, None, None);
        for track in &mut tracks {
            if track.artist_browse_id.is_none() {
                track.artist_browse_id = Some(canonical_id.clone());
            }
        }

        Ok(CollectionDetail {
            provider: MusicProvider::Spotify,
            browse_id: canonical_id.clone(),
            title: title.clone(),
            subtitle: "Artist".to_string(),
            kind: BrowseKind::Artist,
            thumbnail_url,
            artist_browse_id: Some(canonical_id),
            artist_name: Some(title),
            tracks,
            albums: Vec::new(),
            more_tracks_browse_id: None,
        })
    }

    fn fetch_artist_top_tracks_json(&self, artist_id: &str) -> Result<Value, String> {
        self.api_get_json(
            &["artists", artist_id, "top-tracks"],
            &[("market", "from_token")],
        )
        .or_else(|_| {
            self.api_get_json(&["artists", artist_id, "top-tracks"], &[("market", "US")])
        })
    }

    fn fetch_artist_albums_json(&self, artist_id: &str) -> Result<Value, String> {
        self.api_get_json(
            &["artists", artist_id, "albums"],
            &[
                ("include_groups", "album,single"),
                ("limit", "20"),
                ("market", "from_token"),
            ],
        )
        .or_else(|_| {
            self.api_get_json(
                &["artists", artist_id, "albums"],
                &[
                    ("include_groups", "album,single"),
                    ("limit", "20"),
                    ("market", "US"),
                ],
            )
        })
    }

    fn fetch_spclient_track(
        &self,
        session: &Session,
        uri: &SpotifyUri,
    ) -> Result<librespot_metadata::Track, String> {
        self.inner
            .runtime
            .block_on(async {
                tokio::time::timeout(
                    METADATA_FETCH_TIMEOUT,
                    librespot_metadata::Track::get(session, uri),
                )
                .await
            })
            .map_err(|_| "Timed out loading Spotify track metadata.".to_string())?
            .map_err(|err| format!("Failed to load Spotify track metadata: {err}"))
    }

    fn resolve_spclient_tracks(
        &self,
        session: &Session,
        uris: &[SpotifyUri],
        album_override: Option<&str>,
        album_id_override: Option<&str>,
        artwork_override: Option<&str>,
        playlist_id: Option<&str>,
    ) -> Vec<Track> {
        if session.is_invalid() {
            return Vec::new();
        }

        let track_uris: Vec<SpotifyUri> = uris
            .iter()
            .filter(|uri| matches!(uri, SpotifyUri::Track { .. }))
            .cloned()
            .collect();
        if track_uris.is_empty() {
            return Vec::new();
        }

        let session_clone = session.clone();
        let resolved: Vec<Option<librespot_metadata::Track>> =
            self.inner.runtime.block_on(async move {
                let semaphore = Arc::new(Semaphore::new(SPCLIENT_TRACK_CONCURRENCY));
                let mut handles = Vec::with_capacity(track_uris.len());
                for uri in track_uris {
                    let sem = Arc::clone(&semaphore);
                    let sess = session_clone.clone();
                    handles.push(tokio::spawn(async move {
                        let Ok(_permit) = sem.acquire_owned().await else {
                            return None;
                        };
                        if sess.is_invalid() {
                            return None;
                        }
                        tokio::time::timeout(
                            SPCLIENT_TRACK_BATCH_TIMEOUT,
                            librespot_metadata::Track::get(&sess, &uri),
                        )
                        .await
                        .ok()
                        .and_then(Result::ok)
                    }));
                }

                let mut out = Vec::with_capacity(handles.len());
                for handle in handles {
                    out.push(handle.await.ok().flatten());
                }
                out
            });

        let mut tracks = Vec::new();
        let mut seen = HashSet::new();
        for meta in resolved.into_iter().flatten() {
            let mut track = track_from_librespot_metadata(
                &meta,
                album_override,
                album_id_override,
                artwork_override,
            );
            track.playlist_id = playlist_id.map(ToOwned::to_owned);
            if seen.insert(track.video_id.clone()) {
                tracks.push(track);
            }
        }
        tracks
    }

    fn enrich_liked_flags_in_shelves(&self, shelves: &mut [HomeShelf]) {
        let mut unique_ids = Vec::new();
        let mut seen = HashSet::new();
        for shelf in shelves.iter() {
            for item in &shelf.items {
                if let ShelfItem::Track(track) = item
                    && is_valid_spotify_id(&track.video_id)
                    && seen.insert(track.video_id.clone())
                {
                    unique_ids.push(track.video_id.clone());
                    if unique_ids.len() >= 50 {
                        break;
                    }
                }
            }
            if unique_ids.len() >= 50 {
                break;
            }
        }
        if unique_ids.is_empty() {
            return;
        }

        let ids_param = unique_ids.join(",");
        let Ok(resp) = self.api_get_json(&["me", "tracks", "contains"], &[("ids", &ids_param)])
        else {
            return;
        };
        let Some(flags) = resp.as_array() else {
            return;
        };
        if flags.len() != unique_ids.len() {
            return;
        }

        let liked_set: HashSet<&str> = unique_ids
            .iter()
            .zip(flags.iter())
            .filter_map(|(id, flag)| flag.as_bool().filter(|&b| b).map(|_| id.as_str()))
            .collect();

        for shelf in shelves.iter_mut() {
            for item in &mut shelf.items {
                if let ShelfItem::Track(track) = item
                    && liked_set.contains(track.video_id.as_str())
                {
                    track.is_liked = true;
                }
            }
        }
    }

    fn fetch_user_profile_with_token(&self, access_token: &str) -> Result<SpotifyUserProfile, String> {
        let url = build_spotify_api_url(&["me"], &[])?;
        let resp = self
            .inner
            .http
            .get(url)
            .header(AUTHORIZATION, format!("Bearer {access_token}"))
            .send()
            .map_err(|err| format!("Spotify profile request failed: {err}"))?;
        let status = resp.status();
        let body = resp
            .text()
            .map_err(|err| format!("Failed to read Spotify profile response: {err}"))?;
        if !status.is_success() {
            return Err(format_spotify_http_error(status, &body));
        }
        serde_json::from_str(&body)
            .map_err(|err| format!("Failed to parse Spotify user profile: {err}"))
    }

    fn fetch_oembed_track_metadata(&self, raw_id: &str) -> Result<Track, String> {
        let track_url = format!("https://open.spotify.com/track/{raw_id}");
        let url = Url::parse_with_params(SPOTIFY_OEMBED_URL, &[("url", track_url.as_str())])
            .map_err(|err| format!("Failed to build Spotify oEmbed URL: {err}"))?;
        let resp = self
            .inner
            .http
            .get(url)
            .send()
            .map_err(|err| format!("Spotify oEmbed request failed: {err}"))?;
        let status = resp.status();
        let body = resp
            .text()
            .map_err(|err| format!("Failed to read Spotify oEmbed response: {err}"))?;
        if !status.is_success() {
            return Err(format!("Spotify oEmbed returned HTTP {}", status.as_u16()));
        }
        let json: Value = serde_json::from_str(&body)
            .map_err(|err| format!("Failed to parse Spotify oEmbed response: {err}"))?;
        parse_spotify_oembed_track_json(raw_id, &json)
            .ok_or_else(|| "Spotify oEmbed response was missing track title.".to_string())
    }

    fn connect_session_with_credentials(
        &self,
        client_id: &str,
        creds: Credentials,
    ) -> Result<(Session, Option<Credentials>), String> {
        let (cache_guard, cache) = create_ephemeral_credentials_cache_in(&self.inner.config_path);
        let mut config = SessionConfig::default();
        if !client_id.trim().is_empty() {
            config.client_id = client_id.trim().to_string();
        }

        let session = self
            .inner
            .runtime
            .block_on(async {
                let session = Session::new(config, cache.clone());
                tokio::time::timeout(SESSION_CONNECT_TIMEOUT, session.connect(creds, true))
                    .await
                    .map_err(|_| "Timed out connecting to Spotify.".to_string())?
                    .map_err(|err| format!("Spotify session connection failed: {err}"))?;
                Ok::<Session, String>(session)
            })?;

        let reusable = cache.as_ref().and_then(Cache::credentials);
        drop(cache_guard);
        Ok((session, reusable))
    }

    fn snapshot_auth(&self) -> Result<(u64, SpotifyAuthCredentials), String> {
        let auth_guard = lock_unpoisoned(&self.inner.auth);
        let auth_gen = self.inner.auth_generation.load(Ordering::Acquire);
        let auth = auth_guard
            .clone()
            .filter(has_usable_auth)
            .ok_or_else(|| "Not signed in to Spotify.".to_string())?;
        Ok((auth_gen, auth))
    }

    fn existing_valid_session(&self) -> Option<Session> {
        let auth_guard = lock_unpoisoned(&self.inner.auth);
        if !auth_guard.as_ref().is_some_and(has_usable_auth) {
            return None;
        }
        let session_guard = lock_unpoisoned(&self.inner.session);
        session_guard
            .as_ref()
            .filter(|existing| !existing.is_invalid())
            .cloned()
    }

    fn commit_connected_session(
        &self,
        auth_gen: u64,
        session: Session,
        reusable: Option<Credentials>,
    ) -> Result<Session, String> {
        let session_username = non_empty_trimmed(Some(session.username().as_str()))
            .filter(|name| !name.eq_ignore_ascii_case("UNKNOWN"))
            .map(ToOwned::to_owned);

        let previous_session = {
            let mut auth_guard = lock_unpoisoned(&self.inner.auth);
            if self.inner.auth_generation.load(Ordering::Acquire) != auth_gen
                || !auth_guard.as_ref().is_some_and(has_usable_auth)
            {
                drop(auth_guard);
                session.shutdown();
                return Err("Spotify session was signed out.".to_string());
            }
            if let Some(auth) = auth_guard.as_mut() {
                let mut changed = false;
                if let Some(new_creds) = reusable
                    && auth.librespot_credentials.as_ref() != Some(&new_creds)
                {
                    auth.librespot_credentials = Some(new_creds);
                    changed = true;
                }
                if auth.username.is_none()
                    && let Some(user) = session_username
                {
                    auth.username = Some(user);
                    changed = true;
                }
                if changed {
                    let _ = save_spotify_credentials_to(&self.inner.config_path, auth);
                }
            }
            lock_unpoisoned(&self.inner.session).replace(session.clone())
        };

        if let Some(previous) = previous_session {
            previous.shutdown();
        }
        Ok(session)
    }

    fn refresh_oauth_token_only(
        &self,
        auth_gen: u64,
        auth: &SpotifyAuthCredentials,
    ) -> Result<OAuthToken, String> {
        if auth.refresh_token.trim().is_empty() {
            return Err("No Spotify refresh token is stored.".to_string());
        }
        let oauth_client = OAuthClientBuilder::new(
            &auth.client_id,
            &auth.redirect_uri,
            SPOTIFY_SCOPES.to_vec(),
        )
        .build()
        .map_err(|err| format!("Failed to build Spotify OAuth client: {err}"))?;

        let token = self
            .inner
            .runtime
            .block_on(async {
                tokio::time::timeout(
                    OAUTH_REFRESH_TIMEOUT,
                    oauth_client.refresh_token_async(&auth.refresh_token),
                )
                .await
            })
            .map_err(|_| "Timed out refreshing Spotify access token.".to_string())?
            .map_err(|err| format!("Failed to refresh Spotify access token: {err}"))?;

        {
            let mut auth_guard = lock_unpoisoned(&self.inner.auth);
            if self.inner.auth_generation.load(Ordering::Acquire) != auth_gen
                || !auth_guard.as_ref().is_some_and(has_usable_auth)
            {
                return Err("Spotify session was signed out.".to_string());
            }
            *lock_unpoisoned(&self.inner.cached_token) = Some(CachedAccessToken {
                access_token: token.access_token.clone(),
                expires_at: token.expires_at,
            });
            if !token.refresh_token.trim().is_empty()
                && token.refresh_token != auth.refresh_token
                && let Some(current) = auth_guard.as_mut()
            {
                current.refresh_token = token.refresh_token.clone();
                let _ = save_spotify_credentials_to(&self.inner.config_path, current);
            }
        }

        Ok(token)
    }

    fn valid_cached_access_token(&self) -> Option<String> {
        let auth_guard = lock_unpoisoned(&self.inner.auth);
        if !auth_guard.as_ref().is_some_and(has_usable_auth) {
            return None;
        }
        let guard = lock_unpoisoned(&self.inner.cached_token);
        let cached = guard.as_ref()?;
        let now = Instant::now();
        if cached
            .expires_at
            .checked_duration_since(now)
            .is_some_and(|rem| rem > TOKEN_EXPIRY_MARGIN)
        {
            Some(cached.access_token.clone())
        } else {
            None
        }
    }

    fn invalidate_cached_access_token(&self) {
        *lock_unpoisoned(&self.inner.cached_token) = None;
    }

    fn api_get_json(&self, segments: &[&str], query: &[(&str, &str)]) -> Result<Value, String> {
        let url = build_spotify_api_url(segments, query)?;
        self.api_get_url_json(url)
    }

    fn api_get_url_json(&self, url: Url) -> Result<Value, String> {
        if !is_allowed_spotify_api_url(&url) {
            return Err("Refusing to send Spotify credentials to untrusted URL.".to_string());
        }
        let body = self.api_request_body(Method::GET, url)?;
        serde_json::from_str(&body)
            .map_err(|err| format!("Failed to parse Spotify API response: {err}"))
    }

    fn api_request_empty(&self, method: Method, url: Url) -> Result<(), String> {
        let _ = self.api_request_body(method, url)?;
        Ok(())
    }

    fn api_request_json(
        &self,
        method: Method,
        url: Url,
        json_body: Option<&Value>,
    ) -> Result<Value, String> {
        let body = self.api_request_body_with_json(method, url, json_body)?;
        if body.trim().is_empty() {
            return Ok(Value::Null);
        }
        serde_json::from_str(&body)
            .map_err(|err| format!("Failed to parse Spotify API response: {err}"))
    }

    fn api_request_body(&self, method: Method, url: Url) -> Result<String, String> {
        self.api_request_body_with_json(method, url, None)
    }

    fn api_request_body_with_json(
        &self,
        method: Method,
        url: Url,
        json_body: Option<&Value>,
    ) -> Result<String, String> {
        if !is_allowed_spotify_api_url(&url) {
            return Err("Refusing to send Spotify credentials to untrusted URL.".to_string());
        }
        for attempt in 0..2 {
            let token = self.access_token()?;
            let mut req = self
                .inner
                .http
                .request(method.clone(), url.clone())
                .header(AUTHORIZATION, format!("Bearer {token}"));
            if let Some(body) = json_body {
                req = req.json(body);
            } else if matches!(method, Method::PUT | Method::POST) {
                req = req.header(reqwest::header::CONTENT_LENGTH, 0);
            }

            let resp = req
                .send()
                .map_err(|err| format!("Spotify API request failed: {err}"))?;
            let status = resp.status();

            if status == StatusCode::UNAUTHORIZED && attempt == 0 {
                self.invalidate_cached_access_token();
                continue;
            }

            let body = resp
                .text()
                .map_err(|err| format!("Failed to read Spotify API response: {err}"))?;

            if status.is_success() {
                return Ok(body);
            }

            return Err(format_spotify_http_error(status, &body));
        }

        Err("Spotify authorization expired. Please sign in again.".to_string())
    }
}

#[derive(Deserialize)]
struct SpotifyUserProfile {
    id: Option<String>,
    display_name: Option<String>,
    product: Option<String>,
}

#[derive(Deserialize)]
struct SpotifyOAuthTokenResponse {
    access_token: Option<String>,
    refresh_token: Option<String>,
    expires_in: Option<u64>,
}

fn parse_spotify_oauth_token_response(body: &str) -> Result<(String, String, Duration), String> {
    let parsed: SpotifyOAuthTokenResponse = serde_json::from_str(body)
        .map_err(|_| "Failed to parse Spotify OAuth token response JSON.".to_string())?;
    let access_token = non_empty_trimmed(parsed.access_token.as_deref())
        .ok_or_else(|| "Spotify OAuth token response was missing access_token.".to_string())?
        .to_string();
    let refresh_token = non_empty_trimmed(parsed.refresh_token.as_deref())
        .ok_or_else(|| "Spotify OAuth token response was missing refresh_token.".to_string())?
        .to_string();
    let expires_in_secs = parsed
        .expires_in
        .filter(|&secs| secs > 0)
        .unwrap_or(DEFAULT_OAUTH_EXPIRES_IN_SECS);
    Ok((
        access_token,
        refresh_token,
        Duration::from_secs(expires_in_secs),
    ))
}

fn format_spotify_oauth_token_error(status: StatusCode, body: &str) -> String {
    if let Ok(v) = serde_json::from_str::<Value>(body) {
        let error_desc = non_empty_trimmed(v.get("error_description").and_then(Value::as_str));
        let error_code = non_empty_trimmed(v.get("error").and_then(Value::as_str));
        let nested_msg = non_empty_trimmed(v.pointer("/error/message").and_then(Value::as_str));
        match (error_code, error_desc) {
            (Some(code), Some(desc)) => {
                return format!(
                    "Spotify OAuth token exchange failed ({}): {code} - {desc}",
                    status.as_u16()
                );
            }
            (None, Some(desc)) => {
                return format!(
                    "Spotify OAuth token exchange failed ({}): {desc}",
                    status.as_u16()
                );
            }
            (Some(code), None) => {
                return format!(
                    "Spotify OAuth token exchange failed ({}): {code}",
                    status.as_u16()
                );
            }
            (None, None) => {
                if let Some(msg) = nested_msg {
                    return format!(
                        "Spotify OAuth token exchange failed ({}): {msg}",
                        status.as_u16()
                    );
                }
            }
        }
    }
    format!(
        "Spotify OAuth token exchange failed with HTTP {}",
        status.as_u16()
    )
}

fn lock_unpoisoned<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn has_usable_auth(creds: &SpotifyAuthCredentials) -> bool {
    !creds.refresh_token.trim().is_empty() || creds.librespot_credentials.is_some()
}

fn non_empty_trimmed(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|s| !s.is_empty())
}

fn configured_client_id() -> String {
    std::env::var("SPOTIFY_CLIENT_ID")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_SPOTIFY_CLIENT_ID.to_string())
}

fn configured_redirect_uri() -> String {
    std::env::var("SPOTIFY_REDIRECT_URI")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_SPOTIFY_REDIRECT_URI.to_string())
}

fn redirect_socket_addr(redirect_uri: &str) -> Option<SocketAddr> {
    let url = Url::parse(redirect_uri).ok()?;
    if url.scheme() != "http" || url.port().is_none() {
        return None;
    }
    url.socket_addrs(|| None).ok()?.pop()
}

fn redirect_callback_path(redirect_uri: &str) -> String {
    Url::parse(redirect_uri)
        .ok()
        .map(|url| {
            let path = url.path();
            if path.is_empty() {
                "/login".to_string()
            } else {
                path.to_string()
            }
        })
        .unwrap_or_else(|| "/login".to_string())
}

fn unblock_oauth_listener(addr: SocketAddr, callback_path: &str) -> bool {
    let Ok(mut stream) = TcpStream::connect_timeout(&addr, Duration::from_secs(2)) else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(500)));
    let path = if callback_path.starts_with('/') {
        callback_path
    } else {
        "/login"
    };
    let req = format!(
        "GET {path}?error=cancelled HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n"
    );
    if stream.write_all(req.as_bytes()).is_err() {
        return false;
    }
    let _ = stream.flush();
    let mut buf = [0u8; 256];
    let _ = stream.read(&mut buf);
    true
}

fn format_oauth_error(err: &OAuthError) -> String {
    match err {
        OAuthError::AuthCodeNotFound { uri } if uri.contains("error=access_denied") => {
            "Spotify sign-in was cancelled in the browser.".to_string()
        }
        OAuthError::AuthCodeNotFound { .. } => {
            "Spotify sign-in did not return an authorization code.".to_string()
        }
        OAuthError::AuthCodeListenerBind { addr, .. } => {
            format!("Could not start Spotify sign-in callback listener on {addr}.")
        }
        other => format!("Spotify sign-in failed: {other}"),
    }
}

fn format_spotify_http_error(status: StatusCode, body: &str) -> String {
    let api_message = serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|v| {
            v.pointer("/error/message")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
        });

    match status {
        StatusCode::UNAUTHORIZED => {
            "Spotify session expired. Please sign in to Spotify again.".to_string()
        }
        StatusCode::FORBIDDEN => match api_message {
            Some(msg) => {
                let lower = msg.to_ascii_lowercase();
                if lower.contains("insufficient client scope") || lower.contains("scope") {
                    "Spotify permissions need to be updated for this action. Open Accounts, sign out of Spotify, and sign in again.".to_string()
                } else {
                    format!("Spotify denied access: {msg}")
                }
            }
            None => "Spotify denied access to this resource.".to_string(),
        },
        StatusCode::TOO_MANY_REQUESTS => {
            "Spotify rate limit reached. Please try again in a moment.".to_string()
        }
        _ => match api_message {
            Some(msg) => format!("Spotify API error ({}): {msg}", status.as_u16()),
            None => format!("Spotify API request failed with HTTP {}", status.as_u16()),
        },
    }
}

fn is_allowed_spotify_api_url(url: &Url) -> bool {
    url.scheme() == "https" && url.host_str() == Some("api.spotify.com")
}

fn build_spotify_api_url(segments: &[&str], query: &[(&str, &str)]) -> Result<Url, String> {
    let mut url =
        Url::parse(SPOTIFY_API_BASE).map_err(|err| format!("Invalid Spotify API URL: {err}"))?;
    {
        let mut path_segments = url
            .path_segments_mut()
            .map_err(|()| "Spotify API base URL cannot be a base.".to_string())?;
        for segment in segments {
            path_segments.push(segment);
        }
    }
    if !query.is_empty() {
        let mut pairs = url.query_pairs_mut();
        for (k, v) in query {
            pairs.append_pair(k, v);
        }
    }
    Ok(url)
}

fn create_ephemeral_credentials_cache_in(
    config_path: &Path,
) -> (Option<TempDirGuard>, Option<Cache>) {
    let Some(parent) = config_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(Path::to_path_buf)
    else {
        return (None, None);
    };
    if fs::create_dir_all(&parent).is_err() {
        return (None, None);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&parent, fs::Permissions::from_mode(0o700));
    }

    static CACHE_COUNTER: AtomicU64 = AtomicU64::new(0);
    let seq = CACHE_COUNTER.fetch_add(1, Ordering::Relaxed);
    let temp_dir = parent.join(format!(".spotify-session-{}.{seq}", std::process::id()));
    if fs::create_dir(&temp_dir).is_err() {
        return (None, None);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if fs::set_permissions(&temp_dir, fs::Permissions::from_mode(0o700)).is_err() {
            let _ = fs::remove_dir_all(&temp_dir);
            return (None, None);
        }
    }

    let guard = TempDirGuard(temp_dir.clone());
    let cache = Cache::new(Some(temp_dir.as_path()), None, None, None).ok();
    (Some(guard), cache)
}

pub fn load_spotify_credentials_from(path: &Path) -> Option<SpotifyAuthCredentials> {
    let raw = fs::read_to_string(path).ok()?;
    let creds: SpotifyAuthCredentials = serde_json::from_str(&raw).ok()?;
    has_usable_auth(&creds).then_some(creds)
}

pub fn save_spotify_credentials_to(
    path: &Path,
    creds: &SpotifyAuthCredentials,
) -> Result<(), String> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent).map_err(|err| {
            format!(
                "Failed to create config directory {}: {err}",
                parent.display()
            )
        })?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(parent, fs::Permissions::from_mode(0o700)).map_err(|err| {
                format!(
                    "Failed to set permissions on config directory {}: {err}",
                    parent.display()
                )
            })?;
        }
    }

    let json = serde_json::to_string_pretty(creds)
        .map_err(|err| format!("Failed to serialize Spotify credentials: {err}"))?;

    static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);
    let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp_path = path.with_extension(format!("tmp.{}.{seq}", std::process::id()));

    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp_path)
            .map_err(|err| format!("Failed to open {}: {err}", tmp_path.display()))?;
        file.set_permissions(fs::Permissions::from_mode(0o600))
            .map_err(|err| {
                let _ = fs::remove_file(&tmp_path);
                format!(
                    "Failed to set permissions on {}: {err}",
                    tmp_path.display()
                )
            })?;
        if let Err(err) = file
            .write_all(json.as_bytes())
            .and_then(|()| file.sync_all())
        {
            drop(file);
            let _ = fs::remove_file(&tmp_path);
            return Err(format!("Failed to write {}: {err}", tmp_path.display()));
        }
    }

    #[cfg(not(unix))]
    {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)
            .map_err(|err| format!("Failed to open {}: {err}", tmp_path.display()))?;
        if let Err(err) = file
            .write_all(json.as_bytes())
            .and_then(|()| file.sync_all())
        {
            drop(file);
            let _ = fs::remove_file(&tmp_path);
            return Err(format!("Failed to write {}: {err}", tmp_path.display()));
        }
    }

    if let Err(err) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!("Failed to commit {}: {err}", path.display()));
    }

    Ok(())
}

pub fn clear_spotify_credentials_at(path: &Path) -> Result<(), String> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
        Err(err) => Err(format!("Failed to remove {}: {err}", path.display())),
    }
}

fn parse_spotify_collection_uri(input: &str) -> Option<(BrowseKind, String)> {
    let parts: Vec<&str> = input.split(':').collect();
    if parts.first().is_none_or(|p| !p.eq_ignore_ascii_case("spotify")) {
        return None;
    }

    match parts.as_slice() {
        [_, kind_str, id] => {
            let kind = parse_collection_kind_token(kind_str)?;
            let id = id.trim();
            (!id.is_empty()).then(|| (kind, id.to_string()))
        }
        [_, user_kw, _user, kind_str, id] if user_kw.eq_ignore_ascii_case("user") => {
            let kind = parse_collection_kind_token(kind_str)?;
            let id = id.trim();
            (!id.is_empty()).then(|| (kind, id.to_string()))
        }
        _ => None,
    }
}

fn parse_spotify_collection_url(input: &str) -> Option<(BrowseKind, String)> {
    let url = Url::parse(input).ok()?;
    let host = url.host_str()?;
    if !host.eq_ignore_ascii_case("open.spotify.com")
        && !host.eq_ignore_ascii_case("play.spotify.com")
    {
        return None;
    }
    let segments: Vec<&str> = url
        .path_segments()?
        .filter(|s| !s.is_empty())
        .collect();
    let slice = match segments.first() {
        Some(first) if first.starts_with("intl-") => &segments[1..],
        _ => &segments[..],
    };
    match slice {
        [user_kw, _user, kind_str, id, ..] if user_kw.eq_ignore_ascii_case("user") => {
            let kind = parse_collection_kind_token(kind_str)?;
            let id = id.trim();
            (!id.is_empty()).then(|| (kind, id.to_string()))
        }
        [kind_str, id, ..] => {
            let kind = parse_collection_kind_token(kind_str)?;
            let id = id.trim();
            (!id.is_empty()).then(|| (kind, id.to_string()))
        }
        _ => None,
    }
}

fn parse_collection_kind_token(token: &str) -> Option<BrowseKind> {
    if token.eq_ignore_ascii_case("album") {
        Some(BrowseKind::Album)
    } else if token.eq_ignore_ascii_case("playlist") {
        Some(BrowseKind::Playlist)
    } else if token.eq_ignore_ascii_case("artist") {
        Some(BrowseKind::Artist)
    } else {
        None
    }
}

fn parse_spotify_track_id(input: &str) -> String {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return String::new();
    }

    let parts: Vec<&str> = trimmed.split(':').collect();
    if parts.len() == 3
        && parts[0].eq_ignore_ascii_case("spotify")
        && parts[1].eq_ignore_ascii_case("track")
    {
        return parts[2].trim().to_string();
    }

    if let Ok(url) = Url::parse(trimmed)
        && url
            .host_str()
            .is_some_and(|h| h.eq_ignore_ascii_case("open.spotify.com") || h.eq_ignore_ascii_case("play.spotify.com"))
        && let Some(segments) = url.path_segments()
    {
        let segs: Vec<&str> = segments.filter(|s| !s.is_empty()).collect();
        let slice = match segs.first() {
            Some(first) if first.starts_with("intl-") => &segs[1..],
            _ => &segs[..],
        };
        if let [kind, id, ..] = slice
            && kind.eq_ignore_ascii_case("track")
        {
            return id.trim().to_string();
        }
    }

    trimmed.to_string()
}

pub fn is_valid_spotify_id(id: &str) -> bool {
    id.len() == 22 && id.bytes().all(|b| b.is_ascii_alphanumeric())
}

fn normalize_spotify_track_uris(track_ids: &[String]) -> Result<Vec<String>, String> {
    let mut uris = Vec::with_capacity(track_ids.len());
    for raw in track_ids {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let id = parse_spotify_track_id(trimmed);
        if !is_valid_spotify_id(&id) {
            return Err(format!("Invalid Spotify track ID: {trimmed}"));
        }
        uris.push(format!("spotify:track:{id}"));
    }
    if uris.is_empty() {
        return Err("Provide at least one Spotify track ID.".to_string());
    }
    Ok(uris)
}

fn build_create_playlist_body(title: &str, description: &str, is_public: bool) -> Value {
    json!({
        "name": title,
        "description": description,
        "public": is_public,
    })
}

fn build_add_tracks_body(uris: &[String]) -> Value {
    json!({
        "uris": uris,
    })
}

fn build_remove_tracks_body(uris: &[String]) -> Value {
    let tracks: Vec<Value> = uris.iter().map(|uri| json!({ "uri": uri })).collect();
    json!({
        "tracks": tracks,
    })
}

fn pick_best_web_image(images: Option<&Value>) -> Option<String> {
    let arr = images?.as_array()?;
    let mut fallback: Option<String> = None;

    for image in arr {
        let Some(url) = non_empty_trimmed(image.get("url").and_then(Value::as_str)) else {
            continue;
        };
        if fallback.is_none() {
            fallback = Some(url.to_string());
        }
        if let Some(width) = image.get("width").and_then(Value::as_u64)
            && (240..=640).contains(&width)
        {
            return Some(url.to_string());
        }
    }

    fallback
}

fn pick_best_metadata_image(images: &Images) -> Option<String> {
    let chosen = images
        .iter()
        .find(|img| img.size == ImageSize::DEFAULT)
        .or_else(|| images.iter().find(|img| img.size == ImageSize::LARGE))
        .or_else(|| images.iter().max_by_key(|img| img.width))?;
    let hex = chosen.id.to_base16().ok()?;
    format_spotify_image_url(&hex)
}

fn join_artist_names(artists: Option<&Value>) -> String {
    let Some(arr) = artists.and_then(Value::as_array) else {
        return String::new();
    };
    let names: Vec<&str> = arr
        .iter()
        .filter_map(|artist| non_empty_trimmed(artist.get("name").and_then(Value::as_str)))
        .collect();
    names.join(", ")
}

fn first_artist_id_and_name(artists: Option<&Value>) -> (Option<String>, Option<String>) {
    let Some(arr) = artists.and_then(Value::as_array) else {
        return (None, None);
    };
    let mut first_name: Option<String> = None;
    for artist in arr {
        let id = non_empty_trimmed(artist.get("id").and_then(Value::as_str))
            .filter(|id| is_valid_spotify_id(id))
            .map(|id| format!("spotify:artist:{id}"));
        let name = non_empty_trimmed(artist.get("name").and_then(Value::as_str))
            .map(ToOwned::to_owned);
        if first_name.is_none() && name.is_some() {
            first_name = name.clone();
        }
        if id.is_some() {
            return (id, name.or(first_name));
        }
    }
    (None, first_name)
}

fn extract_release_year(value: &Value) -> Option<&str> {
    value
        .get("release_date")
        .and_then(Value::as_str)
        .and_then(|d| d.get(..4))
        .filter(|y| y.bytes().all(|b| b.is_ascii_digit()))
}

fn normalize_spotify_album_browse_id(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let (kind, id) = parse_spotify_collection_id(trimmed, BrowseKind::Album);
    (kind == BrowseKind::Album && is_valid_spotify_id(&id))
        .then(|| format!("spotify:album:{id}"))
}

fn normalize_spotify_artist_browse_id(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let (kind, id) = parse_spotify_collection_id(trimmed, BrowseKind::Artist);
    (kind == BrowseKind::Artist && is_valid_spotify_id(&id))
        .then(|| format!("spotify:artist:{id}"))
}

fn canonical_spotify_artist_id_from_uri(uri: &SpotifyUri) -> Option<String> {
    let id = uri.to_id().ok()?;
    let trimmed = id.trim();
    (is_valid_spotify_id(trimmed) && !trimmed.bytes().all(|b| b == b'0'))
        .then(|| format!("spotify:artist:{trimmed}"))
}

fn canonical_spotify_album_id_from_uri(uri: &SpotifyUri) -> Option<String> {
    let id = uri.to_id().ok()?;
    let trimmed = id.trim();
    (is_valid_spotify_id(trimmed) && !trimmed.bytes().all(|b| b == b'0'))
        .then(|| format!("spotify:album:{trimmed}"))
}

fn first_librespot_artist_id_and_name(
    artists: &[librespot_metadata::Artist],
) -> (Option<String>, Option<String>) {
    let mut first_name: Option<String> = None;
    for artist in artists {
        let id = canonical_spotify_artist_id_from_uri(&artist.id);
        let name = non_empty_trimmed(Some(artist.name.as_str())).map(ToOwned::to_owned);
        if first_name.is_none() && name.is_some() {
            first_name = name.clone();
        }
        if id.is_some() {
            return (id, name.or(first_name));
        }
    }
    (None, first_name)
}

fn parse_spotify_track_json(
    value: &Value,
    album_override: Option<&str>,
    album_id_override: Option<&str>,
    artwork_override: Option<&str>,
    playlist_id: Option<&str>,
    is_liked: bool,
) -> Option<Track> {
    if value.is_null() {
        return None;
    }
    if value.get("is_local").and_then(Value::as_bool) == Some(true) {
        return None;
    }
    if let Some(kind) = value.get("type").and_then(Value::as_str)
        && !kind.eq_ignore_ascii_case("track")
    {
        return None;
    }

    let id = non_empty_trimmed(value.get("id").and_then(Value::as_str))?;
    if !is_valid_spotify_id(id) {
        return None;
    }

    let title = non_empty_trimmed(value.get("name").and_then(Value::as_str))?.to_string();
    let (artist_browse_id, _) = first_artist_id_and_name(value.get("artists"));
    let artist_joined = join_artist_names(value.get("artists"));
    let artist = if artist_joined.is_empty() {
        "Unknown artist".to_string()
    } else {
        artist_joined
    };

    let album = non_empty_trimmed(value.pointer("/album/name").and_then(Value::as_str))
        .or(album_override)
        .map(ToOwned::to_owned);
    let album_browse_id = non_empty_trimmed(value.pointer("/album/id").and_then(Value::as_str))
        .filter(|id| is_valid_spotify_id(id))
        .map(|id| format!("spotify:album:{id}"))
        .or_else(|| album_id_override.and_then(normalize_spotify_album_browse_id));

    let duration_secs = value
        .get("duration_ms")
        .and_then(Value::as_u64)
        .map(|ms| ms as f64 / 1000.0);
    let duration_text = duration_secs.map(format_seconds);

    let thumbnail_url = pick_best_web_image(value.pointer("/album/images"))
        .or_else(|| artwork_override.map(ToOwned::to_owned));

    Some(Track {
        provider: MusicProvider::Spotify,
        video_id: id.to_string(),
        title,
        artist,
        artist_browse_id,
        album,
        album_browse_id,
        duration_text,
        duration_secs,
        thumbnail_url,
        playlist_id: playlist_id.map(ToOwned::to_owned),
        set_video_id: None,
        is_liked,
    })
}

fn parse_spotify_album_summary_json(value: &Value) -> Option<BrowseSummary> {
    if value.is_null() {
        return None;
    }
    let id = non_empty_trimmed(value.get("id").and_then(Value::as_str))?;
    if !is_valid_spotify_id(id) {
        return None;
    }
    let title = non_empty_trimmed(value.get("name").and_then(Value::as_str))?.to_string();
    let (artist_browse_id, first_artist_name) = first_artist_id_and_name(value.get("artists"));
    let artists = join_artist_names(value.get("artists"));
    let artist_name =
        first_artist_name.or_else(|| (!artists.is_empty()).then(|| artists.clone()));
    let year = extract_release_year(value);
    let subtitle = match (artists.is_empty(), year) {
        (false, Some(y)) => format!("{artists} · {y}"),
        (false, None) => artists,
        (true, Some(y)) => format!("Album · {y}"),
        (true, None) => "Album".to_string(),
    };

    Some(BrowseSummary {
        provider: MusicProvider::Spotify,
        browse_id: format!("spotify:album:{id}"),
        title,
        subtitle,
        kind: BrowseKind::Album,
        thumbnail_url: pick_best_web_image(value.get("images")),
        playlist_id: None,
        artist_browse_id,
        artist_name,
    })
}

fn parse_spotify_artist_albums_json(
    value: &Value,
    canonical_artist_id: &str,
    artist_name: &str,
) -> Vec<BrowseSummary> {
    let Some(items) = value.get("items").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut albums = Vec::new();
    let mut seen_ids = HashSet::new();
    let mut seen_title_year = HashSet::new();

    for item in items {
        let Some(mut summary) = parse_spotify_album_summary_json(item) else {
            continue;
        };
        if !seen_ids.insert(summary.browse_id.clone()) {
            continue;
        }
        let release_year = extract_release_year(item).unwrap_or("");
        let dedupe_key = (
            summary.title.trim().to_lowercase(),
            release_year.to_string(),
        );
        if !seen_title_year.insert(dedupe_key) {
            continue;
        }
        if summary.artist_browse_id.is_none() && !canonical_artist_id.trim().is_empty() {
            summary.artist_browse_id = Some(canonical_artist_id.to_string());
        }
        if summary.artist_name.is_none() && !artist_name.trim().is_empty() {
            summary.artist_name = Some(artist_name.to_string());
        }
        albums.push(summary);
    }

    albums
}

fn parse_spotify_artist_summary_json(value: &Value) -> Option<BrowseSummary> {
    if value.is_null() {
        return None;
    }
    let id = non_empty_trimmed(value.get("id").and_then(Value::as_str))?;
    if !is_valid_spotify_id(id) {
        return None;
    }
    let title = non_empty_trimmed(value.get("name").and_then(Value::as_str))?.to_string();
    let subtitle = format_artist_subtitle(value);

    Some(BrowseSummary {
        provider: MusicProvider::Spotify,
        browse_id: format!("spotify:artist:{id}"),
        title,
        subtitle,
        kind: BrowseKind::Artist,
        thumbnail_url: pick_best_web_image(value.get("images")),
        playlist_id: None,
        artist_browse_id: None,
        artist_name: None,
    })
}

fn parse_spotify_playlist_summary_json(value: &Value) -> Option<BrowseSummary> {
    if value.is_null() {
        return None;
    }
    let id = non_empty_trimmed(value.get("id").and_then(Value::as_str))?;
    if !is_valid_spotify_id(id) {
        return None;
    }
    let title = non_empty_trimmed(value.get("name").and_then(Value::as_str))?.to_string();
    let owner = non_empty_trimmed(
        value
            .pointer("/owner/display_name")
            .and_then(Value::as_str)
            .or_else(|| value.pointer("/owner/id").and_then(Value::as_str)),
    );
    let total = value
        .pointer("/tracks/total")
        .or_else(|| value.pointer("/items/total"))
        .and_then(Value::as_u64);
    let subtitle = format_playlist_subtitle(owner, total);

    Some(BrowseSummary {
        provider: MusicProvider::Spotify,
        browse_id: format!("spotify:playlist:{id}"),
        title,
        subtitle,
        kind: BrowseKind::Playlist,
        thumbnail_url: pick_best_web_image(value.get("images")),
        playlist_id: Some(id.to_string()),
        artist_browse_id: None,
        artist_name: None,
    })
}

fn parse_spotify_oembed_track_json(raw_id: &str, value: &Value) -> Option<Track> {
    let raw_title = non_empty_trimmed(value.get("title").and_then(Value::as_str))?;
    let thumbnail_url =
        non_empty_trimmed(value.get("thumbnail_url").and_then(Value::as_str)).map(ToOwned::to_owned);
    let author = non_empty_trimmed(value.get("author_name").and_then(Value::as_str));

    let (title, artist) = if let Some(author) = author {
        (raw_title.to_string(), author.to_string())
    } else if let Some((song, rest)) = raw_title.split_once(" - song by ") {
        let artist_name = rest
            .split(" | Spotify")
            .next()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("Spotify");
        (song.trim().to_string(), artist_name.to_string())
    } else {
        (raw_title.to_string(), "Spotify".to_string())
    };

    Some(Track {
        provider: MusicProvider::Spotify,
        video_id: raw_id.to_string(),
        title,
        artist,
        artist_browse_id: None,
        album: None,
        album_browse_id: None,
        duration_text: None,
        duration_secs: None,
        thumbnail_url,
        playlist_id: None,
        set_video_id: None,
        is_liked: false,
    })
}

fn track_from_librespot_metadata(
    meta: &librespot_metadata::Track,
    album_override: Option<&str>,
    album_id_override: Option<&str>,
    artwork_override: Option<&str>,
) -> Track {
    let id = meta.id.to_id().unwrap_or_default();
    let title = if meta.name.trim().is_empty() {
        "Unknown track".to_string()
    } else {
        meta.name.clone()
    };
    let artist_browse_id = meta
        .artists
        .iter()
        .find_map(|a| canonical_spotify_artist_id_from_uri(&a.id))
        .or_else(|| {
            meta.artists_with_role
                .iter()
                .find_map(|a| canonical_spotify_artist_id_from_uri(&a.id))
        });
    let artists: Vec<&str> = meta
        .artists
        .iter()
        .map(|a| a.name.trim())
        .filter(|n| !n.is_empty())
        .collect();
    let artist = if artists.is_empty() {
        "Unknown artist".to_string()
    } else {
        artists.join(", ")
    };
    let album = non_empty_trimmed(Some(meta.album.name.as_str()))
        .or(album_override)
        .map(ToOwned::to_owned);
    let album_browse_id = canonical_spotify_album_id_from_uri(&meta.album.id)
        .or_else(|| album_id_override.and_then(normalize_spotify_album_browse_id));
    let duration_secs = (meta.duration > 0).then(|| meta.duration as f64 / 1000.0);
    let duration_text = duration_secs.map(format_seconds);
    let thumbnail_url = pick_best_metadata_image(&meta.album.covers)
        .or_else(|| pick_best_metadata_image(&meta.album.cover_group))
        .or_else(|| artwork_override.map(ToOwned::to_owned));

    Track {
        provider: MusicProvider::Spotify,
        video_id: id,
        title,
        artist,
        artist_browse_id,
        album,
        album_browse_id,
        duration_text,
        duration_secs,
        thumbnail_url,
        playlist_id: None,
        set_video_id: None,
        is_liked: false,
    }
}

fn collect_playlist_items(
    items: &[Value],
    canonical_playlist_id: &str,
    seen: &mut HashSet<String>,
    tracks: &mut Vec<Track>,
) {
    for entry in items {
        if tracks.len() >= MAX_COLLECTION_TRACKS {
            break;
        }
        if entry.is_null() || entry.get("is_local").and_then(Value::as_bool) == Some(true) {
            continue;
        }
        let Some(track_val) = entry.get("track").or_else(|| entry.get("item")) else {
            continue;
        };
        if let Some(track) = parse_spotify_track_json(
            track_val,
            None,
            None,
            None,
            Some(canonical_playlist_id),
            false,
        ) && seen.insert(track.video_id.clone())
        {
            tracks.push(track);
        }
    }
}

fn paginate_spotify_offset_pages<F, C>(
    max_pages: usize,
    mut fetch_page: F,
    mut collect_page: C,
) -> Result<(), String>
where
    F: FnMut(usize) -> Result<Value, String>,
    C: FnMut(&Value) -> usize,
{
    let mut offset = 0usize;
    for page_idx in 0..max_pages {
        let resp = match fetch_page(offset) {
            Ok(resp) => resp,
            Err(err) => {
                if page_idx == 0 {
                    return Err(err);
                }
                break;
            }
        };
        let item_count = collect_page(&resp);
        let has_next = resp
            .get("next")
            .and_then(Value::as_str)
            .map(str::trim)
            .is_some_and(|s| !s.is_empty());
        if !has_next || item_count == 0 {
            break;
        }
        offset = offset.saturating_add(item_count);
    }
    Ok(())
}

struct SpotifyArtistCandidate {
    browse_id: String,
    name: String,
    thumbnail_url: Option<String>,
}

fn collect_spotify_liked_tracks(
    resp: &Value,
    tracks: &mut Vec<Track>,
    artist_candidates: &mut Vec<SpotifyArtistCandidate>,
    seen: &mut HashSet<String>,
) -> usize {
    let Some(items) = resp.get("items").and_then(Value::as_array) else {
        return 0;
    };
    for entry in items {
        let Some(track_json) = entry.get("track") else {
            continue;
        };
        if let Some(track) = parse_spotify_track_json(track_json, None, None, None, None, true)
            && seen.insert(track.video_id.clone())
        {
            if let Some(first_artist) = track_json
                .get("artists")
                .and_then(Value::as_array)
                .and_then(|arr| arr.first())
                && let Some(raw_id) = first_artist.get("id").and_then(Value::as_str)
                && let Some(browse_id) = normalize_spotify_artist_browse_id(raw_id)
                && let Some(name) = non_empty_trimmed(first_artist.get("name").and_then(Value::as_str))
            {
                artist_candidates.push(SpotifyArtistCandidate {
                    browse_id,
                    name: name.to_string(),
                    thumbnail_url: track.thumbnail_url.clone(),
                });
            }
            tracks.push(track);
        }
    }
    items.len()
}

fn collect_spotify_playlists(
    resp: &Value,
    playlists: &mut Vec<BrowseSummary>,
    seen: &mut HashSet<String>,
) -> usize {
    let Some(items) = resp.get("items").and_then(Value::as_array) else {
        return 0;
    };
    for entry in items {
        if let Some(summary) = parse_spotify_playlist_summary_json(entry)
            && seen.insert(summary.browse_id.clone())
        {
            playlists.push(summary);
        }
    }
    items.len()
}

fn collect_spotify_saved_albums(
    resp: &Value,
    albums: &mut Vec<BrowseSummary>,
    seen: &mut HashSet<String>,
) -> usize {
    let Some(items) = resp.get("items").and_then(Value::as_array) else {
        return 0;
    };
    for entry in items {
        if let Some(summary) = entry
            .get("album")
            .and_then(parse_spotify_album_summary_json)
            && seen.insert(summary.browse_id.clone())
        {
            albums.push(summary);
        }
    }
    items.len()
}

fn collect_spotify_followed_artists(
    resp: &Value,
    artists: &mut Vec<BrowseSummary>,
    seen: &mut HashSet<String>,
) -> (usize, Option<String>) {
    let raw_items = resp
        .pointer("/artists/items")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    for entry in raw_items {
        if let Some(summary) = parse_spotify_artist_summary_json(entry)
            && seen.insert(summary.browse_id.clone())
        {
            artists.push(summary);
        }
    }

    let has_next = resp
        .pointer("/artists/next")
        .and_then(Value::as_str)
        .map(str::trim)
        .is_some_and(|s| !s.is_empty());
    let next_after = if has_next {
        non_empty_trimmed(resp.pointer("/artists/cursors/after").and_then(Value::as_str))
            .map(ToOwned::to_owned)
    } else {
        None
    };

    (raw_items.len(), next_after)
}

fn paginate_spotify_followed_artists<F>(
    max_pages: usize,
    mut fetch_page: F,
) -> Result<Vec<BrowseSummary>, String>
where
    F: FnMut(Option<&str>) -> Result<Value, String>,
{
    let mut artists = Vec::new();
    let mut seen = HashSet::new();
    let mut visited_cursors = HashSet::new();
    let mut after: Option<String> = None;

    for page_idx in 0..max_pages {
        let resp = match fetch_page(after.as_deref()) {
            Ok(resp) => resp,
            Err(err) => {
                if page_idx == 0 {
                    return Err(err);
                }
                break;
            }
        };
        let (item_count, next_after) =
            collect_spotify_followed_artists(&resp, &mut artists, &mut seen);
        if item_count == 0 {
            break;
        }
        let Some(cursor) = next_after else {
            break;
        };
        if !visited_cursors.insert(cursor.clone()) {
            break;
        }
        after = Some(cursor);
    }

    Ok(artists)
}

fn derive_spotify_library_artists(
    albums: &[BrowseSummary],
    liked_track_artists: &[SpotifyArtistCandidate],
    liked_songs: &[Track],
) -> Vec<BrowseSummary> {
    let mut artists = Vec::new();
    let mut seen_ids = HashSet::new();
    let mut seen_names = HashSet::new();

    let mut push_candidate =
        |raw_id: Option<&str>, raw_name: Option<&str>, thumbnail_url: Option<&str>| {
            let Some(browse_id) = raw_id.and_then(normalize_spotify_artist_browse_id) else {
                return;
            };
            let Some(name) = non_empty_trimmed(raw_name) else {
                return;
            };
            if name.eq_ignore_ascii_case("unknown artist") {
                return;
            }
            let name_key = name.to_lowercase();
            if seen_ids.contains(&browse_id) || seen_names.contains(&name_key) {
                return;
            }
            seen_ids.insert(browse_id.clone());
            seen_names.insert(name_key);
            artists.push(BrowseSummary {
                provider: MusicProvider::Spotify,
                browse_id,
                title: name.to_string(),
                subtitle: "Artist".to_string(),
                kind: BrowseKind::Artist,
                thumbnail_url: thumbnail_url.map(ToOwned::to_owned),
                playlist_id: None,
                artist_browse_id: None,
                artist_name: None,
            });
        };

    for album in albums {
        push_candidate(
            album.artist_browse_id.as_deref(),
            album.artist_name.as_deref(),
            album.thumbnail_url.as_deref(),
        );
    }

    for candidate in liked_track_artists {
        push_candidate(
            Some(candidate.browse_id.as_str()),
            Some(candidate.name.as_str()),
            candidate.thumbnail_url.as_deref(),
        );
    }

    for track in liked_songs {
        push_candidate(
            track.artist_browse_id.as_deref(),
            Some(track.artist.as_str()),
            track.thumbnail_url.as_deref(),
        );
    }

    artists
}

fn format_playlist_subtitle(owner: Option<&str>, total_tracks: Option<u64>) -> String {
    match (owner, total_tracks) {
        (Some(owner), Some(count)) => {
            let noun = if count == 1 { "song" } else { "songs" };
            format!("{owner} · {count} {noun}")
        }
        (Some(owner), None) => owner.to_string(),
        (None, Some(count)) => {
            let noun = if count == 1 { "song" } else { "songs" };
            format!("{count} {noun}")
        }
        (None, None) => "Playlist".to_string(),
    }
}

fn format_artist_subtitle(value: &Value) -> String {
    if let Some(genre) = value
        .get("genres")
        .and_then(Value::as_array)
        .and_then(|arr| arr.first())
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return format!("Artist · {genre}");
    }
    "Artist".to_string()
}

fn now_epoch_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn parse_iso8601_epoch_secs(ts: &str) -> Option<u64> {
    let trimmed = ts.trim();
    let (date_part, time_and_tz) = trimmed.split_once('T').or_else(|| trimmed.split_once('t'))?;
    let mut date_iter = date_part.split('-');
    let year: i64 = date_iter.next()?.parse().ok()?;
    let month: u32 = date_iter.next()?.parse().ok()?;
    let day: u32 = date_iter.next()?.parse().ok()?;
    if date_iter.next().is_some() || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let max_day = days_in_month(year, month)?;
    if day > max_day {
        return None;
    }

    let (time_part, tz_offset_secs): (&str, i64) = if let Some(stripped) = time_and_tz
        .strip_suffix('Z')
        .or_else(|| time_and_tz.strip_suffix('z'))
    {
        (stripped, 0)
    } else if let Some(pos) = time_and_tz.rfind(['+', '-']) {
        let (t, tz) = time_and_tz.split_at(pos);
        let sign: i64 = if tz.starts_with('-') { -1 } else { 1 };
        let tz_digits = &tz[1..];
        let (tz_h, tz_m): (i64, i64) = if let Some((h, m)) = tz_digits.split_once(':') {
            (h.parse().ok()?, m.parse().ok()?)
        } else if tz_digits.len() == 4 {
            (tz_digits[..2].parse().ok()?, tz_digits[2..].parse().ok()?)
        } else {
            return None;
        };
        if !(0..=23).contains(&tz_h) || !(0..=59).contains(&tz_m) {
            return None;
        }
        (t, sign * (tz_h * 3600 + tz_m * 60))
    } else {
        (time_and_tz, 0)
    };

    let time_no_frac = time_part.split('.').next()?;
    let mut time_iter = time_no_frac.split(':');
    let hour: i64 = time_iter.next()?.parse().ok()?;
    let minute: i64 = time_iter.next()?.parse().ok()?;
    let second: i64 = time_iter.next()?.parse().ok()?;
    if time_iter.next().is_some()
        || !(0..=23).contains(&hour)
        || !(0..=59).contains(&minute)
        || !(0..=60).contains(&second)
    {
        return None;
    }

    let days = days_from_civil(year, month, day);
    let secs = days
        .checked_mul(SECS_PER_DAY as i64)?
        .checked_add(hour * 3600 + minute * 60 + second.min(59))?
        .checked_sub(tz_offset_secs)?;
    u64::try_from(secs).ok()
}

fn days_in_month(year: i64, month: u32) -> Option<u32> {
    let is_leap = (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0);
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => Some(31),
        4 | 6 | 9 | 11 => Some(30),
        2 => Some(if is_leap { 29 } else { 28 }),
        _ => None,
    }
}

// Howard Hinnant's civil-to-days algorithm (days since 1970-01-01).
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = year - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let m = i64::from(month);
    let d = i64::from(day);
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn group_recently_played(
    entries: Vec<(Option<u64>, Track)>,
    now_epoch_secs: u64,
) -> Vec<HistorySection> {
    let mut today = Vec::new();
    let mut yesterday = Vec::new();
    let mut this_week = Vec::new();
    let mut earlier = Vec::new();

    for (played_at, track) in entries {
        match played_at {
            Some(ts) => {
                let age = now_epoch_secs.saturating_sub(ts);
                if age < SECS_PER_DAY {
                    today.push(track);
                } else if age < SECS_PER_TWO_DAYS {
                    yesterday.push(track);
                } else if age < SECS_PER_WEEK {
                    this_week.push(track);
                } else {
                    earlier.push(track);
                }
            }
            None => earlier.push(track),
        }
    }

    let mut sections = Vec::new();
    for (title, tracks) in [
        ("Today", today),
        ("Yesterday", yesterday),
        ("This week", this_week),
        ("Earlier", earlier),
    ] {
        let tracks = collapse_consecutive_tracks(tracks);
        if !tracks.is_empty() {
            sections.push(HistorySection {
                title: title.to_string(),
                tracks,
            });
        }
    }
    sections
}

fn collapse_consecutive_tracks(tracks: impl IntoIterator<Item = Track>) -> Vec<Track> {
    let mut out: Vec<Track> = Vec::new();
    for track in tracks {
        if out
            .last()
            .is_some_and(|prev| prev.video_id.trim() == track.video_id.trim())
        {
            continue;
        }
        out.push(track);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_spotify_collection_id_handles_uris_urls_and_fallbacks() {
        assert_eq!(
            parse_spotify_collection_id("spotify:album:4aawyAB9vmqN3uQ7FjRGTy", BrowseKind::Playlist),
            (BrowseKind::Album, "4aawyAB9vmqN3uQ7FjRGTy".to_string())
        );
        assert_eq!(
            parse_spotify_collection_id(
                "spotify:playlist:37i9dQZF1DXcBWIGoYBM5M",
                BrowseKind::Album
            ),
            (BrowseKind::Playlist, "37i9dQZF1DXcBWIGoYBM5M".to_string())
        );
        assert_eq!(
            parse_spotify_collection_id("spotify:artist:4tZwfgrHOc3mvqYlEYSvVi", BrowseKind::Album),
            (BrowseKind::Artist, "4tZwfgrHOc3mvqYlEYSvVi".to_string())
        );
        assert_eq!(
            parse_spotify_collection_id(
                "spotify:user:spotify:playlist:37i9dQZF1DWSw8liJZcPOI",
                BrowseKind::Album
            ),
            (BrowseKind::Playlist, "37i9dQZF1DWSw8liJZcPOI".to_string())
        );
        assert_eq!(
            parse_spotify_collection_id(
                "https://open.spotify.com/album/4aawyAB9vmqN3uQ7FjRGTy?si=abc",
                BrowseKind::Playlist
            ),
            (BrowseKind::Album, "4aawyAB9vmqN3uQ7FjRGTy".to_string())
        );
        assert_eq!(
            parse_spotify_collection_id("  4aawyAB9vmqN3uQ7FjRGTy  ", BrowseKind::Album),
            (BrowseKind::Album, "4aawyAB9vmqN3uQ7FjRGTy".to_string())
        );
        assert_eq!(
            parse_spotify_collection_id("   ", BrowseKind::Artist),
            (BrowseKind::Artist, String::new())
        );
    }

    #[test]
    fn format_spotify_image_url_normalizes_hex_uri_and_rejects_invalid() {
        assert_eq!(
            format_spotify_image_url("ab67616d0000b273c5649add07ed3720be9d5526").as_deref(),
            Some("https://i.scdn.co/image/ab67616d0000b273c5649add07ed3720be9d5526")
        );
        assert_eq!(
            format_spotify_image_url("spotify:image:AB67616D0000B273C5649ADD07ED3720BE9D5526")
                .as_deref(),
            Some("https://i.scdn.co/image/ab67616d0000b273c5649add07ed3720be9d5526")
        );
        assert_eq!(
            format_spotify_image_url("https://i.scdn.co/image/already-a-url").as_deref(),
            Some("https://i.scdn.co/image/already-a-url")
        );
        assert_eq!(format_spotify_image_url("0000000000000000000000000000000000000000"), None);
        assert_eq!(format_spotify_image_url("not-hex!"), None);
        assert_eq!(format_spotify_image_url("   "), None);
    }

    #[test]
    fn group_recently_played_buckets_iso_timestamps() {
        let now = parse_iso8601_epoch_secs("2026-12-05T20:00:00Z").expect("valid now");
        assert_eq!(
            parse_iso8601_epoch_secs("2026-12-05T12:00:00-08:00"),
            Some(now)
        );
        assert_eq!(
            parse_iso8601_epoch_secs("2024-02-29T00:00:00.123Z"),
            Some(1_709_164_800)
        );
        assert_eq!(parse_iso8601_epoch_secs("2025-02-29T00:00:00Z"), None);

        let make_track = |id: &str, title: &str| Track {
            provider: MusicProvider::Spotify,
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
        };

        let entries = vec![
            (
                parse_iso8601_epoch_secs("2026-12-05T19:30:00.456Z"),
                make_track("4cOdK2wGLETKBW3PvgPWqT", "Today 1"),
            ),
            (
                parse_iso8601_epoch_secs("2026-12-05T18:00:00Z"),
                make_track("4cOdK2wGLETKBW3PvgPWqT", "Today 1 Dup"),
            ),
            (
                parse_iso8601_epoch_secs("2026-12-04T15:00:00Z"),
                make_track("2takcwOaAZWiXQijPHIx7B", "Yesterday 1"),
            ),
            (
                parse_iso8601_epoch_secs("2026-12-01T10:00:00Z"),
                make_track("6habFbmOp2NvshLv26CerB", "This Week 1"),
            ),
            (
                parse_iso8601_epoch_secs("2026-11-20T10:00:00Z"),
                make_track("0VjIjW4GlUZAMYd2vXMi3b", "Earlier 1"),
            ),
        ];

        let sections = group_recently_played(entries, now);
        let titles: Vec<&str> = sections.iter().map(|s| s.title.as_str()).collect();
        assert_eq!(titles, vec!["Today", "Yesterday", "This week", "Earlier"]);
        assert_eq!(sections[0].tracks.len(), 1);
        assert_eq!(sections[0].tracks[0].title, "Today 1");
        assert_eq!(sections[1].tracks[0].title, "Yesterday 1");
        assert_eq!(sections[2].tracks[0].title, "This Week 1");
        assert_eq!(sections[3].tracks[0].title, "Earlier 1");
    }

    #[test]
    fn json_parsing_maps_spotify_track_album_artist_and_playlist() {
        let track_json = json!({
            "id": "4cOdK2wGLETKBW3PvgPWqT",
            "name": "Never Gonna Give You Up",
            "type": "track",
            "is_local": false,
            "duration_ms": 213573,
            "artists": [
                { "id": "0gxyHStUsqpMadRV0Di1Qt", "name": "Rick Astley" }
            ],
            "album": {
                "id": "6N9PS4QXyf1D0SHPJGmpod",
                "name": "Whenever You Need Somebody",
                "images": [
                    { "url": "https://i.scdn.co/image/large", "width": 640, "height": 640 },
                    { "url": "https://i.scdn.co/image/med", "width": 300, "height": 300 }
                ]
            }
        });
        let track = parse_spotify_track_json(&track_json, None, None, None, None, true)
            .expect("track should parse");
        assert_eq!(track.provider, MusicProvider::Spotify);
        assert_eq!(track.video_id, "4cOdK2wGLETKBW3PvgPWqT");
        assert_eq!(track.title, "Never Gonna Give You Up");
        assert_eq!(track.artist, "Rick Astley");
        assert_eq!(
            track.artist_browse_id.as_deref(),
            Some("spotify:artist:0gxyHStUsqpMadRV0Di1Qt")
        );
        assert_eq!(track.album.as_deref(), Some("Whenever You Need Somebody"));
        assert_eq!(
            track.album_browse_id.as_deref(),
            Some("spotify:album:6N9PS4QXyf1D0SHPJGmpod")
        );
        assert_eq!(track.duration_text.as_deref(), Some("3:33"));
        assert_eq!(
            track.thumbnail_url.as_deref(),
            Some("https://i.scdn.co/image/large")
        );
        assert!(track.is_liked);

        let local_track = json!({
            "id": "4cOdK2wGLETKBW3PvgPWqT",
            "name": "Local File",
            "type": "track",
            "is_local": true
        });
        assert!(parse_spotify_track_json(&local_track, None, None, None, None, false).is_none());

        let episode = json!({
            "id": "4cOdK2wGLETKBW3PvgPWqT",
            "name": "Podcast Episode",
            "type": "episode",
            "is_local": false
        });
        assert!(parse_spotify_track_json(&episode, None, None, None, None, false).is_none());

        let album_json = json!({
            "id": "4m2880jivSbbyEGAKfITCa",
            "name": "Random Access Memories",
            "release_date": "2013-05-17",
            "artists": [{ "id": "4tZwfgrHOc3mvqYlEYSvVi", "name": "Daft Punk" }],
            "images": [{ "url": "https://i.scdn.co/image/ram", "width": 300, "height": 300 }]
        });
        let album = parse_spotify_album_summary_json(&album_json).expect("album should parse");
        assert_eq!(album.provider, MusicProvider::Spotify);
        assert_eq!(album.browse_id, "spotify:album:4m2880jivSbbyEGAKfITCa");
        assert_eq!(album.kind, BrowseKind::Album);
        assert_eq!(album.subtitle, "Daft Punk · 2013");
        assert_eq!(album.thumbnail_url.as_deref(), Some("https://i.scdn.co/image/ram"));
        assert_eq!(
            album.artist_browse_id.as_deref(),
            Some("spotify:artist:4tZwfgrHOc3mvqYlEYSvVi")
        );
        assert_eq!(album.artist_name.as_deref(), Some("Daft Punk"));

        let artist_json = json!({
            "id": "4tZwfgrHOc3mvqYlEYSvVi",
            "name": "Daft Punk",
            "genres": ["french house", "electro"],
            "images": [{ "url": "https://i.scdn.co/image/dp", "width": 640, "height": 640 }]
        });
        let artist = parse_spotify_artist_summary_json(&artist_json).expect("artist should parse");
        assert_eq!(artist.provider, MusicProvider::Spotify);
        assert_eq!(artist.browse_id, "spotify:artist:4tZwfgrHOc3mvqYlEYSvVi");
        assert_eq!(artist.kind, BrowseKind::Artist);
        assert_eq!(artist.subtitle, "Artist · french house");
        assert_eq!(artist.artist_browse_id, None);
        assert_eq!(artist.artist_name, None);

        let playlist_json = json!({
            "id": "37i9dQZF1DXcBWIGoYBM5M",
            "name": "Today's Top Hits",
            "owner": { "display_name": "Spotify" },
            "tracks": { "total": 50 },
            "images": [{ "url": "https://i.scdn.co/image/tth", "width": 300, "height": 300 }]
        });
        let playlist =
            parse_spotify_playlist_summary_json(&playlist_json).expect("playlist should parse");
        assert_eq!(playlist.provider, MusicProvider::Spotify);
        assert_eq!(playlist.browse_id, "spotify:playlist:37i9dQZF1DXcBWIGoYBM5M");
        assert_eq!(playlist.kind, BrowseKind::Playlist);
        assert_eq!(playlist.subtitle, "Spotify · 50 songs");
        assert_eq!(
            playlist.playlist_id.as_deref(),
            Some("37i9dQZF1DXcBWIGoYBM5M")
        );
        assert_eq!(playlist.artist_browse_id, None);
        assert_eq!(playlist.artist_name, None);
        assert!(parse_spotify_playlist_summary_json(&Value::Null).is_none());
    }

    #[test]
    fn parse_spotify_track_json_populates_browse_ids_and_album_id_override() {
        let simplified_album_track = json!({
            "id": "2cGxRwrMyEAp8dEpkZaVv6",
            "name": "Instant Crush",
            "type": "track",
            "is_local": false,
            "duration_ms": 337560,
            "artists": [
                { "id": "4tZwfgrHOc3mvqYlEYSvVi", "name": "Daft Punk" },
                { "id": "1rAv1GhTQ2rmG94p9lU3rB", "name": "Julian Casablancas" }
            ]
        });

        let with_raw_override = parse_spotify_track_json(
            &simplified_album_track,
            Some("Random Access Memories"),
            Some("4m2880jivSbbyEGAKfITCa"),
            Some("https://i.scdn.co/image/ram"),
            None,
            false,
        )
        .expect("simplified track should parse with raw album override");
        assert_eq!(
            with_raw_override.artist_browse_id.as_deref(),
            Some("spotify:artist:4tZwfgrHOc3mvqYlEYSvVi")
        );
        assert_eq!(
            with_raw_override.album_browse_id.as_deref(),
            Some("spotify:album:4m2880jivSbbyEGAKfITCa")
        );
        assert_eq!(
            with_raw_override.album.as_deref(),
            Some("Random Access Memories")
        );

        let with_uri_override = parse_spotify_track_json(
            &simplified_album_track,
            Some("Random Access Memories"),
            Some("spotify:album:4m2880jivSbbyEGAKfITCa"),
            None,
            None,
            false,
        )
        .expect("simplified track should parse with URI album override");
        assert_eq!(
            with_uri_override.album_browse_id.as_deref(),
            Some("spotify:album:4m2880jivSbbyEGAKfITCa")
        );

        let embedded_album_track = json!({
            "id": "2cGxRwrMyEAp8dEpkZaVv6",
            "name": "Instant Crush",
            "type": "track",
            "artists": [{ "id": "invalid-id", "name": "Daft Punk" }],
            "album": {
                "id": "6N9PS4QXyf1D0SHPJGmpod",
                "name": "Embedded Album"
            }
        });
        let parsed_embedded = parse_spotify_track_json(
            &embedded_album_track,
            Some("Fallback Album"),
            Some("4m2880jivSbbyEGAKfITCa"),
            None,
            None,
            false,
        )
        .expect("embedded album track should parse");
        assert_eq!(parsed_embedded.artist_browse_id, None);
        assert_eq!(
            parsed_embedded.album_browse_id.as_deref(),
            Some("spotify:album:6N9PS4QXyf1D0SHPJGmpod")
        );

        let invalid_override = parse_spotify_track_json(
            &simplified_album_track,
            None,
            Some("not-valid"),
            None,
            None,
            false,
        )
        .expect("track should still parse when album_id_override is invalid");
        assert_eq!(invalid_override.album_browse_id, None);
    }

    #[test]
    fn parse_spotify_album_summary_json_populates_artist_browse_id_and_name() {
        let multi_artist_album = json!({
            "id": "4m2880jivSbbyEGAKfITCa",
            "name": "Random Access Memories",
            "release_date": "2013-05-17",
            "artists": [
                { "id": "4tZwfgrHOc3mvqYlEYSvVi", "name": "Daft Punk" },
                { "id": "2RdwBSPQiwcmiDo9kixcl8", "name": "Pharrell Williams" }
            ]
        });
        let summary =
            parse_spotify_album_summary_json(&multi_artist_album).expect("album should parse");
        assert_eq!(
            summary.artist_browse_id.as_deref(),
            Some("spotify:artist:4tZwfgrHOc3mvqYlEYSvVi")
        );
        assert_eq!(summary.artist_name.as_deref(), Some("Daft Punk"));
        assert_eq!(summary.subtitle, "Daft Punk, Pharrell Williams · 2013");

        let no_id_album = json!({
            "id": "2noRn2Aes5aoNVsU6iWThc",
            "name": "Discovery",
            "release_date": "2001-03-12",
            "artists": [{ "name": "Daft Punk" }]
        });
        let summary_no_id =
            parse_spotify_album_summary_json(&no_id_album).expect("album without artist id parses");
        assert_eq!(summary_no_id.artist_browse_id, None);
        assert_eq!(summary_no_id.artist_name.as_deref(), Some("Daft Punk"));
    }

    #[test]
    fn parse_spotify_artist_albums_json_deduplicates_and_backfills_artist() {
        let payload = json!({
            "items": [
                {
                    "id": "4m2880jivSbbyEGAKfITCa",
                    "name": "Random Access Memories",
                    "release_date": "2013-05-17",
                    "artists": [{ "id": "4tZwfgrHOc3mvqYlEYSvVi", "name": "Daft Punk" }]
                },
                {
                    "id": "4m2880jivSbbyEGAKfITCa",
                    "name": "Random Access Memories",
                    "release_date": "2013-05-17",
                    "artists": [{ "id": "4tZwfgrHOc3mvqYlEYSvVi", "name": "Daft Punk" }]
                },
                {
                    "id": "1A2B3C4D5E6F7G8H9I0J1K",
                    "name": "random access memories",
                    "release_date": "2013-05-20",
                    "artists": [{ "id": "4tZwfgrHOc3mvqYlEYSvVi", "name": "Daft Punk" }]
                },
                {
                    "id": "2A2B3C4D5E6F7G8H9I0J1K",
                    "name": "Random Access Memories",
                    "release_date": "2023-05-12",
                    "artists": [{ "id": "4tZwfgrHOc3mvqYlEYSvVi", "name": "Daft Punk" }]
                },
                {
                    "id": "2noRn2Aes5aoNVsU6iWThc",
                    "name": "Discovery",
                    "release_date": "2001-03-12",
                    "artists": []
                },
                null,
                {
                    "id": "bad-id",
                    "name": "Invalid Album"
                }
            ]
        });

        let albums = parse_spotify_artist_albums_json(
            &payload,
            "spotify:artist:4tZwfgrHOc3mvqYlEYSvVi",
            "Daft Punk",
        );

        assert_eq!(albums.len(), 3);
        assert_eq!(albums[0].browse_id, "spotify:album:4m2880jivSbbyEGAKfITCa");
        assert_eq!(albums[1].browse_id, "spotify:album:2A2B3C4D5E6F7G8H9I0J1K");
        assert_eq!(albums[2].browse_id, "spotify:album:2noRn2Aes5aoNVsU6iWThc");
        assert_eq!(
            albums[2].artist_browse_id.as_deref(),
            Some("spotify:artist:4tZwfgrHOc3mvqYlEYSvVi")
        );
        assert_eq!(albums[2].artist_name.as_deref(), Some("Daft Punk"));
    }

    #[test]
    fn oembed_and_credentials_round_trip() {
        let oembed = json!({
            "title": "Instant Crush - song by Daft Punk, Julian Casablancas | Spotify",
            "thumbnail_url": "https://i.scdn.co/image/ram"
        });
        let track = parse_spotify_oembed_track_json("2cGxRwrMyEAp8dEpkZaVv6", &oembed)
            .expect("oembed should parse");
        assert_eq!(track.provider, MusicProvider::Spotify);
        assert_eq!(track.title, "Instant Crush");
        assert_eq!(track.artist, "Daft Punk, Julian Casablancas");
        assert_eq!(track.artist_browse_id, None);
        assert_eq!(track.album_browse_id, None);

        let dir = std::env::temp_dir().join(format!(
            "youtube-rune-spotify-test-{}-{}",
            std::process::id(),
            now_epoch_secs()
        ));
        let path = dir.join("spotify-auth.json");
        let creds = SpotifyAuthCredentials {
            username: Some("demo_user".to_string()),
            display_name: Some("Demo User".to_string()),
            client_id: DEFAULT_SPOTIFY_CLIENT_ID.to_string(),
            redirect_uri: DEFAULT_SPOTIFY_REDIRECT_URI.to_string(),
            refresh_token: "test-refresh-token".to_string(),
            librespot_credentials: None,
        };
        save_spotify_credentials_to(&path, &creds).expect("save should succeed");
        let loaded = load_spotify_credentials_from(&path).expect("load should succeed");
        assert_eq!(loaded.username, creds.username);
        assert_eq!(loaded.display_name, creds.display_name);
        assert_eq!(loaded.refresh_token, creds.refresh_token);

        clear_spotify_credentials_at(&path).expect("clear should succeed");
        assert!(load_spotify_credentials_from(&path).is_none());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn spotify_scopes_include_playlist_modify_scopes() {
        assert!(SPOTIFY_SCOPES.contains(&"playlist-modify-private"));
        assert!(SPOTIFY_SCOPES.contains(&"playlist-modify-public"));
        assert!(SPOTIFY_SCOPES.contains(&"user-follow-read"));
    }

    #[test]
    fn format_spotify_http_error_returns_reconnect_message_for_insufficient_scope() {
        let msg = format_spotify_http_error(
            StatusCode::FORBIDDEN,
            r#"{"error":{"status":403,"message":"Insufficient client scope"}}"#,
        );
        assert_eq!(
            msg,
            "Spotify permissions need to be updated for this action. Open Accounts, sign out of Spotify, and sign in again."
        );
        assert!(msg.contains("Accounts"));

        let other = format_spotify_http_error(
            StatusCode::FORBIDDEN,
            r#"{"error":{"status":403,"message":"You cannot modify this playlist"}}"#,
        );
        assert_eq!(other, "Spotify denied access: You cannot modify this playlist");
    }

    #[test]
    fn normalize_spotify_track_uris_handles_raw_uri_url_and_rejects_invalid() {
        let inputs = vec![
            "4cOdK2wGLETKBW3PvgPWqT".to_string(),
            "spotify:track:2takcwOaAZWiXQijPHIx7B".to_string(),
            "https://open.spotify.com/track/6habFbmOp2NvshLv26CerB?si=abc123".to_string(),
            "  https://open.spotify.com/intl-en/track/0VjIjW4GlUZAMYd2vXMi3b  ".to_string(),
        ];
        let uris = normalize_spotify_track_uris(&inputs).expect("valid track IDs should normalize");
        assert_eq!(
            uris,
            vec![
                "spotify:track:4cOdK2wGLETKBW3PvgPWqT",
                "spotify:track:2takcwOaAZWiXQijPHIx7B",
                "spotify:track:6habFbmOp2NvshLv26CerB",
                "spotify:track:0VjIjW4GlUZAMYd2vXMi3b",
            ]
        );

        assert!(normalize_spotify_track_uris(&[]).is_err());
        assert!(normalize_spotify_track_uris(&["   ".to_string()]).is_err());
        assert!(normalize_spotify_track_uris(&["not-a-valid-id".to_string()]).is_err());
        assert!(
            normalize_spotify_track_uris(&[
                "4cOdK2wGLETKBW3PvgPWqT".to_string(),
                "short".to_string(),
            ])
            .is_err()
        );
    }

    #[test]
    fn playlist_write_payload_builders_produce_expected_json() {
        assert_eq!(
            build_create_playlist_body("Evening Vibes", "Chill tracks", false),
            json!({
                "name": "Evening Vibes",
                "description": "Chill tracks",
                "public": false
            })
        );
        assert_eq!(
            build_create_playlist_body("Party", "", true),
            json!({
                "name": "Party",
                "description": "",
                "public": true
            })
        );

        let uris = vec![
            "spotify:track:4cOdK2wGLETKBW3PvgPWqT".to_string(),
            "spotify:track:2takcwOaAZWiXQijPHIx7B".to_string(),
        ];
        assert_eq!(
            build_add_tracks_body(&uris),
            json!({
                "uris": [
                    "spotify:track:4cOdK2wGLETKBW3PvgPWqT",
                    "spotify:track:2takcwOaAZWiXQijPHIx7B"
                ]
            })
        );
        assert_eq!(
            build_remove_tracks_body(&uris),
            json!({
                "tracks": [
                    { "uri": "spotify:track:4cOdK2wGLETKBW3PvgPWqT" },
                    { "uri": "spotify:track:2takcwOaAZWiXQijPHIx7B" }
                ]
            })
        );
    }

    #[test]
    fn with_config_dir_uses_custom_path_without_touching_home() {
        static TEST_DIR_SEQ: AtomicU64 = AtomicU64::new(0);
        let seq = TEST_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "muzak-core-spotify-config-dir-{}-{}-{seq}",
            std::process::id(),
            now_epoch_secs()
        ));
        let _cleanup = TempDirGuard(dir.clone());
        let expected_path = spotify_config_path_in(&dir);
        assert_eq!(expected_path, dir.join("spotify-auth.json"));
        assert!(!has_saved_credentials_at(&expected_path));

        let empty_client = SpotifyClient::with_config_dir(&dir);
        assert!(!empty_client.is_authenticated());
        assert_eq!(empty_client.account_label(), None);

        let creds = SpotifyAuthCredentials {
            username: Some("ios_user".to_string()),
            display_name: Some("Custom Dir User".to_string()),
            client_id: default_spotify_client_id().to_string(),
            redirect_uri: "muzak://spotify-callback".to_string(),
            refresh_token: "custom-dir-refresh-token".to_string(),
            librespot_credentials: None,
        };
        save_spotify_credentials_to(&expected_path, &creds).expect("save should succeed");
        assert!(has_saved_credentials_at(&expected_path));

        let loaded_client = SpotifyClient::with_config_dir(&dir);
        assert!(loaded_client.is_authenticated());
        assert_eq!(
            loaded_client.account_label().as_deref(),
            Some("Custom Dir User")
        );

        loaded_client
            .sign_out_spotify()
            .expect("sign out should clear custom path");
        assert!(!loaded_client.is_authenticated());
        assert_eq!(loaded_client.account_label(), None);
        assert!(!has_saved_credentials_at(&expected_path));
        assert!(!expected_path.exists());
    }

    #[test]
    fn oauth_code_sign_in_helpers_validate_and_parse_token_responses() {
        assert_eq!(default_spotify_client_id(), DEFAULT_SPOTIFY_CLIENT_ID);
        assert_eq!(spotify_oauth_scopes(), SPOTIFY_SCOPES);

        static TEST_DIR_SEQ: AtomicU64 = AtomicU64::new(0);
        let seq = TEST_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "muzak-core-spotify-oauth-val-{}-{}-{seq}",
            std::process::id(),
            now_epoch_secs()
        ));
        let _cleanup = TempDirGuard(dir.clone());
        let client = SpotifyClient::with_config_dir(&dir);

        assert!(
            client
                .complete_oauth_code_sign_in("   ", "muzak://cb", "code", "verifier")
                .is_err()
        );
        assert!(
            client
                .complete_oauth_code_sign_in("cid", "", "code", "verifier")
                .is_err()
        );
        assert!(
            client
                .complete_oauth_code_sign_in("cid", "muzak://cb", "  ", "verifier")
                .is_err()
        );
        assert!(
            client
                .complete_oauth_code_sign_in("cid", "muzak://cb", "code", "\t")
                .is_err()
        );

        let (access, refresh, expires) = parse_spotify_oauth_token_response(
            r#"{"access_token":"atk","refresh_token":"rtk","expires_in":1800}"#,
        )
        .expect("valid token response should parse");
        assert_eq!(access, "atk");
        assert_eq!(refresh, "rtk");
        assert_eq!(expires, Duration::from_secs(1800));

        let (_, _, default_expires) = parse_spotify_oauth_token_response(
            r#"{"access_token":"atk","refresh_token":"rtk"}"#,
        )
        .expect("missing expires_in should default to 3600s");
        assert_eq!(default_expires, Duration::from_secs(3600));

        assert!(
            parse_spotify_oauth_token_response(r#"{"refresh_token":"rtk"}"#).is_err()
        );
        assert!(
            parse_spotify_oauth_token_response(r#"{"access_token":"atk"}"#).is_err()
        );

        let err_msg = format_spotify_oauth_token_error(
            StatusCode::BAD_REQUEST,
            r#"{"error":"invalid_grant","error_description":"Authorization code expired"}"#,
        );
        assert_eq!(
            err_msg,
            "Spotify OAuth token exchange failed (400): invalid_grant - Authorization code expired"
        );
    }

    #[test]
    fn saved_albums_pagination_parses_deduplicates_and_honors_cap() {
        let mut albums = Vec::new();
        let mut seen = HashSet::new();
        let mut requested_offsets = Vec::new();

        paginate_spotify_offset_pages(
            3,
            |offset| {
                requested_offsets.push(offset);
                match offset {
                    0 => Ok(json!({
                        "items": [
                            {
                                "album": {
                                    "id": "4m2880jivSbbyEGAKfITCa",
                                    "name": "Random Access Memories",
                                    "release_date": "2013-05-17",
                                    "artists": [{ "id": "4tZwfgrHOc3mvqYlEYSvVi", "name": "Daft Punk" }],
                                    "images": [{ "url": "https://i.scdn.co/image/ram", "width": 300, "height": 300 }]
                                }
                            },
                            { "album": null }
                        ],
                        "next": "https://api.spotify.com/v1/me/albums?offset=2&limit=50"
                    })),
                    2 => Ok(json!({
                        "items": [
                            {
                                "album": {
                                    "id": "4m2880jivSbbyEGAKfITCa",
                                    "name": "Random Access Memories",
                                    "release_date": "2013-05-17",
                                    "artists": [{ "id": "4tZwfgrHOc3mvqYlEYSvVi", "name": "Daft Punk" }]
                                }
                            },
                            {
                                "album": {
                                    "id": "2noRn2Aes5aoNVsU6iWThc",
                                    "name": "Discovery",
                                    "release_date": "2001-03-12",
                                    "artists": [{ "id": "4tZwfgrHOc3mvqYlEYSvVi", "name": "Daft Punk" }],
                                    "images": [{ "url": "https://i.scdn.co/image/disc", "width": 300, "height": 300 }]
                                }
                            }
                        ],
                        "next": "https://api.spotify.com/v1/me/albums?offset=4&limit=50"
                    })),
                    4 => Ok(json!({
                        "items": [
                            {
                                "album": {
                                    "id": "6N9PS4QXyf1D0SHPJGmpod",
                                    "name": "Whenever You Need Somebody",
                                    "release_date": "1987-11-16",
                                    "artists": [{ "id": "0gxyHStUsqpMadRV0Di1Qt", "name": "Rick Astley" }]
                                }
                            }
                        ],
                        "next": "https://api.spotify.com/v1/me/albums?offset=5&limit=50"
                    })),
                    other => Err(format!("unexpected offset {other}")),
                }
            },
            |resp| collect_spotify_saved_albums(resp, &mut albums, &mut seen),
        )
        .expect("offset pagination should succeed");

        assert_eq!(requested_offsets, vec![0, 2, 4]);
        assert_eq!(albums.len(), 3);
        assert_eq!(albums[0].browse_id, "spotify:album:4m2880jivSbbyEGAKfITCa");
        assert_eq!(albums[0].kind, BrowseKind::Album);
        assert_eq!(albums[1].browse_id, "spotify:album:2noRn2Aes5aoNVsU6iWThc");
        assert_eq!(albums[2].browse_id, "spotify:album:6N9PS4QXyf1D0SHPJGmpod");
    }

    #[test]
    fn followed_artists_cursor_pagination_parses_and_breaks_on_cycle_or_cap() {
        let mut seen_cursors: Vec<Option<String>> = Vec::new();
        let artists = paginate_spotify_followed_artists(10, |after| {
            seen_cursors.push(after.map(ToOwned::to_owned));
            match after {
                None => Ok(json!({
                    "artists": {
                        "items": [
                            {
                                "id": "4tZwfgrHOc3mvqYlEYSvVi",
                                "name": "Daft Punk",
                                "genres": ["french house"],
                                "images": [{ "url": "https://i.scdn.co/image/dp", "width": 300, "height": 300 }]
                            }
                        ],
                        "next": "https://api.spotify.com/v1/me/following?type=artist&after=cursor_1",
                        "cursors": { "after": "cursor_1" }
                    }
                })),
                Some("cursor_1") => Ok(json!({
                    "artists": {
                        "items": [
                            {
                                "id": "4tZwfgrHOc3mvqYlEYSvVi",
                                "name": "Daft Punk",
                                "genres": ["french house"]
                            },
                            {
                                "id": "0gxyHStUsqpMadRV0Di1Qt",
                                "name": "Rick Astley",
                                "genres": ["pop"]
                            }
                        ],
                        "next": "https://api.spotify.com/v1/me/following?type=artist&after=cursor_2",
                        "cursors": { "after": "cursor_2" }
                    }
                })),
                Some("cursor_2") => Ok(json!({
                    "artists": {
                        "items": [
                            {
                                "id": "2RdwBSPQiwcmiDo9kixcl8",
                                "name": "Pharrell Williams",
                                "genres": []
                            }
                        ],
                        "next": "https://api.spotify.com/v1/me/following?type=artist&after=cursor_1",
                        "cursors": { "after": "cursor_1" }
                    }
                })),
                other => Err(format!("unexpected cursor {other:?}")),
            }
        })
        .expect("followed artists pagination should terminate cleanly on repeated cursor");

        assert_eq!(
            seen_cursors,
            vec![None, Some("cursor_1".to_string()), Some("cursor_2".to_string())]
        );
        assert_eq!(artists.len(), 3);
        assert_eq!(artists[0].browse_id, "spotify:artist:4tZwfgrHOc3mvqYlEYSvVi");
        assert_eq!(artists[0].kind, BrowseKind::Artist);
        assert_eq!(artists[0].subtitle, "Artist · french house");
        assert_eq!(artists[1].browse_id, "spotify:artist:0gxyHStUsqpMadRV0Di1Qt");
        assert_eq!(artists[2].browse_id, "spotify:artist:2RdwBSPQiwcmiDo9kixcl8");
        assert_eq!(artists[2].subtitle, "Artist");
    }

    #[test]
    fn derive_spotify_library_artists_falls_back_to_albums_and_liked_songs_with_dedup() {
        let albums = vec![
            BrowseSummary {
                provider: MusicProvider::Spotify,
                browse_id: "spotify:album:4m2880jivSbbyEGAKfITCa".to_string(),
                title: "Random Access Memories".to_string(),
                subtitle: "Daft Punk · 2013".to_string(),
                kind: BrowseKind::Album,
                thumbnail_url: Some("https://i.scdn.co/image/ram".to_string()),
                playlist_id: None,
                artist_browse_id: Some("spotify:artist:4tZwfgrHOc3mvqYlEYSvVi".to_string()),
                artist_name: Some("Daft Punk".to_string()),
            },
            BrowseSummary {
                provider: MusicProvider::Spotify,
                browse_id: "spotify:album:2noRn2Aes5aoNVsU6iWThc".to_string(),
                title: "Discovery".to_string(),
                subtitle: "Daft Punk · 2001".to_string(),
                kind: BrowseKind::Album,
                thumbnail_url: Some("https://i.scdn.co/image/disc".to_string()),
                playlist_id: None,
                artist_browse_id: Some("4tZwfgrHOc3mvqYlEYSvVi".to_string()),
                artist_name: Some("Daft Punk".to_string()),
            },
        ];

        let liked_songs = vec![
            Track {
                provider: MusicProvider::Spotify,
                video_id: "2cGxRwrMyEAp8dEpkZaVv6".to_string(),
                title: "Instant Crush".to_string(),
                artist: "Daft Punk, Julian Casablancas".to_string(),
                artist_browse_id: Some("spotify:artist:4tZwfgrHOc3mvqYlEYSvVi".to_string()),
                album: Some("Random Access Memories".to_string()),
                album_browse_id: Some("spotify:album:4m2880jivSbbyEGAKfITCa".to_string()),
                duration_text: Some("5:37".to_string()),
                duration_secs: Some(337.0),
                thumbnail_url: Some("https://i.scdn.co/image/track1".to_string()),
                playlist_id: None,
                set_video_id: None,
                is_liked: true,
            },
            Track {
                provider: MusicProvider::Spotify,
                video_id: "4cOdK2wGLETKBW3PvgPWqT".to_string(),
                title: "Never Gonna Give You Up".to_string(),
                artist: "Rick Astley".to_string(),
                artist_browse_id: Some("0gxyHStUsqpMadRV0Di1Qt".to_string()),
                album: Some("Whenever You Need Somebody".to_string()),
                album_browse_id: Some("spotify:album:6N9PS4QXyf1D0SHPJGmpod".to_string()),
                duration_text: Some("3:33".to_string()),
                duration_secs: Some(213.0),
                thumbnail_url: Some("https://i.scdn.co/image/rick".to_string()),
                playlist_id: None,
                set_video_id: None,
                is_liked: true,
            },
            Track {
                provider: MusicProvider::Spotify,
                video_id: "2takcwOaAZWiXQijPHIx7B".to_string(),
                title: "Case-Insensitive Dup".to_string(),
                artist: "  rick astley ".to_string(),
                artist_browse_id: Some("spotify:artist:2RdwBSPQiwcmiDo9kixcl8".to_string()),
                album: None,
                album_browse_id: None,
                duration_text: None,
                duration_secs: None,
                thumbnail_url: None,
                playlist_id: None,
                set_video_id: None,
                is_liked: true,
            },
            Track {
                provider: MusicProvider::Spotify,
                video_id: "6habFbmOp2NvshLv26CerB".to_string(),
                title: "Missing Artist ID".to_string(),
                artist: "No ID Artist".to_string(),
                artist_browse_id: None,
                album: None,
                album_browse_id: None,
                duration_text: None,
                duration_secs: None,
                thumbnail_url: None,
                playlist_id: None,
                set_video_id: None,
                is_liked: true,
            },
        ];

        let derived = derive_spotify_library_artists(&albums, &[], &liked_songs);
        assert_eq!(derived.len(), 2);

        assert_eq!(derived[0].browse_id, "spotify:artist:4tZwfgrHOc3mvqYlEYSvVi");
        assert_eq!(derived[0].title, "Daft Punk");
        assert_eq!(derived[0].kind, BrowseKind::Artist);
        assert_eq!(
            derived[0].thumbnail_url.as_deref(),
            Some("https://i.scdn.co/image/ram")
        );
        assert_eq!(derived[0].artist_browse_id, None);
        assert_eq!(derived[0].artist_name, None);

        assert_eq!(derived[1].browse_id, "spotify:artist:0gxyHStUsqpMadRV0Di1Qt");
        assert_eq!(derived[1].title, "Rick Astley");
        assert_eq!(derived[1].kind, BrowseKind::Artist);
        assert_eq!(
            derived[1].thumbnail_url.as_deref(),
            Some("https://i.scdn.co/image/rick")
        );
        assert_eq!(derived[1].artist_browse_id, None);
        assert_eq!(derived[1].artist_name, None);
    }

    #[test]
    fn collect_spotify_liked_tracks_preserves_exact_primary_artist_names_for_collabs_and_commas() {
        let page = json!({
            "items": [
                {
                    "track": {
                        "id": "2cGxRwrMyEAp8dEpkZaVv6",
                        "name": "Instant Crush",
                        "duration_ms": 337000,
                        "artists": [
                            { "id": "4tZwfgrHOc3mvqYlEYSvVi", "name": "Daft Punk" },
                            { "id": "1rAv1GhTQ2rmG94p9lU3rB", "name": "Julian Casablancas" }
                        ],
                        "album": {
                            "id": "4m2880jivSbbyEGAKfITCa",
                            "name": "Random Access Memories",
                            "images": [{ "url": "https://i.scdn.co/image/ram" }]
                        }
                    }
                },
                {
                    "track": {
                        "id": "7KA4W4McWYRpgf0fWsJZWB",
                        "name": "See You Again",
                        "duration_ms": 180000,
                        "artists": [
                            { "id": "4V8LLVI7PbaPR0K2TGSxFF", "name": "Tyler, The Creator" },
                            { "id": "1U1el3k54VvEUzo3ybLPlM", "name": "Kali Uchis" }
                        ],
                        "album": {
                            "id": "2nkto6YNI4rUYTLqEwWJ3o",
                            "name": "Flower Boy",
                            "images": [{ "url": "https://i.scdn.co/image/flowerboy" }]
                        }
                    }
                }
            ]
        });

        let mut tracks = Vec::new();
        let mut candidates = Vec::new();
        let mut seen = HashSet::new();
        collect_spotify_liked_tracks(&page, &mut tracks, &mut candidates, &mut seen);

        let derived = derive_spotify_library_artists(&[], &candidates, &tracks);
        assert_eq!(derived.len(), 2);
        assert_eq!(derived[0].browse_id, "spotify:artist:4tZwfgrHOc3mvqYlEYSvVi");
        assert_eq!(derived[0].title, "Daft Punk");
        assert_eq!(derived[1].browse_id, "spotify:artist:4V8LLVI7PbaPR0K2TGSxFF");
        assert_eq!(derived[1].title, "Tyler, The Creator");
    }
}
