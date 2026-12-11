use std::collections::HashSet;
use std::fs;
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock, PoisonError, mpsc};
use std::thread;
use std::time::Duration;

use rune::{AppHandle, Tx};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::app_env;
use crate::audio::eq::{
    EQ_BAND_COUNT, EQ_BAND_LABELS, EQ_FREQUENCIES_HZ, EQ_MAX_DB, EQ_MIN_DB, EQ_PREAMP_MAX_DB,
    EQ_PREAMP_MIN_DB, EqPreset, EqSettings,
};
use crate::innertube::InnerTubeClient;
use muzak_core::track_match::{
    self, MatchConfidence, TrackCandidate, TrackRequest, TrackResolution, TrackSource,
};
use crate::models::{
    AudioOutputDevice, AudioOutputsSnapshot, AudioQuality, AuthCredentials, BrowseKind,
    BrowseSummary, HistorySection, HomeShelf, LibraryData, MusicProvider, NavTab,
    PlaybackSnapshot, PlaybackStatus, PlaylistPrivacy,
    SearchFilter, SearchResults, ShareTarget, ShelfItem, ShelfLayout, Track,
};
use crate::session_signals::{
    DEFAULT_SESSION_SIGNALS_LIMIT, DEFAULT_TASTE_COOLDOWN_HOURS, DEFAULT_TASTE_LIMIT,
    DEFAULT_TASTE_PROFILE_DAYS, MAX_SESSION_SIGNALS, MAX_TASTE_COOLDOWN_HOURS, MAX_TASTE_LIMIT,
    MAX_TASTE_PROFILE_DAYS, QueueOrigin, SessionSignal, SessionSignalKind, SessionSignalsScope,
    SessionSignalsSnapshot, SessionSignalsSummary, TasteArtistScore, TasteCooldownTrack,
    TasteProfile, TasteTrackScore, TimeOfDayBucket,
};
use crate::spotify::{SpotifyClient, parse_spotify_collection_id};
use crate::state::AppState;
use crate::theme::{self, ThemeMode};

const IO_TIMEOUT: Duration = Duration::from_secs(30);
const UI_DISPATCH_TIMEOUT: Duration = Duration::from_secs(5);
const CONNECT_POLL_INTERVAL: Duration = Duration::from_millis(100);
const CONNECT_POLL_ATTEMPTS: usize = 50;
const MAX_LINE_BYTES: u64 = 1024 * 1024;
const MAX_CONCURRENT_CONNECTIONS: usize = 32;
const MAX_BATCH_QUEUE_TRACKS: usize = 50;
const MAX_RESOLVE_TRACKS: usize = 25;
/// Client read timeout for methods that may run many searches (track
/// resolution for batches of text items).
const SLOW_METHOD_IO_TIMEOUT: Duration = Duration::from_secs(120);

static OWNED_SOCKET: Mutex<Option<(PathBuf, u64, u64)>> = Mutex::new(None);
static ACTIVE_CONNECTIONS: AtomicUsize = AtomicUsize::new(0);

struct ConnectionSlot;

impl ConnectionSlot {
    fn try_acquire() -> Option<Self> {
        let mut current = ACTIVE_CONNECTIONS.load(Ordering::Relaxed);
        loop {
            if current >= MAX_CONCURRENT_CONNECTIONS {
                return None;
            }
            match ACTIVE_CONNECTIONS.compare_exchange_weak(
                current,
                current + 1,
                Ordering::AcqRel,
                Ordering::Relaxed,
            ) {
                Ok(_) => return Some(Self),
                Err(actual) => current = actual,
            }
        }
    }
}

impl Drop for ConnectionSlot {
    fn drop(&mut self) {
        ACTIVE_CONNECTIONS.fetch_sub(1, Ordering::AcqRel);
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct IpcRequest {
    #[serde(default)]
    id: Value,
    method: String,
    #[serde(default)]
    params: Value,
}

#[derive(Debug, Serialize, Deserialize)]
struct IpcResponse {
    id: Value,
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

pub struct IpcServerGuard(());

impl Drop for IpcServerGuard {
    fn drop(&mut self) {
        cleanup_socket();
    }
}

pub fn socket_path() -> PathBuf {
    let home = std::env::var_os("HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    home.join(".config")
        .join("youtube-rune")
        .join(app_env::ipc_socket_filename())
}

pub fn start_server(handle: AppHandle<AppState>) -> Option<IpcServerGuard> {
    let path = socket_path();
    if let Some(parent) = path.parent() {
        if let Err(err) = fs::create_dir_all(parent) {
            eprintln!(
                "IPC: failed to create config directory {}: {err}",
                parent.display()
            );
            return None;
        }
        if let Err(err) = fs::set_permissions(parent, fs::Permissions::from_mode(0o700)) {
            eprintln!(
                "IPC: failed to set permissions on {}: {err}",
                parent.display()
            );
            return None;
        }
    }

    if let Ok(meta) = fs::symlink_metadata(&path) {
        if !meta.file_type().is_socket() {
            eprintln!(
                "IPC: refusing to overwrite non-socket path {}",
                path.display()
            );
            return None;
        }
        match UnixStream::connect(&path) {
            Ok(_) => {
                eprintln!(
                    "IPC: another {} instance is already listening on {}",
                    app_env::window_title(),
                    path.display()
                );
                return None;
            }
            Err(err) if err.kind() == ErrorKind::ConnectionRefused => {
                let stale_dev = meta.dev();
                let stale_ino = meta.ino();
                if let Ok(current) = fs::symlink_metadata(&path)
                    && current.dev() == stale_dev
                    && current.ino() == stale_ino
                {
                    let _ = fs::remove_file(&path);
                }
            }
            Err(err) => {
                eprintln!(
                    "IPC: existing socket at {} could not be verified ({err}); skipping IPC bind",
                    path.display()
                );
                return None;
            }
        }
    }

    let listener = match UnixListener::bind(&path) {
        Ok(listener) => listener,
        Err(err) => {
            eprintln!("IPC: failed to bind {}: {err}", path.display());
            return None;
        }
    };

    if let Err(err) = fs::set_permissions(&path, fs::Permissions::from_mode(0o600)) {
        eprintln!("IPC: failed to set permissions on {}: {err}", path.display());
        let _ = fs::remove_file(&path);
        return None;
    }

    let (dev, ino) = match fs::symlink_metadata(&path) {
        Ok(meta) => (meta.dev(), meta.ino()),
        Err(err) => {
            eprintln!("IPC: failed to inspect {}: {err}", path.display());
            let _ = fs::remove_file(&path);
            return None;
        }
    };

    {
        let mut guard = OWNED_SOCKET.lock().unwrap_or_else(PoisonError::into_inner);
        *guard = Some((path, dev, ino));
    }

    let spawn_result = thread::Builder::new()
        .name("ytm-ipc-listener".to_string())
        .spawn(move || {
            for incoming in listener.incoming() {
                match incoming {
                    Ok(stream) => {
                        let Some(slot) = ConnectionSlot::try_acquire() else {
                            eprintln!("IPC: too many concurrent connections; rejecting client");
                            continue;
                        };
                        let handle_clone = handle.clone();
                        let _ = thread::Builder::new()
                            .name("ytm-ipc-conn".to_string())
                            .spawn(move || {
                                let _slot = slot;
                                handle_connection(stream, handle_clone);
                            });
                    }
                    Err(err) => {
                        eprintln!("IPC: accept error: {err}");
                        thread::sleep(Duration::from_millis(50));
                    }
                }
            }
        });

    if let Err(err) = spawn_result {
        eprintln!("IPC: failed to spawn listener thread: {err}");
        cleanup_socket();
        return None;
    }

    Some(IpcServerGuard(()))
}

pub fn cleanup_socket() {
    let owned = {
        let mut guard = OWNED_SOCKET.lock().unwrap_or_else(PoisonError::into_inner);
        guard.take()
    };
    if let Some((path, expected_dev, expected_ino)) = owned
        && let Ok(meta) = fs::symlink_metadata(&path)
        && meta.dev() == expected_dev
        && meta.ino() == expected_ino
    {
        let _ = fs::remove_file(&path);
    }
}

pub fn send_request(method: &str, params: Value) -> Result<Value, String> {
    let path = socket_path();
    let stream = connect_or_launch(&path)?;
    send_request_on_stream(stream, method, params)
}

pub fn try_send_request_if_running(method: &str, params: Value) -> Option<Result<Value, String>> {
    let path = socket_path();
    let stream = UnixStream::connect(&path).ok()?;
    Some(send_request_on_stream(stream, method, params))
}

fn send_request_on_stream(
    mut stream: UnixStream,
    method: &str,
    params: Value,
) -> Result<Value, String> {
    let app_bundle = app_env::app_bundle_name();

    let read_timeout = if matches!(method, "queue_modify" | "resolve_tracks" | "search") {
        SLOW_METHOD_IO_TIMEOUT
    } else {
        IO_TIMEOUT
    };
    stream
        .set_read_timeout(Some(read_timeout))
        .map_err(|err| format!("Failed to set IPC read timeout: {err}"))?;
    stream
        .set_write_timeout(Some(IO_TIMEOUT))
        .map_err(|err| format!("Failed to set IPC write timeout: {err}"))?;

    let req = IpcRequest {
        id: json!(1),
        method: method.to_string(),
        params,
    };
    let mut encoded = serde_json::to_string(&req)
        .map_err(|err| format!("Failed to serialize IPC request: {err}"))?;
    encoded.push('\n');

    stream
        .write_all(encoded.as_bytes())
        .and_then(|()| stream.flush())
        .map_err(|err| format!("Failed to send IPC request to {app_bundle}: {err}"))?;

    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    let bytes_read = reader
        .read_line(&mut line)
        .map_err(|err| format!("Failed to read IPC response from {app_bundle}: {err}"))?;
    if bytes_read == 0 {
        return Err(format!(
            "{app_bundle} closed the IPC connection before responding."
        ));
    }

    let resp: IpcResponse = serde_json::from_str(line.trim())
        .map_err(|err| format!("Failed to parse IPC response from {app_bundle}: {err}"))?;

    if resp.ok {
        Ok(resp.result.unwrap_or(Value::Null))
    } else {
        Err(resp
            .error
            .unwrap_or_else(|| "Unknown IPC error".to_string()))
    }
}

pub fn try_execute_standalone_playlist_tool(
    method: &str,
    params: &Value,
) -> Option<Result<Value, String>> {
    match method {
        "get_playlists" => Some(standalone_get_playlists(params)),
        "create_playlist" => Some(standalone_create_playlist(params)),
        "add_to_playlist" => Some(standalone_add_to_playlist(params)),
        "remove_from_playlist" => Some(standalone_remove_from_playlist(params)),
        _ => None,
    }
}

fn connect_or_launch(path: &Path) -> Result<UnixStream, String> {
    if let Ok(stream) = UnixStream::connect(path) {
        return Ok(stream);
    }

    let app_bundle = app_env::app_bundle_name();
    launch_app().map_err(|err| {
        format!(
            "{app_bundle} could not be reached on {} and auto-launch failed: {err}",
            path.display()
        )
    })?;

    for _ in 0..CONNECT_POLL_ATTEMPTS {
        thread::sleep(CONNECT_POLL_INTERVAL);
        if let Ok(stream) = UnixStream::connect(path) {
            return Ok(stream);
        }
    }

    Err(format!(
        "Timed out waiting for {app_bundle} to listen on {}. Launch {app_bundle} and try again.",
        path.display()
    ))
}

fn launch_app() -> Result<(), String> {
    let bundle_name = app_env::app_bundle_name();
    let mut candidates = Vec::new();
    if let Some(home) = std::env::var_os("HOME").filter(|value| !value.is_empty()) {
        candidates.push(PathBuf::from(home).join("Applications").join(bundle_name));
    }
    if !app_env::is_dev_mode() {
        candidates.push(PathBuf::from("/Applications").join(bundle_name));
    }

    for app_path in candidates {
        if app_path.exists() {
            match Command::new("open")
                .arg("-a")
                .arg(&app_path)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
            {
                Ok(status) if status.success() => return Ok(()),
                Ok(status) => {
                    eprintln!(
                        "IPC: `open -a {}` exited with {status}; trying next fallback",
                        app_path.display()
                    );
                }
                Err(err) => {
                    eprintln!(
                        "IPC: failed to invoke `open -a {}` ({err}); trying next fallback",
                        app_path.display()
                    );
                }
            }
        }
    }

    let exe = std::env::current_exe()
        .map_err(|err| format!("Failed to determine current executable path: {err}"))?;
    Command::new(exe)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|err| format!("Failed to launch {} executable: {err}", app_env::window_title()))?;
    Ok(())
}

enum ReadLineOutcome {
    Line(String),
    Eof,
    TooLarge,
    IoError,
}

fn read_bounded_line<R: BufRead>(reader: &mut R) -> ReadLineOutcome {
    let mut buf = Vec::new();
    let mut limited = reader.take(MAX_LINE_BYTES + 1);
    match limited.read_until(b'\n', &mut buf) {
        Ok(0) => ReadLineOutcome::Eof,
        Err(_) => ReadLineOutcome::IoError,
        Ok(_) => {
            if buf.len() as u64 > MAX_LINE_BYTES {
                return ReadLineOutcome::TooLarge;
            }
            match String::from_utf8(buf) {
                Ok(s) => ReadLineOutcome::Line(s),
                Err(_) => ReadLineOutcome::IoError,
            }
        }
    }
}

fn handle_connection(stream: UnixStream, handle: AppHandle<AppState>) {
    let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
    let _ = stream.set_write_timeout(Some(IO_TIMEOUT));
    let Ok(mut writer) = stream.try_clone() else {
        return;
    };

    let mut reader = BufReader::new(stream);

    loop {
        let line = match read_bounded_line(&mut reader) {
            ReadLineOutcome::Line(line) => line,
            ReadLineOutcome::Eof | ReadLineOutcome::IoError => break,
            ReadLineOutcome::TooLarge => {
                let err_resp = IpcResponse {
                    id: Value::Null,
                    ok: false,
                    result: None,
                    error: Some(format!("IPC request exceeds {MAX_LINE_BYTES} byte limit.")),
                };
                if let Ok(mut encoded) = serde_json::to_string(&err_resp) {
                    encoded.push('\n');
                    let _ = writer.write_all(encoded.as_bytes()).and_then(|()| writer.flush());
                }
                break;
            }
        };

        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let response = match serde_json::from_str::<IpcRequest>(trimmed) {
            Ok(req) => match dispatch_method(&handle, &req.method, &req.params) {
                Ok(result) => IpcResponse {
                    id: req.id,
                    ok: true,
                    result: Some(result),
                    error: None,
                },
                Err(err) => IpcResponse {
                    id: req.id,
                    ok: false,
                    result: None,
                    error: Some(err),
                },
            },
            Err(err) => IpcResponse {
                id: Value::Null,
                ok: false,
                result: None,
                error: Some(format!("Invalid IPC request JSON: {err}")),
            },
        };

        let Ok(mut encoded) = serde_json::to_string(&response) else {
            break;
        };
        encoded.push('\n');
        if writer.write_all(encoded.as_bytes()).is_err() || writer.flush().is_err() {
            break;
        }
    }
}

fn with_state<T: Send + 'static>(
    handle: &AppHandle<AppState>,
    mutates: bool,
    f: impl FnOnce(&mut AppState, &mut Tx) -> T + Send + 'static,
) -> Result<T, String> {
    let (tx_reply, rx_reply) = mpsc::sync_channel(1);
    handle.update_if(move |s, tx| {
        let _ = tx_reply.send(f(s, tx));
        mutates
    });
    rx_reply
        .recv_timeout(UI_DISPATCH_TIMEOUT)
        .map_err(|err| format!("Timed out waiting for {} UI thread: {err}", app_env::window_title()))
}

fn dispatch_method(
    handle: &AppHandle<AppState>,
    method: &str,
    params: &Value,
) -> Result<Value, String> {
    match method {
        "ping" => Ok(json!({ "pong": true })),
        "get_status" => handle_get_status(handle),
        "set_provider" => handle_set_provider(handle, params),
        "playback_control" => handle_playback_control(handle, params),
        "search" => handle_search(handle, params),
        "resolve_tracks" => handle_resolve_tracks(handle, params),
        "play_track" => handle_play_track(handle, params),
        "queue_get" => handle_queue_get(handle),
        "queue_modify" => handle_queue_modify(handle, params),
        "get_home" => handle_get_home(handle, params),
        "get_library" => handle_get_library(handle, params),
        "get_liked_songs" => handle_get_liked_songs(handle, params),
        "get_playlists" => handle_get_playlists(handle, params),
        "create_playlist" => handle_create_playlist(handle, params),
        "add_to_playlist" => handle_add_to_playlist(handle, params),
        "remove_from_playlist" => handle_remove_from_playlist(handle, params),
        "get_history" => handle_get_history(handle, params),
        "get_session_signals" => handle_get_session_signals(handle, params),
        "get_taste_profile" => handle_get_taste_profile(handle, params),
        "open_collection" => handle_open_collection(handle, params),
        "like_track" => handle_like_track(handle, params),
        "list_themes" => handle_list_themes(handle),
        "set_theme" => handle_set_theme(handle, params),
        "navigate" => handle_navigate(handle, params),
        "get_eq" => handle_get_eq(handle),
        "set_eq" => handle_set_eq(handle, params),
        "set_audio_quality" => handle_set_audio_quality(handle, params),
        "list_outputs" => handle_list_outputs(handle, params),
        "set_outputs" | "set_output" => handle_set_outputs(handle, params),
        other => Err(format!("Unknown IPC method '{other}'.")),
    }
}

fn status_json(s: &AppState) -> Value {
    let snap = s.live_playback_snapshot();
    let duration_secs = effective_snapshot_duration(s, &snap);
    let connected_providers = provider_id_list(&s.connected_providers());
    let outputs_snap = if s.is_demo_scene {
        s.outputs.clone()
    } else {
        s.audio.outputs_snapshot()
    };
    let active_outputs: Vec<&str> = outputs_snap
        .devices
        .iter()
        .filter(|d| d.is_active)
        .map(|d| d.name.as_str())
        .collect();
    json!({
        "is_authenticated": s.auth.is_some(),
        "youtube_music_authenticated": s.auth.is_some(),
        "active_provider": s.active_provider.id(),
        "spotify_authenticated": s.spotify_authenticated,
        "connected_providers": connected_providers,
        "now_playing": s.current_track().map(track_json),
        "playback": playback_json(&snap, duration_secs),
        "queue_len": s.queue.len(),
        "queue_index": s.queue_index,
        "queue_revision": s.queue_revision(),
        "active_tab": nav_tab_str(s.active_tab),
        "theme_id": s.theme_id,
        "theme_name": theme::theme_name(&s.theme_id),
        "theme_mode": theme_mode_str(s.theme_mode),
        "audio_quality": s.audio_quality.id(),
        "eq": {
            "enabled": s.eq.enabled,
            "preset": s.eq.preset.id(),
        },
        "active_outputs": active_outputs,
    })
}

fn handle_get_status(handle: &AppHandle<AppState>) -> Result<Value, String> {
    with_state(handle, false, |s, _| status_json(s))
}

fn handle_set_provider(handle: &AppHandle<AppState>, params: &Value) -> Result<Value, String> {
    let raw_provider = required_str(params, "provider")?;
    let provider = parse_provider(raw_provider)?;

    with_state(handle, true, move |s, tx| {
        tx.instant();
        s.set_active_provider(provider);
        let connected_providers = provider_id_list(&s.connected_providers());
        json!({
            "active_provider": s.active_provider.id(),
            "is_authenticated": s.is_provider_authenticated(s.active_provider),
            "youtube_music_authenticated": s.auth.is_some(),
            "spotify_authenticated": s.spotify_authenticated,
            "connected_providers": connected_providers,
        })
    })
}

enum PlaybackAction {
    Play,
    Pause,
    Toggle,
    Next,
    Previous,
    Stop,
    Seek(f64),
    SetVolume(f32),
    SetMute(bool),
}

fn handle_playback_control(handle: &AppHandle<AppState>, params: &Value) -> Result<Value, String> {
    let raw_action = required_str(params, "action")?;
    let action = match raw_action.to_ascii_lowercase().as_str() {
        "play" => PlaybackAction::Play,
        "pause" => PlaybackAction::Pause,
        "toggle" => PlaybackAction::Toggle,
        "next" => PlaybackAction::Next,
        "previous" => PlaybackAction::Previous,
        "stop" => PlaybackAction::Stop,
        "seek" => {
            let pos = required_f64(params, "position_secs")?;
            if pos < 0.0 {
                return Err("Parameter 'position_secs' must be >= 0.0.".to_string());
            }
            PlaybackAction::Seek(pos)
        }
        "set_volume" => {
            let vol = required_f64(params, "volume")?;
            if !(0.0..=1.0).contains(&vol) {
                return Err("Parameter 'volume' must be between 0.0 and 1.0.".to_string());
            }
            PlaybackAction::SetVolume(vol as f32)
        }
        "set_mute" => {
            let muted = required_bool(params, "muted")?;
            PlaybackAction::SetMute(muted)
        }
        _ => {
            return Err(format!(
                "Unknown playback action '{raw_action}'. Expected one of: play, pause, toggle, next, previous, stop, seek, set_volume, set_mute."
            ));
        }
    };

    with_state(handle, true, move |s, tx| {
        tx.instant();
        match action {
            PlaybackAction::Play => s.play(),
            PlaybackAction::Pause => s.pause(),
            PlaybackAction::Toggle => s.toggle_play_pause(),
            PlaybackAction::Next => s.next_track(),
            PlaybackAction::Previous => s.prev_track(),
            PlaybackAction::Stop => s.stop(),
            PlaybackAction::Seek(pos) => s.seek_to(pos),
            PlaybackAction::SetVolume(vol) => s.set_volume(vol),
            PlaybackAction::SetMute(muted) => s.set_muted(muted),
        }
        let snap = s.live_playback_snapshot();
        let duration_secs = effective_snapshot_duration(s, &snap);
        json!({
            "playback": playback_json(&snap, duration_secs),
            "now_playing": s.current_track().map(track_json),
            "queue_index": s.queue_index,
            "queue_len": s.queue.len(),
        })
    })
}

fn handle_search(handle: &AppHandle<AppState>, params: &Value) -> Result<Value, String> {
    if let Some(artist) = optional_str(params, "artist")? {
        return handle_artist_scoped_search(handle, artist, params);
    }
    let query = required_str(params, "query")?.to_string();
    let filter = match optional_str(params, "filter")? {
        Some(raw) => parse_search_filter(raw)?,
        None => SearchFilter::All,
    };
    let show_in_ui = optional_bool(params, "show_in_ui", true)?;

    if let Some(provider) = optional_provider(params)? {
        let results = fetch_search_for(handle, provider, &query, filter)?;

        if show_in_ui {
            let query_for_ui = query.clone();
            let results_for_ui = results.clone();
            with_state(handle, true, move |s, tx| {
                tx.instant();
                s.apply_external_search_results_for(
                    provider,
                    &query_for_ui,
                    filter,
                    results_for_ui,
                );
            })?;
        }

        return Ok(search_results_json(
            provider.id(),
            &[provider.id()],
            filter,
            &results,
        ));
    }

    let providers = with_state(handle, false, |s, _| {
        let list = s.search_providers();
        if list.is_empty() {
            vec![MusicProvider::YouTubeMusic]
        } else {
            list
        }
    })?;

    if providers.len() == 1 {
        let provider = providers[0];
        let results = fetch_search_for(handle, provider, &query, filter)?;

        if show_in_ui {
            let query_for_ui = query.clone();
            let results_for_ui = results.clone();
            with_state(handle, true, move |s, tx| {
                tx.instant();
                s.apply_external_search_results_for(
                    provider,
                    &query_for_ui,
                    filter,
                    results_for_ui,
                );
            })?;
        }

        return Ok(search_results_json(
            provider.id(),
            &[provider.id()],
            filter,
            &results,
        ));
    }

    let PooledSearchOutcome {
        ytm,
        spotify,
        pooled,
    } = search_both_providers(handle, &query, filter)?;

    if show_in_ui {
        let query_for_ui = query.clone();
        with_state(handle, true, move |s, tx| {
            tx.instant();
            s.apply_external_pooled_search(&query_for_ui, filter, ytm, spotify);
        })?;
    }

    let provider_ids = provider_id_list(&providers);
    Ok(search_results_json("unified", &provider_ids, filter, &pooled))
}

fn track_candidate_json(c: &TrackCandidate) -> Value {
    json!({
        "video_id": c.video_id,
        "provider": c.track.provider.id(),
        "title": c.title,
        "artists": c.artists,
        "album": c.album,
        "duration_secs": c.duration_secs,
        "confidence": c.confidence.as_str(),
        "score": (f64::from(c.score) * 1000.0).round() / 1000.0,
        "reasons": c.reasons,
        "source": c.source,
    })
}

fn track_resolution_json(index: usize, r: &TrackResolution) -> Value {
    let mut out = json!({
        "index": index,
        "request": r.request,
        "confidence": r.confidence.as_str(),
        "best": r.best.as_ref().map(track_candidate_json),
        "alternatives": r.alternatives.iter().take(3).map(track_candidate_json).collect::<Vec<_>>(),
        "searched": r.searched,
    });
    if let Some(error) = &r.error {
        out["error"] = Value::String(error.clone());
    }
    out
}

fn parse_track_request_item(
    index: usize,
    raw: &Value,
    call_allow_versions: bool,
) -> Result<TrackRequest, String> {
    if let Some(text) = raw.as_str() {
        let text = text.trim();
        if text.is_empty() {
            return Err(format!("Parameter 'tracks[{index}]' must not be empty."));
        }
        let mut req = TrackRequest::from_query(text);
        req.allow_versions = call_allow_versions;
        return Ok(req);
    }
    if !raw.is_object() {
        return Err(format!(
            "Parameter 'tracks[{index}]' must be a search string or an object with artist/title/album/query."
        ));
    }
    let field = |key: &str| -> Result<Option<String>, String> {
        optional_str(raw, key)
            .map(|v| v.map(str::to_string))
            .map_err(|err| format!("tracks[{index}]: {err}"))
    };
    let req = TrackRequest {
        artist: field("artist")?,
        title: field("title")?,
        album: field("album")?,
        query: field("query")?,
        allow_versions: optional_bool_opt(raw, "allow_versions")
            .map_err(|err| format!("tracks[{index}]: {err}"))?
            .unwrap_or(call_allow_versions),
    }
    .normalized();
    if req.title.is_none() && req.query.is_none() {
        return Err(format!(
            "tracks[{index}]: provide 'title' (with 'artist') or 'query'."
        ));
    }
    Ok(req)
}

fn parse_resolve_tracks_params(params: &Value) -> Result<(Vec<TrackRequest>, Option<MusicProvider>), String> {
    if !params.is_object() {
        return Err("Parameter payload for 'resolve_tracks' must be a JSON object.".to_string());
    }
    let allow_versions = optional_bool(params, "allow_versions", false)?;
    let provider = optional_provider(params)?;
    let Some(raw) = params.get("tracks") else {
        return Err("Missing required array parameter 'tracks'.".to_string());
    };
    let Some(items) = raw.as_array() else {
        return Err("Parameter 'tracks' must be an array of strings or {artist, title} objects.".to_string());
    };
    if items.is_empty() {
        return Err("Parameter 'tracks' must contain at least one item.".to_string());
    }
    if items.len() > MAX_RESOLVE_TRACKS {
        return Err(format!(
            "Parameter 'tracks' exceeds the maximum of {MAX_RESOLVE_TRACKS} items per resolve_tracks call (got {}). Split it into several calls.",
            items.len()
        ));
    }
    let reqs = items
        .iter()
        .enumerate()
        .map(|(i, raw)| parse_track_request_item(i, raw, allow_versions))
        .collect::<Result<Vec<_>, _>>()?;
    Ok((reqs, provider))
}

fn confidence_summary_json(confidences: impl IntoIterator<Item = MatchConfidence>) -> Value {
    let mut counts = [0usize; 4];
    for c in confidences {
        counts[c as usize] += 1;
    }
    json!({
        "exact": counts[MatchConfidence::Exact as usize],
        "version": counts[MatchConfidence::Version as usize],
        "weak": counts[MatchConfidence::Weak as usize],
        "none": counts[MatchConfidence::None as usize],
    })
}

fn handle_resolve_tracks(handle: &AppHandle<AppState>, params: &Value) -> Result<Value, String> {
    let (reqs, provider) = parse_resolve_tracks_params(params)?;
    let jobs: Vec<TextResolveJob> = reqs
        .into_iter()
        .map(|request| TextResolveJob { provider, request })
        .collect();
    let results = resolve_text_jobs(handle, &jobs);
    let mut items = Vec::with_capacity(results.len());
    let mut confidences = Vec::with_capacity(results.len());
    for (index, (job, result)) in jobs.iter().zip(results).enumerate() {
        match result {
            Ok(resolution) => {
                confidences.push(resolution.confidence);
                items.push(track_resolution_json(index, &resolution));
            }
            Err(error) => {
                confidences.push(MatchConfidence::None);
                items.push(json!({
                    "index": index,
                    "request": job.request,
                    "confidence": "none",
                    "best": null,
                    "alternatives": [],
                    "searched": [],
                    "error": error,
                }));
            }
        }
    }
    Ok(json!({
        "results": items,
        "summary": confidence_summary_json(confidences),
    }))
}

/// `search` with `artist`: the artist's own tracks (artist page plus
/// credited song hits), optionally narrowed by `query` as a title.
/// YouTube Music only.
fn handle_artist_scoped_search(
    handle: &AppHandle<AppState>,
    artist: &str,
    params: &Value,
) -> Result<Value, String> {
    if optional_provider(params)? == Some(MusicProvider::Spotify) {
        return Err("The 'artist' filter on search is only supported on YouTube Music; omit 'provider' or use 'youtube_music'.".to_string());
    }
    let title = optional_str(params, "query")?;
    let limit = optional_usize(params, "limit")?.unwrap_or(30).clamp(1, 100);
    let client = InnerTubeClient::new(resolve_auth(handle)?);
    let found = client.search_artist_tracks(artist, title)?;
    let mut response = json!({
        "provider": MusicProvider::YouTubeMusic.id(),
        "artist_filter": artist,
        "query": title,
        "artist": found.artist.as_ref().map(browse_summary_json),
        "tracks": found.tracks.iter().take(limit).map(track_json).collect::<Vec<_>>(),
        "track_count": found.tracks.len(),
        "searched": found.searched,
    });
    if found.artist.is_none() {
        response["note"] = Value::String(format!(
            "No artist page named '{artist}' was found; tracks are song-search hits credited to that name."
        ));
    }
    Ok(response)
}
fn handle_play_track(handle: &AppHandle<AppState>, params: &Value) -> Result<Value, String> {
    let video_id = optional_str(params, "video_id")?;
    let query = optional_str(params, "query")?;
    let populate_radio = optional_bool(params, "populate_radio", true)?;
    let explicit_provider = optional_provider(params)?;
    let write = parse_queue_write_params(params)?;
    precheck_expected_revision(handle, write.expected_revision)?;

    let mut matched: Option<BatchMatched> = None;
    let track = if video_id.is_some() {
        resolve_track(handle, explicit_provider, video_id, None)?
    } else {
        let has_text = query.is_some()
            || (optional_str(params, "artist")?.is_some() && optional_str(params, "title")?.is_some());
        if !has_text {
            return Err("Provide 'video_id', 'query', or 'artist' + 'title'.".to_string());
        }
        // Same confidence rules as queue_modify text items: exact (or version
        // with allow_versions) plays; weaker leaves the queue alone unless
        // allow_weak is set.
        let spec = parse_batch_queue_track_item(0, params).map_err(|f| f.error)?;
        let plan = plan_batch_queue_items(
            vec![Ok(spec)],
            explicit_provider,
            false,
            false,
            |jobs| resolve_text_jobs(handle, jobs),
            |spec| resolve_id_spec(handle, spec, explicit_provider),
        );
        if let Some(failure) = plan.failed.first() {
            return Err(failure.error.clone());
        }
        if let Some(unmatched) = plan.unmatched.first() {
            let summary = with_state(handle, false, |s, _| queue_summary_json(s))?;
            return Ok(json!({
                "played": false,
                "queue_unchanged": true,
                "unmatched": batch_unmatched_json(unmatched),
                "note": format!("Not played: no confident match. {UNMATCHED_NOTE}"),
                "revision": summary["revision"],
                "queue_len": summary["queue_len"],
            }));
        }
        let Some(m) = plan.matched.into_iter().next() else {
            return Err("Track resolver returned no result.".to_string());
        };
        let track = m.track.clone();
        matched = Some(m);
        track
    };
    let track_for_ui = track.clone();
    // play_track is an explicit "play this now": it replaces the queue (and
    // the playing track) without needing replace_current.
    let (previous_queue_len, summary) = with_state(handle, true, move |s, tx| {
        check_expected_revision(s, write.expected_revision)?;
        tx.instant();
        let previous_queue_len = s.queue.len();
        s.play_track_with_options_and_source(track_for_ui, populate_radio, write.origin);
        Ok::<_, String>((previous_queue_len, queue_summary_json(s)))
    })??;

    let mut response = json!({
        "played": true,
        "now_playing": track_json(&track),
        "populate_radio": populate_radio,
        "status": "buffering",
        "previous_queue_len": previous_queue_len,
        "revision": summary["revision"],
        "queue_len": summary["queue_len"],
        "queue_index": summary["queue_index"],
    });
    if let Some(m) = &matched {
        response["matched"] = batch_matched_json(m);
    }
    Ok(response)
}

fn handle_queue_get(handle: &AppHandle<AppState>) -> Result<Value, String> {
    with_state(handle, false, |s, _| {
        let tracks: Vec<Value> = s
            .queue
            .iter()
            .enumerate()
            .map(|(index, track)| {
                json!({
                    "index": index,
                    "is_current": s.queue_index == Some(index),
                    "provider": track.provider.id(),
                    "video_id": track.video_id,
                    "title": track.title,
                    "artist": track.artist,
                    "album": track.album,
                    "duration": track.display_duration(),
                    "duration_secs": track.duration_secs,
                    "is_liked": track.is_liked,
                    "queued_by": s.queue_meta.get(index).map(|m| m.source().as_str()),
                    "source": s.queue_meta.get(index).map(|m| m.origin.label()),
                    "added_at_ms": s.queue_meta.get(index).map(|m| m.added_at_ms),
                })
            })
            .collect();
        json!({
            "revision": s.queue_revision(),
            "queue_index": s.queue_index,
            "queue_len": s.queue.len(),
            "current_protected": s.has_active_current_track(),
            "tracks": tracks,
        })
    })
}

/// Optional concurrency and provenance parameters accepted by every
/// queue-writing call (queue_modify actions, play_track, open_collection
/// with play). All are optional so older callers keep working.
#[derive(Debug, Clone, PartialEq)]
struct QueueWriteParams {
    /// Reject the write unless the queue is still at this revision.
    expected_revision: Option<u64>,
    /// Allow replacing, removing or interrupting the playing track.
    replace_current: bool,
    /// `agent` or `agent:<source_label>`.
    origin: QueueOrigin,
}

fn parse_queue_write_params(params: &Value) -> Result<QueueWriteParams, String> {
    let expected_revision = optional_u64(params, "expected_revision")?;
    let replace_current = optional_bool(params, "replace_current", false)?;
    let label = match optional_str(params, "source_label")? {
        Some(label) => Some(label),
        None => optional_str(params, "agent")?,
    };
    Ok(QueueWriteParams {
        expected_revision,
        replace_current,
        origin: QueueOrigin::agent(label),
    })
}

fn queue_summary_json(s: &AppState) -> Value {
    json!({
        "revision": s.queue_revision(),
        "queue_len": s.queue.len(),
        "queue_index": s.queue_index,
        "now_playing": s.current_track().map(track_json),
    })
}

fn queue_conflict_message(expected: u64, current: u64, summary: &Value) -> String {
    format!(
        "queue changed since you read it (expected revision {expected}, now {current}). Nothing was changed; call queue_get and retry with expected_revision {current}. Radio/autoplay appending tracks after a play also changes the revision, so a quick re-read and retry is normal. Current queue: {summary}"
    )
}

/// Must run inside the same `with_state` closure as the mutation so the
/// check and the write are atomic.
fn check_expected_revision(s: &AppState, expected: Option<u64>) -> Result<(), String> {
    let Some(expected) = expected else {
        return Ok(());
    };
    let current = s.queue_revision();
    if expected == current {
        return Ok(());
    }
    Err(queue_conflict_message(
        expected,
        current,
        &queue_summary_json(s),
    ))
}

/// Cheap early rejection before slow track resolution. Not a substitute for
/// `check_expected_revision` inside the write closure.
fn precheck_expected_revision(
    handle: &AppHandle<AppState>,
    expected: Option<u64>,
) -> Result<(), String> {
    if expected.is_none() {
        return Ok(());
    }
    with_state(handle, false, move |s, _| check_expected_revision(s, expected))?
}

fn current_track_protected_error(s: &AppState, index: usize, action: &str) -> String {
    let title = s
        .queue
        .get(index)
        .map(|t| format!("'{}' by {}", t.title, t.artist))
        .unwrap_or_default();
    format!(
        "Queue index {index} is the currently playing track {title}; action '{action}' left the queue unchanged. Pass replace_current: true to change the playing track. Current queue: {}",
        queue_summary_json(s)
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BatchQueueAction {
    AddMany,
    PlayNextMany,
    Set,
}

impl BatchQueueAction {
    fn as_str(self) -> &'static str {
        match self {
            Self::AddMany => "add_many",
            Self::PlayNextMany => "play_next_many",
            Self::Set => "set",
        }
    }

    fn default_play_now(self) -> bool {
        matches!(self, Self::Set)
    }
}

#[derive(Debug, Clone, PartialEq)]
struct BatchQueueTrackSpec {
    video_id: Option<String>,
    query: Option<String>,
    provider: Option<MusicProvider>,
    title: Option<String>,
    artist: Option<String>,
    album: Option<String>,
    duration: Option<String>,
    duration_secs: Option<f64>,
    thumbnail_url: Option<String>,
    /// Per-item override of the call-level `allow_versions`.
    allow_versions: Option<bool>,
    /// Per-item override of the call-level `allow_weak`.
    allow_weak: Option<bool>,
}

#[derive(Debug, Clone, PartialEq)]
struct BatchQueueItemFailure {
    index: usize,
    input: Value,
    error: String,
}

#[derive(Debug, Clone, PartialEq)]
struct BatchQueueParams {
    action: BatchQueueAction,
    default_provider: Option<MusicProvider>,
    play_now: bool,
    start_index: usize,
    allow_versions: bool,
    allow_weak: bool,
    items: Vec<Result<BatchQueueTrackSpec, BatchQueueItemFailure>>,
}

fn batch_item_input_summary(raw_item: &Value) -> Value {
    if let Some(vid) = raw_item
        .get("video_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Value::String(vid.to_string());
    }
    if let Some(query) = raw_item
        .get("query")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Value::String(query.to_string());
    }
    raw_item.clone()
}

fn parse_batch_queue_track_item(
    index: usize,
    raw_item: &Value,
) -> Result<BatchQueueTrackSpec, BatchQueueItemFailure> {
    let input = batch_item_input_summary(raw_item);
    let fail = |error: String| BatchQueueItemFailure {
        index,
        input: input.clone(),
        error,
    };

    if let Some(text) = raw_item.as_str() {
        let text = text.trim();
        if text.is_empty() {
            return Err(fail(format!("Parameter 'tracks[{index}]' must not be empty.")));
        }
        return Ok(BatchQueueTrackSpec {
            video_id: None,
            query: Some(text.to_string()),
            provider: None,
            title: None,
            artist: None,
            album: None,
            duration: None,
            duration_secs: None,
            thumbnail_url: None,
            allow_versions: None,
            allow_weak: None,
        });
    }
    if !raw_item.is_object() {
        return Err(fail(format!(
            "Parameter 'tracks[{index}]' must be a JSON object or a search string."
        )));
    }

    let video_id = optional_str(raw_item, "video_id")
        .map_err(fail)?
        .map(str::to_string);
    let query = optional_str(raw_item, "query")
        .map_err(fail)?
        .map(str::to_string);
    let provider = optional_provider(raw_item).map_err(fail)?;
    let title = optional_str(raw_item, "title")
        .map_err(fail)?
        .map(str::to_string);
    let artist = optional_str(raw_item, "artist")
        .map_err(fail)?
        .map(str::to_string);
    let album = optional_str(raw_item, "album")
        .map_err(fail)?
        .map(str::to_string);
    let duration = optional_str(raw_item, "duration")
        .map_err(fail)?
        .map(str::to_string);
    let duration_secs = optional_f64(raw_item, "duration_secs").map_err(fail)?;
    if let Some(secs) = duration_secs
        && secs < 0.0
    {
        return Err(fail("Parameter 'duration_secs' must be >= 0.0.".to_string()));
    }
    let thumbnail_url = optional_str(raw_item, "thumbnail_url")
        .map_err(fail)?
        .map(str::to_string);

    let allow_versions = optional_bool_opt(raw_item, "allow_versions").map_err(fail)?;
    let allow_weak = optional_bool_opt(raw_item, "allow_weak").map_err(fail)?;

    if video_id.is_none() && query.is_none() && (artist.is_none() || title.is_none()) {
        return Err(fail(
            "Provide a non-empty 'video_id', 'query', or 'artist' + 'title'.".to_string(),
        ));
    }

    Ok(BatchQueueTrackSpec {
        video_id,
        query,
        provider,
        title,
        artist,
        album,
        duration,
        duration_secs,
        thumbnail_url,
        allow_versions,
        allow_weak,
    })
}

fn parse_batch_queue_params(
    action: BatchQueueAction,
    params: &Value,
) -> Result<BatchQueueParams, String> {
    if !params.is_object() {
        return Err("Parameter payload for 'queue_modify' must be a JSON object.".to_string());
    }
    let default_provider = optional_provider(params)?;
    let play_now = optional_bool(params, "play_now", action.default_play_now())?;
    let start_index = optional_usize(params, "start_index")?.unwrap_or(0);
    let allow_versions = optional_bool(params, "allow_versions", false)?;
    let allow_weak = optional_bool(params, "allow_weak", false)?;

    let Some(raw_tracks) = params.get("tracks") else {
        return Err("Missing required array parameter 'tracks'.".to_string());
    };
    let Some(raw_items) = raw_tracks.as_array() else {
        return Err("Parameter 'tracks' must be an array of track objects.".to_string());
    };
    if raw_items.is_empty() {
        return Err("Parameter 'tracks' must contain at least one track.".to_string());
    }
    if raw_items.len() > MAX_BATCH_QUEUE_TRACKS {
        return Err(format!(
            "Parameter 'tracks' exceeds maximum batch size of {MAX_BATCH_QUEUE_TRACKS} tracks (got {}).",
            raw_items.len()
        ));
    }

    let items = raw_items
        .iter()
        .enumerate()
        .map(|(index, raw_item)| parse_batch_queue_track_item(index, raw_item))
        .collect();

    Ok(BatchQueueParams {
        action,
        default_provider,
        play_now,
        start_index,
        allow_versions,
        allow_weak,
        items,
    })
}

fn try_build_fast_path_track_with_resolver(
    spec: &BatchQueueTrackSpec,
    default_provider: Option<MusicProvider>,
    resolve_fallback_provider: impl FnOnce(&str) -> Result<MusicProvider, String>,
) -> Result<Option<Track>, String> {
    let (Some(vid), Some(title), Some(artist)) = (
        spec.video_id.as_deref(),
        spec.title.as_deref(),
        spec.artist.as_deref(),
    ) else {
        return Ok(None);
    };

    let provider = if let Some(provider) = spec.provider {
        provider
    } else if extract_spotify_track_id(vid).is_some() {
        MusicProvider::Spotify
    } else if let Some(provider) = default_provider {
        provider
    } else {
        resolve_fallback_provider(vid)?
    };

    let video_id = match provider {
        MusicProvider::Spotify => extract_spotify_track_id(vid).unwrap_or_else(|| vid.to_string()),
        MusicProvider::YouTubeMusic => vid.to_string(),
    };

    Ok(Some(Track {
        provider,
        video_id,
        title: title.to_string(),
        artist: artist.to_string(),
        artist_browse_id: None,
        album: spec.album.clone(),
        album_browse_id: None,
        duration_text: spec.duration.clone(),
        duration_secs: spec.duration_secs,
        thumbnail_url: spec.thumbnail_url.clone(),
        playlist_id: None,
        set_video_id: None,
        is_liked: false,
    }))
}

fn try_build_fast_path_track(
    handle: &AppHandle<AppState>,
    spec: &BatchQueueTrackSpec,
    default_provider: Option<MusicProvider>,
) -> Result<Option<Track>, String> {
    try_build_fast_path_track_with_resolver(spec, default_provider, |vid| {
        resolve_track_provider(handle, None, Some(vid))
    })
}

/// A text item (query, or artist + title) to run through the track resolver.
#[derive(Debug, Clone, PartialEq)]
struct TextResolveJob {
    provider: Option<MusicProvider>,
    request: TrackRequest,
}

/// The resolver request for a text item, or `None` for a `video_id` item.
fn spec_text_request(spec: &BatchQueueTrackSpec, call_allow_versions: bool) -> Option<TrackRequest> {
    if spec.video_id.is_some() {
        return None;
    }
    let structured = spec.artist.is_some() && (spec.title.is_some() || spec.query.is_some());
    let request = TrackRequest {
        artist: if structured { spec.artist.clone() } else { None },
        title: if structured { spec.title.clone() } else { None },
        album: spec.album.clone(),
        query: spec.query.clone(),
        allow_versions: spec.allow_versions.unwrap_or(call_allow_versions),
    };
    // {artist, query} without title: the query is the title.
    Some(request.normalized())
}

/// Whether a resolution is confident enough to queue.
/// `exact` always; `version` only with allow_versions or allow_weak (a
/// requested version that exists already scores `exact`, so `version`
/// means a different version); `weak` only with allow_weak; `none` never.
fn accept_resolution(resolution: &TrackResolution, allow_weak: bool) -> bool {
    if resolution.best.is_none() {
        return false;
    }
    match resolution.confidence {
        MatchConfidence::Exact => true,
        MatchConfidence::Version => allow_weak || resolution.request.allow_versions,
        MatchConfidence::Weak => allow_weak,
        MatchConfidence::None => false,
    }
}

#[derive(Debug, Clone, PartialEq)]
struct BatchMatched {
    index: usize,
    track: Track,
    artists: Vec<String>,
    confidence: MatchConfidence,
    /// Queued only because allow_weak was set.
    weak: bool,
}

#[derive(Debug, Clone, PartialEq)]
struct BatchUnmatched {
    index: usize,
    resolution: TrackResolution,
}

#[derive(Debug, Clone, PartialEq, Default)]
struct BatchPlan {
    /// Tracks to queue, in input order.
    tracks: Vec<Track>,
    /// Input index of each entry in `tracks`.
    track_inputs: Vec<usize>,
    /// Text items that were matched and queued.
    matched: Vec<BatchMatched>,
    /// Text items below the confidence bar; not queued.
    unmatched: Vec<BatchUnmatched>,
    /// Invalid items and real errors.
    failed: Vec<BatchQueueItemFailure>,
}

fn spec_input_summary(spec: &BatchQueueTrackSpec) -> Value {
    if let Some(vid) = &spec.video_id {
        return Value::String(vid.clone());
    }
    if let (Some(artist), Some(title)) = (&spec.artist, &spec.title) {
        return json!({ "artist": artist, "title": title });
    }
    spec.query.clone().map(Value::String).unwrap_or(Value::Null)
}

/// Resolve every item without touching the queue. Text items go through
/// `resolve_text` in one call (so it can batch/parallelize); `video_id`
/// items go through `resolve_id` (trusted, unchanged fast path).
fn plan_batch_queue_items(
    items: Vec<Result<BatchQueueTrackSpec, BatchQueueItemFailure>>,
    default_provider: Option<MusicProvider>,
    call_allow_versions: bool,
    call_allow_weak: bool,
    resolve_text: impl FnOnce(&[TextResolveJob]) -> Vec<Result<TrackResolution, String>>,
    mut resolve_id: impl FnMut(&BatchQueueTrackSpec) -> Result<Track, String>,
) -> BatchPlan {
    let mut jobs = Vec::new();
    let mut job_for_item: Vec<Option<usize>> = Vec::with_capacity(items.len());
    for item in &items {
        let job = item.as_ref().ok().and_then(|spec| {
            spec_text_request(spec, call_allow_versions).map(|request| TextResolveJob {
                provider: spec.provider.or(default_provider),
                request,
            })
        });
        job_for_item.push(job.map(|job| {
            jobs.push(job);
            jobs.len() - 1
        }));
    }
    let mut text_results: Vec<Option<Result<TrackResolution, String>>> = if jobs.is_empty() {
        Vec::new()
    } else {
        resolve_text(&jobs).into_iter().map(Some).collect()
    };

    let mut plan = BatchPlan::default();
    for (index, item) in items.into_iter().enumerate() {
        let spec = match item {
            Ok(spec) => spec,
            Err(failure) => {
                plan.failed.push(failure);
                continue;
            }
        };
        let Some(job_idx) = job_for_item[index] else {
            match resolve_id(&spec) {
                Ok(track) => {
                    plan.tracks.push(track);
                    plan.track_inputs.push(index);
                }
                Err(error) => plan.failed.push(BatchQueueItemFailure {
                    index,
                    input: spec_input_summary(&spec),
                    error,
                }),
            }
            continue;
        };
        let result = text_results
            .get_mut(job_idx)
            .and_then(Option::take)
            .unwrap_or_else(|| Err("Track resolver returned no result.".to_string()));
        let resolution = match result {
            Ok(resolution) => resolution,
            Err(error) => {
                plan.failed.push(BatchQueueItemFailure {
                    index,
                    input: spec_input_summary(&spec),
                    error,
                });
                continue;
            }
        };
        let allow_weak = spec.allow_weak.unwrap_or(call_allow_weak);
        if !accept_resolution(&resolution, allow_weak) {
            plan.unmatched.push(BatchUnmatched { index, resolution });
            continue;
        }
        let Some(best) = resolution.best.as_ref() else {
            plan.unmatched.push(BatchUnmatched { index, resolution });
            continue;
        };
        let mut track = best.to_track();
        if track.album.is_none() {
            track.album = spec.album.clone();
        }
        if track.duration_text.is_none() {
            track.duration_text = spec.duration.clone();
        }
        if track.duration_secs.is_none() {
            track.duration_secs = spec.duration_secs;
        }
        if track.thumbnail_url.is_none() {
            track.thumbnail_url = spec.thumbnail_url.clone();
        }
        plan.matched.push(BatchMatched {
            index,
            track: track.clone(),
            artists: best.artists.clone(),
            confidence: resolution.confidence,
            weak: resolution.confidence == MatchConfidence::Weak,
        });
        plan.tracks.push(track);
        plan.track_inputs.push(index);
    }
    plan
}

impl BatchPlan {
    /// Maps an input `start_index` onto the filtered track list: the same
    /// item if it was queued, else the next queued item after it (else the
    /// last one).
    fn remap_start_index(&self, input_start: usize) -> usize {
        let before = self.track_inputs.iter().filter(|&&i| i < input_start).count();
        before.min(self.tracks.len().saturating_sub(1))
    }
}

fn batch_failure_json(failure: &BatchQueueItemFailure) -> Value {
    json!({
        "index": failure.index,
        "input": failure.input,
        "error": failure.error,
    })
}

fn batch_matched_json(m: &BatchMatched) -> Value {
    let mut out = json!({
        "index": m.index,
        "video_id": m.track.video_id,
        "provider": m.track.provider.id(),
        "title": m.track.title,
        "artists": m.artists,
        "confidence": m.confidence.as_str(),
    });
    if m.weak {
        out["weak"] = Value::Bool(true);
    }
    out
}

fn batch_unmatched_json(u: &BatchUnmatched) -> Value {
    let r = &u.resolution;
    json!({
        "index": u.index,
        "request": r.request,
        "confidence": r.confidence.as_str(),
        "best": r.best.as_ref().map(track_candidate_json),
        "alternatives": r.alternatives.iter().take(3).map(track_candidate_json).collect::<Vec<_>>(),
    })
}

const UNMATCHED_NOTE: &str = "Items in 'unmatched' were not confident matches and were NOT queued. Check 'best'/'alternatives' and queue a specific video_id, retry with {artist, title}, or pass allow_weak: true.";

/// Adds matched/unmatched/failed to a queue-write response.
fn attach_batch_plan_json(response: &mut Value, plan: &BatchPlan) {
    response["matched"] = Value::Array(plan.matched.iter().map(batch_matched_json).collect());
    response["unmatched"] = Value::Array(plan.unmatched.iter().map(batch_unmatched_json).collect());
    response["failed"] = Value::Array(plan.failed.iter().map(batch_failure_json).collect());
    if !plan.unmatched.is_empty() {
        response["unmatched_note"] = Value::String(UNMATCHED_NOTE.to_string());
    }
}

/// Response when nothing could be queued but some items were merely
/// unconfident: the queue is left untouched (no revision bump).
fn batch_no_change_response(action: &str, plan: &BatchPlan, summary: &Value) -> Value {
    let mut response = json!({
        "action": action,
        "added_count": 0,
        "queue_unchanged": true,
        "note": format!(
            "Nothing was queued and the queue was not changed: {} item(s) had no confident match{}. See 'unmatched'.",
            plan.unmatched.len(),
            if plan.failed.is_empty() { String::new() } else { format!(" and {} failed", plan.failed.len()) }
        ),
        "revision": summary["revision"],
        "queue_len": summary["queue_len"],
        "queue_index": summary["queue_index"],
        "now_playing": summary["now_playing"],
    });
    attach_batch_plan_json(&mut response, plan);
    response
}

fn all_failed_error(failed: &[BatchQueueItemFailure]) -> String {
    let summary = failed
        .iter()
        .take(3)
        .map(|f| format!("[{}] {}", f.index, f.error))
        .collect::<Vec<_>>()
        .join("; ");
    format!(
        "Failed to resolve any tracks ({} failed): {summary}",
        failed.len()
    )
}

/// Wraps a Spotify client as a resolver source (songs search only).
struct SpotifyTrackSource(crate::spotify::SpotifyClient);

impl TrackSource for SpotifyTrackSource {
    fn search_songs(&self, query: &str) -> Result<Vec<Track>, String> {
        Ok(self.0.search(query, SearchFilter::Songs)?.songs)
    }
    fn search_videos(&self, _query: &str) -> Result<Vec<Track>, String> {
        Ok(Vec::new())
    }
    fn search_artists(&self, _query: &str) -> Result<Vec<BrowseSummary>, String> {
        Ok(Vec::new())
    }
    fn artist_tracks(
        &self,
        _artist: &BrowseSummary,
        _title_hint: Option<&str>,
    ) -> Result<Vec<Track>, String> {
        Ok(Vec::new())
    }
}

/// Text items resolve on YouTube Music unless a provider is given or
/// Spotify is the only connected service.
fn default_text_resolve_provider(handle: &AppHandle<AppState>) -> MusicProvider {
    with_state(handle, false, |s, _| {
        let providers = s.search_providers();
        if providers.is_empty() || providers.contains(&MusicProvider::YouTubeMusic) {
            MusicProvider::YouTubeMusic
        } else {
            MusicProvider::Spotify
        }
    })
    .unwrap_or(MusicProvider::YouTubeMusic)
}

/// Runs the track resolver for text jobs, grouped by provider. Blocking;
/// up to three YouTube Music items in flight.
fn resolve_text_jobs(
    handle: &AppHandle<AppState>,
    jobs: &[TextResolveJob],
) -> Vec<Result<TrackResolution, String>> {
    let mut auto_provider: Option<MusicProvider> = None;
    let providers: Vec<MusicProvider> = jobs
        .iter()
        .map(|job| {
            job.provider.unwrap_or_else(|| {
                *auto_provider.get_or_insert_with(|| default_text_resolve_provider(handle))
            })
        })
        .collect();

    let mut out: Vec<Option<Result<TrackResolution, String>>> = vec![None; jobs.len()];
    for provider in [MusicProvider::YouTubeMusic, MusicProvider::Spotify] {
        let idxs: Vec<usize> = (0..jobs.len()).filter(|&i| providers[i] == provider).collect();
        if idxs.is_empty() {
            continue;
        }
        let reqs: Vec<TrackRequest> = idxs.iter().map(|&i| jobs[i].request.clone()).collect();
        let results: Result<Vec<TrackResolution>, String> = match provider {
            MusicProvider::YouTubeMusic => resolve_auth(handle).map(|auth| {
                track_match::resolve_track_requests(&InnerTubeClient::new(auth), &reqs)
            }),
            MusicProvider::Spotify => require_spotify_with_epoch(handle).map(|(_, client)| {
                let source = SpotifyTrackSource(client);
                reqs.iter()
                    .map(|req| track_match::resolve_track_request_with(&source, req))
                    .collect()
            }),
        };
        match results {
            Ok(list) => {
                for (i, res) in idxs.iter().zip(list) {
                    out[*i] = Some(Ok(res));
                }
            }
            Err(err) => {
                for i in idxs {
                    out[i] = Some(Err(err.clone()));
                }
            }
        }
    }
    out.into_iter()
        .map(|r| r.unwrap_or_else(|| Err("Track resolver returned no result.".to_string())))
        .collect()
}

fn resolve_id_spec(
    handle: &AppHandle<AppState>,
    spec: &BatchQueueTrackSpec,
    default_provider: Option<MusicProvider>,
) -> Result<Track, String> {
    if let Some(track) = try_build_fast_path_track(handle, spec, default_provider)? {
        return Ok(track);
    }
    let effective_provider = spec.provider.or_else(|| {
        if spec
            .video_id
            .as_deref()
            .is_some_and(|vid| extract_spotify_track_id(vid).is_some())
        {
            Some(MusicProvider::Spotify)
        } else {
            default_provider
        }
    });
    let mut track = resolve_track(
        handle,
        effective_provider,
        spec.video_id.as_deref(),
        spec.query.as_deref(),
    )?;
    if track.album.is_none() {
        track.album = spec.album.clone();
    }
    if track.duration_text.is_none() {
        track.duration_text = spec.duration.clone();
    }
    if track.duration_secs.is_none() {
        track.duration_secs = spec.duration_secs;
    }
    if track.thumbnail_url.is_none() {
        track.thumbnail_url = spec.thumbnail_url.clone();
    }
    Ok(track)
}

fn handle_queue_modify_batch(
    handle: &AppHandle<AppState>,
    action: BatchQueueAction,
    params: &Value,
) -> Result<Value, String> {
    let parsed = parse_batch_queue_params(action, params)?;
    let write = parse_queue_write_params(params)?;
    precheck_expected_revision(handle, write.expected_revision)?;
    let default_provider = parsed.default_provider;
    // All resolution happens before the atomic revision check + write.
    let plan = plan_batch_queue_items(
        parsed.items,
        default_provider,
        parsed.allow_versions,
        parsed.allow_weak,
        |jobs| resolve_text_jobs(handle, jobs),
        |spec| resolve_id_spec(handle, spec, default_provider),
    );

    if plan.tracks.is_empty() {
        if plan.unmatched.is_empty() {
            return Err(all_failed_error(&plan.failed));
        }
        let summary = with_state(handle, false, |s, _| queue_summary_json(s))?;
        return Ok(batch_no_change_response(parsed.action.as_str(), &plan, &summary));
    }

    let start_index = plan.remap_start_index(parsed.start_index);
    let mut response = apply_batch_queue_write(
        handle,
        parsed.action,
        plan.tracks.clone(),
        parsed.play_now,
        start_index,
        write,
    )?;
    if start_index != parsed.start_index && parsed.action == BatchQueueAction::Set {
        response["start_index"] = json!(start_index);
    }
    attach_batch_plan_json(&mut response, &plan);
    Ok(response)
}
fn apply_batch_queue_write(
    handle: &AppHandle<AppState>,
    action: BatchQueueAction,
    resolved: Vec<Track>,
    play_now: bool,
    start_index: usize,
    write: QueueWriteParams,
) -> Result<Value, String> {
    with_state(handle, true, move |s, tx| {
        check_expected_revision(s, write.expected_revision)?;
        tx.instant();
        let mut kept_current = false;
        let mut deduped_current = false;
        let added_count = match action {
            // Explicit play_now on add_many / play_next_many interrupts the
            // playing track but keeps it in the queue, so it is allowed.
            BatchQueueAction::AddMany => {
                let prev_len = s.queue.len();
                let count = s.enqueue_tracks_with_source(resolved, write.origin);
                if play_now && count > 0 {
                    s.play_queue_index(prev_len);
                }
                count
            }
            BatchQueueAction::PlayNextMany => {
                s.play_next_many_with_source(resolved, write.origin, play_now)
            }
            BatchQueueAction::Set => {
                let outcome = s.agent_set_queue(
                    resolved,
                    start_index,
                    play_now,
                    write.origin,
                    write.replace_current,
                );
                kept_current = outcome.kept_current;
                deduped_current = outcome.deduped_current;
                outcome.added
            }
        };
        let mut response = json!({
            "action": action.as_str(),
            "added_count": added_count,
            "failed": [],
            "revision": s.queue_revision(),
            "queue_index": s.queue_index,
            "queue_len": s.queue.len(),
            "now_playing": s.current_track().map(track_json),
        });
        if action == BatchQueueAction::Set {
            response["kept_current"] = Value::Bool(kept_current);
            response["deduped_current"] = Value::Bool(deduped_current);
            if kept_current {
                response["note"] = Value::String(
                    "The playing track was kept and not interrupted; the new tracks were placed around it. Pass replace_current: true to replace it.".to_string(),
                );
            }
        }
        Ok(response)
    })?
}

fn handle_queue_modify(handle: &AppHandle<AppState>, params: &Value) -> Result<Value, String> {
    let raw_action = required_str(params, "action")?;
    match raw_action.to_ascii_lowercase().as_str() {
        "add" => {
            let write = parse_queue_write_params(params)?;
            precheck_expected_revision(handle, write.expected_revision)?;
            let video_id = optional_str(params, "video_id")?;
            let explicit_provider = optional_provider(params)?;
            let mut matched: Option<BatchMatched> = None;
            let track = if video_id.is_some() {
                resolve_track(handle, explicit_provider, video_id, None)?
            } else {
                // Text add: same confidence rules as the batch actions.
                let spec = parse_batch_queue_track_item(0, params).map_err(|f| f.error)?;
                let plan = plan_batch_queue_items(
                    vec![Ok(spec)],
                    explicit_provider,
                    false,
                    false,
                    |jobs| resolve_text_jobs(handle, jobs),
                    |spec| resolve_id_spec(handle, spec, explicit_provider),
                );
                if let Some(failure) = plan.failed.first() {
                    return Err(failure.error.clone());
                }
                if let Some(unmatched) = plan.unmatched.first() {
                    let summary = with_state(handle, false, |s, _| queue_summary_json(s))?;
                    return Ok(json!({
                        "action": "add",
                        "added": false,
                        "queue_unchanged": true,
                        "unmatched": batch_unmatched_json(unmatched),
                        "note": format!("Not queued: no confident match. {UNMATCHED_NOTE}"),
                        "revision": summary["revision"],
                        "queue_len": summary["queue_len"],
                    }));
                }
                let Some(m) = plan.matched.into_iter().next() else {
                    return Err("Track resolver returned no result.".to_string());
                };
                let track = m.track.clone();
                matched = Some(m);
                track
            };
            let track_for_ui = track.clone();
            let (index, queue_len, revision) = with_state(handle, true, move |s, tx| {
                check_expected_revision(s, write.expected_revision)?;
                tx.instant();
                let index = s.enqueue_track_with_source(track_for_ui, write.origin);
                Ok::<_, String>((index, s.queue.len(), s.queue_revision()))
            })??;
            let mut response = json!({
                "action": "add",
                "added": true,
                "index": index,
                "track": track_json(&track),
                "queue_len": queue_len,
                "revision": revision,
            });
            if let Some(m) = &matched {
                response["matched"] = batch_matched_json(m);
            }
            Ok(response)
        }
        "add_many" => handle_queue_modify_batch(handle, BatchQueueAction::AddMany, params),
        "play_next_many" => {
            handle_queue_modify_batch(handle, BatchQueueAction::PlayNextMany, params)
        }
        "set" => handle_queue_modify_batch(handle, BatchQueueAction::Set, params),
        "play_index" => {
            let write = parse_queue_write_params(params)?;
            let index = required_usize(params, "index")?;
            // Explicit jump: allowed without replace_current. Index-only, so
            // the revision does not change.
            with_state(handle, true, move |s, tx| {
                check_expected_revision(s, write.expected_revision)?;
                if index >= s.queue.len() {
                    return Err(format!(
                        "Queue index {index} is out of bounds (queue length {}).",
                        s.queue.len()
                    ));
                }
                tx.instant();
                s.play_queue_index(index);
                Ok(json!({
                    "action": "play_index",
                    "queue_index": s.queue_index,
                    "now_playing": s.current_track().map(track_json),
                    "revision": s.queue_revision(),
                }))
            })?
        }
        "remove" => {
            let write = parse_queue_write_params(params)?;
            let index = required_usize(params, "index")?;
            with_state(handle, true, move |s, tx| {
                check_expected_revision(s, write.expected_revision)?;
                if index >= s.queue.len() {
                    return Err(format!(
                        "Queue index {index} is out of bounds (queue length {}).",
                        s.queue.len()
                    ));
                }
                if s.queue_index == Some(index)
                    && s.has_active_current_track()
                    && !write.replace_current
                {
                    return Err(current_track_protected_error(s, index, "remove"));
                }
                let removed = track_json(&s.queue[index]);
                tx.instant();
                s.remove_from_queue_with_reason(index, "ipc_removed");
                Ok(json!({
                    "action": "remove",
                    "removed": removed,
                    "queue_index": s.queue_index,
                    "queue_len": s.queue.len(),
                    "revision": s.queue_revision(),
                }))
            })?
        }
        "move" => {
            let write = parse_queue_write_params(params)?;
            let from = match optional_usize(params, "from")? {
                Some(from) => from,
                None => required_usize(params, "index")?,
            };
            let to = required_usize(params, "to")?;
            with_state(handle, true, move |s, tx| {
                check_expected_revision(s, write.expected_revision)?;
                let len = s.queue.len();
                if from >= len || to >= len {
                    return Err(format!(
                        "Queue move {from} -> {to} is out of bounds (queue length {len})."
                    ));
                }
                let moved = track_json(&s.queue[from]);
                tx.instant();
                s.move_queue_entry(from, to);
                Ok(json!({
                    "action": "move",
                    "moved": moved,
                    "from": from,
                    "to": to,
                    "queue_index": s.queue_index,
                    "queue_len": s.queue.len(),
                    "now_playing": s.current_track().map(track_json),
                    "revision": s.queue_revision(),
                }))
            })?
        }
        "clear" => {
            let write = parse_queue_write_params(params)?;
            let include_current = optional_bool(params, "include_current", false)?;
            with_state(handle, true, move |s, tx| {
                check_expected_revision(s, write.expected_revision)?;
                tx.instant();
                let mut kept_current = false;
                if include_current {
                    if s.has_active_current_track() && !write.replace_current {
                        s.clear_queue_keeping_current(write.origin);
                        kept_current = true;
                    } else {
                        s.clear_entire_queue_with_origin(write.origin);
                    }
                } else {
                    s.clear_upcoming_queue_with_origin(write.origin);
                }
                Ok(json!({
                    "action": "clear",
                    "queue_index": s.queue_index,
                    "queue_len": s.queue.len(),
                    "kept_current": kept_current,
                    "now_playing": s.current_track().map(track_json),
                    "revision": s.queue_revision(),
                }))
            })?
        }
        _ => Err(format!(
            "Unknown queue_modify action '{raw_action}'. Expected one of: add, add_many, play_next_many, set, play_index, remove, move, clear."
        )),
    }
}

fn handle_get_home(handle: &AppHandle<AppState>, params: &Value) -> Result<Value, String> {
    let show_in_ui = optional_bool(params, "show_in_ui", false)?;
    let refresh = optional_bool(params, "refresh", false)?;

    if let Some(provider) = optional_provider(params)? {
        let cached = with_state(handle, false, move |s, _| {
            s.cached_home_for(provider)
                .filter(|shelves| !shelves.is_empty())
        })?;

        let shelves = match cached {
            Some(existing) if !refresh => {
                if show_in_ui {
                    with_state(handle, true, move |s, tx| {
                        tx.instant();
                        s.close_theme_picker();
                        s.close_accounts_modal();
                        if s.active_provider != provider {
                            s.set_active_provider(provider);
                        }
                        s.select_tab(NavTab::Home);
                    })?;
                }
                existing
            }
            _ => {
                let (epoch, fetched) = fetch_home_for(handle, provider)?;
                let shelves_for_ui = fetched.clone();
                with_state(handle, true, move |s, tx| {
                    tx.instant();
                    if show_in_ui && s.active_provider != provider {
                        s.set_active_provider(provider);
                    }
                    s.apply_external_home_for(provider, epoch, shelves_for_ui, show_in_ui);
                })?;
                fetched
            }
        };

        return Ok(home_shelves_json(provider.id(), &[provider.id()], &shelves));
    }

    let providers = with_state(handle, false, |s, _| {
        let list = s.home_providers();
        if list.is_empty() {
            vec![MusicProvider::YouTubeMusic]
        } else {
            list
        }
    })?;

    let want_ytm = providers.contains(&MusicProvider::YouTubeMusic);
    let want_sp = providers.contains(&MusicProvider::Spotify);

    let (cached_ytm, cached_sp) = with_state(handle, false, move |s, _| {
        let ytm = if want_ytm && !refresh {
            s.cached_home_for(MusicProvider::YouTubeMusic)
                .filter(|shelves| !shelves.is_empty())
        } else {
            None
        };
        let sp = if want_sp && !refresh {
            s.cached_home_for(MusicProvider::Spotify)
                .filter(|shelves| !shelves.is_empty())
        } else {
            None
        };
        (ytm, sp)
    })?;

    let need_ytm = want_ytm && cached_ytm.is_none();
    let need_sp = want_sp && cached_sp.is_none();

    let (ytm_fetch, sp_fetch) = match (need_ytm, need_sp) {
        (true, true) => {
            let h_ytm = handle.clone();
            let h_sp = handle.clone();
            thread::scope(|scope| {
                let ytm_task =
                    scope.spawn(move || fetch_home_for(&h_ytm, MusicProvider::YouTubeMusic));
                let sp_task = scope.spawn(move || fetch_home_for(&h_sp, MusicProvider::Spotify));
                let ytm_res = ytm_task
                    .join()
                    .unwrap_or_else(|_| Err("YouTube Music home worker panicked.".to_string()));
                let sp_res = sp_task
                    .join()
                    .unwrap_or_else(|_| Err("Spotify home worker panicked.".to_string()));
                (Some(ytm_res), Some(sp_res))
            })
        }
        (true, false) => (Some(fetch_home_for(handle, MusicProvider::YouTubeMusic)), None),
        (false, true) => (None, Some(fetch_home_for(handle, MusicProvider::Spotify))),
        (false, false) => (None, None),
    };

    let (fetched_ytm, ytm_err) = match ytm_fetch {
        Some(Ok(data)) => (Some(data), None),
        Some(Err(err)) => (None, Some(err)),
        None => (None, None),
    };
    let (fetched_sp, sp_err) = match sp_fetch {
        Some(Ok(data)) => (Some(data), None),
        Some(Err(err)) => (None, Some(err)),
        None => (None, None),
    };

    let ytm_shelves = fetched_ytm.as_ref().map(|(_, s)| s.clone()).or(cached_ytm);
    let sp_shelves = fetched_sp.as_ref().map(|(_, s)| s.clone()).or(cached_sp);

    if ytm_shelves.is_none() && sp_shelves.is_none() {
        return match (ytm_err, sp_err) {
            (Some(e1), Some(e2)) => Err(format!(
                "Failed to load Home feed across all providers (YouTube Music: {e1}; Spotify: {e2})"
            )),
            (Some(e), None) | (None, Some(e)) => Err(e),
            (None, None) => Err("Failed to load Home feed.".to_string()),
        };
    }
    if let Some(err) = ytm_err {
        eprintln!("IPC: YouTube Music home fetch failed during unified get_home: {err}");
    }
    if let Some(err) = sp_err {
        eprintln!("IPC: Spotify home fetch failed during unified get_home: {err}");
    }

    if fetched_ytm.is_some() || fetched_sp.is_some() || show_in_ui {
        with_state(handle, true, move |s, tx| {
            tx.instant();
            if let Some((epoch, shelves)) = fetched_ytm {
                s.apply_external_home_for(MusicProvider::YouTubeMusic, epoch, shelves, false);
            }
            if let Some((epoch, shelves)) = fetched_sp {
                s.apply_external_home_for(MusicProvider::Spotify, epoch, shelves, false);
            }
            if show_in_ui {
                s.close_theme_picker();
                s.close_accounts_modal();
                s.select_tab(NavTab::Home);
            }
        })?;
    }

    let pooled = crate::state::pool_home_shelves(
        ytm_shelves.as_deref().unwrap_or(&[]),
        sp_shelves.as_deref().unwrap_or(&[]),
    );
    let provider_ids = provider_id_list(&providers);
    Ok(home_shelves_json(
        pooled_provider_label(&providers),
        &provider_ids,
        &pooled,
    ))
}

fn library_json(
    provider_label: &str,
    provider_ids: &[&str],
    library: &LibraryData,
    limit: Option<usize>,
) -> Value {
    let liked_cap = limit.map_or(library.liked_songs.len(), |l| library.liked_songs.len().min(l));
    let playlists_cap = limit.map_or(library.playlists.len(), |l| library.playlists.len().min(l));
    let albums_cap = limit.map_or(library.albums.len(), |l| library.albums.len().min(l));
    let artists_cap = limit.map_or(library.artists.len(), |l| library.artists.len().min(l));

    json!({
        "provider": provider_label,
        "providers": provider_ids,
        "counts": {
            "liked_songs": library.liked_songs.len(),
            "playlists": library.playlists.len(),
            "albums": library.albums.len(),
            "artists": library.artists.len(),
        },
        "liked_songs": library.liked_songs[..liked_cap]
            .iter()
            .map(track_json)
            .collect::<Vec<_>>(),
        "playlists": library.playlists[..playlists_cap]
            .iter()
            .map(browse_summary_json)
            .collect::<Vec<_>>(),
        "albums": library.albums[..albums_cap]
            .iter()
            .map(browse_summary_json)
            .collect::<Vec<_>>(),
        "artists": library.artists[..artists_cap]
            .iter()
            .map(browse_summary_json)
            .collect::<Vec<_>>(),
    })
}

fn handle_get_library(handle: &AppHandle<AppState>, params: &Value) -> Result<Value, String> {
    let limit = optional_usize(params, "limit")?;
    if limit == Some(0) {
        return Err("Parameter 'limit' must be >= 1.".to_string());
    }
    let refresh = optional_bool(params, "refresh", false)?;

    if let Some(provider) = optional_provider(params)? {
        let (has_auth, has_loaded_library, cached) = with_state(handle, false, move |s, _| {
            (
                s.is_provider_authenticated(provider),
                s.has_loaded_library_for(provider),
                s.cached_library_for(provider),
            )
        })?;
        if !has_auth {
            return Err(not_signed_in_error(provider));
        }

        let is_empty = cached.liked_songs.is_empty()
            && cached.playlists.is_empty()
            && cached.albums.is_empty()
            && cached.artists.is_empty();
        let library = if refresh || !has_loaded_library || is_empty {
            let (epoch, fetched) = fetch_library_for(handle, provider)?;
            let copy = fetched.clone();
            with_state(handle, true, move |s, tx| {
                tx.instant();
                s.apply_external_library_for(provider, epoch, fetched);
            })?;
            copy
        } else {
            cached
        };

        return Ok(library_json(provider.id(), &[provider.id()], &library, limit));
    }

    let (providers, pooled) = resolve_pooled_library(handle, refresh, LibrarySliceKind::Full)?;
    let provider_ids = provider_id_list(&providers);
    Ok(library_json(
        pooled_provider_label(&providers),
        &provider_ids,
        &pooled,
        limit,
    ))
}

fn handle_get_liked_songs(handle: &AppHandle<AppState>, params: &Value) -> Result<Value, String> {
    let limit = optional_usize(params, "limit")?.unwrap_or(50);
    if limit == 0 {
        return Err("Parameter 'limit' must be >= 1.".to_string());
    }
    let refresh = optional_bool(params, "refresh", false)?;

    if let Some(provider) = optional_provider(params)? {
        let (has_auth, cached) = with_state(handle, false, move |s, _| {
            (
                s.is_provider_authenticated(provider),
                s.cached_library_for(provider).liked_songs,
            )
        })?;
        if !has_auth {
            return Err(not_signed_in_error(provider));
        }

        let liked_songs = if cached.is_empty() || refresh {
            let (epoch, library) = fetch_library_for(handle, provider)?;
            let songs = library.liked_songs.clone();
            with_state(handle, true, move |s, tx| {
                tx.instant();
                s.apply_external_library_for(provider, epoch, library);
            })?;
            songs
        } else {
            cached
        };

        let total = liked_songs.len();
        let slice = &liked_songs[..total.min(limit)];
        return Ok(json!({
            "provider": provider.id(),
            "providers": [provider.id()],
            "total": total,
            "returned": slice.len(),
            "tracks": slice.iter().map(track_json).collect::<Vec<_>>(),
        }));
    }

    let (providers, pooled) = resolve_pooled_library(handle, refresh, LibrarySliceKind::LikedSongs)?;
    let total = pooled.liked_songs.len();
    let slice = &pooled.liked_songs[..total.min(limit)];
    let provider_ids = provider_id_list(&providers);
    Ok(json!({
        "provider": pooled_provider_label(&providers),
        "providers": provider_ids,
        "total": total,
        "returned": slice.len(),
        "tracks": slice.iter().map(track_json).collect::<Vec<_>>(),
    }))
}

fn handle_get_playlists(handle: &AppHandle<AppState>, params: &Value) -> Result<Value, String> {
    let refresh = optional_bool(params, "refresh", false)?;

    if let Some(provider) = optional_service_or_provider(params)? {
        let (has_auth, has_loaded_library, cached) = with_state(handle, false, move |s, _| {
            (
                s.is_provider_authenticated(provider),
                s.has_loaded_library_for(provider),
                s.cached_library_for(provider).playlists,
            )
        })?;
        if !has_auth {
            return Err(not_signed_in_error(provider));
        }

        let playlists = if refresh || !has_loaded_library || cached.is_empty() {
            let (epoch, library) = fetch_library_for(handle, provider)?;
            let list = library.playlists.clone();
            with_state(handle, true, move |s, tx| {
                tx.instant();
                s.apply_external_library_for(provider, epoch, library);
            })?;
            list
        } else {
            cached
        };

        return Ok(json!({
            "provider": provider.id(),
            "providers": [provider.id()],
            "count": playlists.len(),
            "playlists": playlists.iter().map(browse_summary_json).collect::<Vec<_>>(),
        }));
    }

    let (providers, pooled) = resolve_pooled_library(handle, refresh, LibrarySliceKind::Playlists)?;
    let provider_ids = provider_id_list(&providers);
    Ok(json!({
        "provider": pooled_provider_label(&providers),
        "providers": provider_ids,
        "count": pooled.playlists.len(),
        "playlists": pooled.playlists.iter().map(browse_summary_json).collect::<Vec<_>>(),
    }))
}

struct CreatePlaylistParams {
    title: String,
    description: String,
    privacy: PlaylistPrivacy,
    explicit_provider: Option<MusicProvider>,
    track_ids: Vec<String>,
}

fn parse_create_playlist_params(params: &Value) -> Result<CreatePlaylistParams, String> {
    let title = required_str(params, "title")?.to_string();
    let description = optional_str(params, "description")?.unwrap_or("").to_string();
    let privacy = match optional_str(params, "privacy")? {
        Some(raw) => PlaylistPrivacy::parse(raw).ok_or_else(|| {
            format!("Unknown playlist privacy '{raw}'. Expected one of: private, unlisted, public.")
        })?,
        None => PlaylistPrivacy::Private,
    };
    let explicit_provider = optional_service_or_provider(params)?;
    let track_ids = optional_string_array(params, "track_ids")?;

    Ok(CreatePlaylistParams {
        title,
        description,
        privacy,
        explicit_provider,
        track_ids,
    })
}

struct AddToPlaylistParams {
    playlist_id: String,
    track_ids: Vec<String>,
    explicit_provider: Option<MusicProvider>,
}

fn parse_add_to_playlist_params(params: &Value) -> Result<AddToPlaylistParams, String> {
    let playlist_id = required_str(params, "playlist_id")?.to_string();
    let track_ids = required_non_empty_string_array(params, "track_ids")?;
    let explicit_provider = optional_service_or_provider(params)?;

    Ok(AddToPlaylistParams {
        playlist_id,
        track_ids,
        explicit_provider,
    })
}

struct RemoveFromPlaylistParams {
    playlist_id: String,
    track_ids: Vec<String>,
    set_video_ids: Vec<String>,
    explicit_provider: Option<MusicProvider>,
}

fn parse_remove_from_playlist_params(params: &Value) -> Result<RemoveFromPlaylistParams, String> {
    let playlist_id = required_str(params, "playlist_id")?.to_string();
    let track_ids = required_non_empty_string_array(params, "track_ids")?;
    let set_video_ids = optional_string_array(params, "set_video_ids")?;
    if !set_video_ids.is_empty() && set_video_ids.len() != track_ids.len() {
        return Err(
            "Parameters 'track_ids' and 'set_video_ids' must have the same length when 'set_video_ids' is provided."
                .to_string(),
        );
    }
    let explicit_provider = optional_service_or_provider(params)?;

    Ok(RemoveFromPlaylistParams {
        playlist_id,
        track_ids,
        set_video_ids,
        explicit_provider,
    })
}

fn handle_create_playlist(handle: &AppHandle<AppState>, params: &Value) -> Result<Value, String> {
    let args = parse_create_playlist_params(params)?;
    let provider = match args.explicit_provider {
        Some(provider) => provider,
        None => with_state(handle, false, |s, _| s.default_playlist_provider())?,
    };

    let (epoch, summary, effective_privacy) = match provider {
        MusicProvider::YouTubeMusic => {
            let (epoch, auth) = require_auth_with_epoch(handle)?;
            let summary = InnerTubeClient::new(Some(auth)).create_playlist(
                &args.title,
                &args.description,
                args.privacy,
                &args.track_ids,
            )?;
            (epoch, summary, args.privacy)
        }
        MusicProvider::Spotify => {
            let (epoch, spotify) = require_spotify_with_epoch(handle)?;
            let is_public = args.privacy.is_spotify_public();
            let summary = spotify.create_playlist(
                &args.title,
                &args.description,
                is_public,
                &args.track_ids,
            )?;
            let effective_privacy = if is_public {
                PlaylistPrivacy::Public
            } else {
                PlaylistPrivacy::Private
            };
            (epoch, summary, effective_privacy)
        }
    };

    let summary_for_ui = summary.clone();
    with_state(handle, true, move |s, tx| {
        tx.instant();
        s.apply_external_playlist_created(provider, epoch, summary_for_ui);
    })?;

    Ok(create_playlist_response_json(
        provider,
        effective_privacy,
        args.track_ids.len(),
        &summary,
    ))
}

fn handle_add_to_playlist(handle: &AppHandle<AppState>, params: &Value) -> Result<Value, String> {
    let args = parse_add_to_playlist_params(params)?;
    let default_provider = if args.explicit_provider.is_none() {
        with_state(handle, false, |s, _| s.default_playlist_provider())?
    } else {
        MusicProvider::YouTubeMusic
    };
    let provider = infer_playlist_provider(
        &args.playlist_id,
        &args.track_ids,
        args.explicit_provider,
        default_provider,
    );
    let (normalized_playlist_id, browse_id) = normalize_playlist_ids(provider, &args.playlist_id)?;

    let (epoch, added_count) = match provider {
        MusicProvider::YouTubeMusic => {
            let (epoch, auth) = require_auth_with_epoch(handle)?;
            let count = InnerTubeClient::new(Some(auth))
                .add_to_playlist(&normalized_playlist_id, &args.track_ids)?;
            (epoch, count)
        }
        MusicProvider::Spotify => {
            let (epoch, spotify) = require_spotify_with_epoch(handle)?;
            let count = spotify.add_to_playlist(&normalized_playlist_id, &args.track_ids)?;
            (epoch, count)
        }
    };

    let browse_id_for_ui = browse_id.clone();
    with_state(handle, true, move |s, tx| {
        tx.instant();
        s.apply_external_playlist_modified(provider, epoch, &browse_id_for_ui);
    })?;

    Ok(json!({
        "playlist_id": normalized_playlist_id,
        "browse_id": browse_id,
        "service": provider.id(),
        "provider": provider.id(),
        "added_count": added_count,
    }))
}

fn handle_remove_from_playlist(
    handle: &AppHandle<AppState>,
    params: &Value,
) -> Result<Value, String> {
    let args = parse_remove_from_playlist_params(params)?;
    let default_provider = if args.explicit_provider.is_none() {
        with_state(handle, false, |s, _| s.default_playlist_provider())?
    } else {
        MusicProvider::YouTubeMusic
    };
    let provider = infer_playlist_provider(
        &args.playlist_id,
        &args.track_ids,
        args.explicit_provider,
        default_provider,
    );
    let (normalized_playlist_id, browse_id) = normalize_playlist_ids(provider, &args.playlist_id)?;

    let (epoch, removed_count) = match provider {
        MusicProvider::YouTubeMusic => {
            let (epoch, auth) = require_auth_with_epoch(handle)?;
            let client = InnerTubeClient::new(Some(auth));
            let pairs = resolve_ytm_removal_pairs_for_client(
                &client,
                &browse_id,
                &args.track_ids,
                &args.set_video_ids,
            )?;
            let count = client.remove_from_playlist(&normalized_playlist_id, &pairs)?;
            (epoch, count)
        }
        MusicProvider::Spotify => {
            let (epoch, spotify) = require_spotify_with_epoch(handle)?;
            let count = spotify.remove_from_playlist(&normalized_playlist_id, &args.track_ids)?;
            (epoch, count)
        }
    };

    let browse_id_for_ui = browse_id.clone();
    with_state(handle, true, move |s, tx| {
        tx.instant();
        s.apply_external_playlist_modified(provider, epoch, &browse_id_for_ui);
    })?;

    Ok(json!({
        "playlist_id": normalized_playlist_id,
        "browse_id": browse_id,
        "service": provider.id(),
        "provider": provider.id(),
        "removed_count": removed_count,
    }))
}

fn standalone_require_ytm_client() -> Result<InnerTubeClient, String> {
    let mut creds = crate::auth::load_credentials()
        .ok_or_else(|| not_signed_in_error(MusicProvider::YouTubeMusic))?;
    if creds.auth_user.is_none() {
        let client = InnerTubeClient::new(Some(creds.clone()));
        if let Some(resolved_user) = client.resolve_auth_user() {
            creds.auth_user = Some(resolved_user);
        }
    }
    Ok(InnerTubeClient::new(Some(creds)))
}

fn standalone_spotify_client() -> &'static SpotifyClient {
    static CLIENT: OnceLock<SpotifyClient> = OnceLock::new();
    CLIENT.get_or_init(SpotifyClient::new)
}

fn standalone_require_spotify_client() -> Result<&'static SpotifyClient, String> {
    if !crate::spotify::has_saved_credentials() {
        return Err(not_signed_in_error(MusicProvider::Spotify));
    }
    let spotify = standalone_spotify_client();
    if !spotify.is_authenticated() {
        return Err(not_signed_in_error(MusicProvider::Spotify));
    }
    Ok(spotify)
}

fn standalone_default_playlist_provider() -> MusicProvider {
    if crate::auth::load_credentials().is_some() {
        return MusicProvider::YouTubeMusic;
    }
    if crate::spotify::has_saved_credentials() {
        return MusicProvider::Spotify;
    }
    MusicProvider::YouTubeMusic
}

fn standalone_get_playlists(params: &Value) -> Result<Value, String> {
    let _refresh = optional_bool(params, "refresh", false)?;

    if let Some(provider) = optional_service_or_provider(params)? {
        let playlists = match provider {
            MusicProvider::YouTubeMusic => standalone_require_ytm_client()?.fetch_library()?.playlists,
            MusicProvider::Spotify => standalone_require_spotify_client()?.fetch_library()?.playlists,
        };
        return Ok(json!({
            "provider": provider.id(),
            "providers": [provider.id()],
            "count": playlists.len(),
            "playlists": playlists.iter().map(browse_summary_json).collect::<Vec<_>>(),
        }));
    }

    let has_ytm = crate::auth::load_credentials().is_some();
    let has_sp = crate::spotify::has_saved_credentials();

    let mut providers = Vec::new();
    if has_ytm {
        providers.push(MusicProvider::YouTubeMusic);
    }
    if has_sp {
        providers.push(MusicProvider::Spotify);
    }
    if providers.is_empty() {
        return Err(
            "Not signed in to YouTube Music or Spotify. Connect an account in the app first."
                .to_string(),
        );
    }

    let (ytm_res, sp_res) = match (has_ytm, has_sp) {
        (true, true) => {
            let spotify = standalone_spotify_client();
            thread::scope(|scope| {
                let ytm_task = scope.spawn(|| standalone_require_ytm_client()?.fetch_library());
                let sp_task = scope.spawn(move || spotify.fetch_library());
                let ytm = ytm_task
                    .join()
                    .unwrap_or_else(|_| Err("YouTube Music library worker panicked.".to_string()));
                let sp = sp_task
                    .join()
                    .unwrap_or_else(|_| Err("Spotify library worker panicked.".to_string()));
                (Some(ytm), Some(sp))
            })
        }
        (true, false) => (Some(standalone_require_ytm_client()?.fetch_library()), None),
        (false, true) => (None, Some(standalone_spotify_client().fetch_library())),
        (false, false) => (None, None),
    };

    let (ytm_lib, ytm_err) = match ytm_res {
        Some(Ok(lib)) => (Some(lib), None),
        Some(Err(err)) => (None, Some(err)),
        None => (None, None),
    };
    let (sp_lib, sp_err) = match sp_res {
        Some(Ok(lib)) => (Some(lib), None),
        Some(Err(err)) => (None, Some(err)),
        None => (None, None),
    };

    if ytm_lib.is_none() && sp_lib.is_none() {
        return match (ytm_err, sp_err) {
            (Some(e1), Some(e2)) => Err(format!(
                "Failed to load library across all providers (YouTube Music: {e1}; Spotify: {e2})"
            )),
            (Some(e), None) | (None, Some(e)) => Err(e),
            (None, None) => Err("Failed to load library.".to_string()),
        };
    }
    if let Some(err) = ytm_err {
        eprintln!("IPC: YouTube Music library fetch failed during standalone get_playlists: {err}");
    }
    if let Some(err) = sp_err {
        eprintln!("IPC: Spotify library fetch failed during standalone get_playlists: {err}");
    }

    let pooled =
        crate::state::pool_library_data(&ytm_lib.unwrap_or_default(), &sp_lib.unwrap_or_default());
    let provider_ids = provider_id_list(&providers);
    Ok(json!({
        "provider": pooled_provider_label(&providers),
        "providers": provider_ids,
        "count": pooled.playlists.len(),
        "playlists": pooled.playlists.iter().map(browse_summary_json).collect::<Vec<_>>(),
    }))
}

fn standalone_create_playlist(params: &Value) -> Result<Value, String> {
    let args = parse_create_playlist_params(params)?;
    let provider = args
        .explicit_provider
        .unwrap_or_else(standalone_default_playlist_provider);

    let (summary, effective_privacy) = match provider {
        MusicProvider::YouTubeMusic => {
            let client = standalone_require_ytm_client()?;
            let summary = client.create_playlist(
                &args.title,
                &args.description,
                args.privacy,
                &args.track_ids,
            )?;
            (summary, args.privacy)
        }
        MusicProvider::Spotify => {
            let spotify = standalone_require_spotify_client()?;
            let is_public = args.privacy.is_spotify_public();
            let summary = spotify.create_playlist(
                &args.title,
                &args.description,
                is_public,
                &args.track_ids,
            )?;
            let effective_privacy = if is_public {
                PlaylistPrivacy::Public
            } else {
                PlaylistPrivacy::Private
            };
            (summary, effective_privacy)
        }
    };

    Ok(create_playlist_response_json(
        provider,
        effective_privacy,
        args.track_ids.len(),
        &summary,
    ))
}

fn standalone_add_to_playlist(params: &Value) -> Result<Value, String> {
    let args = parse_add_to_playlist_params(params)?;
    let provider = infer_playlist_provider_lazy(
        &args.playlist_id,
        &args.track_ids,
        args.explicit_provider,
        standalone_default_playlist_provider,
    );
    let (normalized_playlist_id, browse_id) = normalize_playlist_ids(provider, &args.playlist_id)?;

    let added_count = match provider {
        MusicProvider::YouTubeMusic => {
            let client = standalone_require_ytm_client()?;
            client.add_to_playlist(&normalized_playlist_id, &args.track_ids)?
        }
        MusicProvider::Spotify => {
            let spotify = standalone_require_spotify_client()?;
            spotify.add_to_playlist(&normalized_playlist_id, &args.track_ids)?
        }
    };

    Ok(json!({
        "playlist_id": normalized_playlist_id,
        "browse_id": browse_id,
        "service": provider.id(),
        "provider": provider.id(),
        "added_count": added_count,
    }))
}

fn standalone_remove_from_playlist(params: &Value) -> Result<Value, String> {
    let args = parse_remove_from_playlist_params(params)?;
    let provider = infer_playlist_provider_lazy(
        &args.playlist_id,
        &args.track_ids,
        args.explicit_provider,
        standalone_default_playlist_provider,
    );
    let (normalized_playlist_id, browse_id) = normalize_playlist_ids(provider, &args.playlist_id)?;

    let removed_count = match provider {
        MusicProvider::YouTubeMusic => {
            let client = standalone_require_ytm_client()?;
            let pairs = resolve_ytm_removal_pairs_for_client(
                &client,
                &browse_id,
                &args.track_ids,
                &args.set_video_ids,
            )?;
            client.remove_from_playlist(&normalized_playlist_id, &pairs)?
        }
        MusicProvider::Spotify => {
            let spotify = standalone_require_spotify_client()?;
            spotify.remove_from_playlist(&normalized_playlist_id, &args.track_ids)?
        }
    };

    Ok(json!({
        "playlist_id": normalized_playlist_id,
        "browse_id": browse_id,
        "service": provider.id(),
        "provider": provider.id(),
        "removed_count": removed_count,
    }))
}

fn create_playlist_response_json(
    provider: MusicProvider,
    effective_privacy: PlaylistPrivacy,
    added_count: usize,
    summary: &BrowseSummary,
) -> Value {
    let raw_playlist_id = browse_summary_id(summary);
    json!({
        "playlist_id": raw_playlist_id,
        "browse_id": summary.browse_id,
        "title": summary.title,
        "service": provider.id(),
        "provider": provider.id(),
        "privacy": effective_privacy.id(),
        "added_count": added_count,
        "url": ShareTarget::from_browse(summary).share_url(),
    })
}

fn normalize_playlist_ids(
    provider: MusicProvider,
    raw_playlist_id: &str,
) -> Result<(String, String), String> {
    match provider {
        MusicProvider::YouTubeMusic => {
            let extracted = crate::clipboard_offer::parse_youtube_url(raw_playlist_id)
                .and_then(|target| target.playlist_id().map(str::to_string));
            let source = extracted.as_deref().unwrap_or(raw_playlist_id);
            let normalized = crate::innertube::normalize_playlist_id(source);
            if normalized.is_empty() {
                return Err("Parameter 'playlist_id' must not be empty.".to_string());
            }
            let browse_id = crate::innertube::playlist_browse_id(&normalized);
            Ok((normalized, browse_id))
        }
        MusicProvider::Spotify => {
            let (kind, normalized) =
                parse_spotify_collection_id(raw_playlist_id, BrowseKind::Playlist);
            if kind != BrowseKind::Playlist
                || normalized.is_empty()
                || !crate::spotify::is_valid_spotify_id(&normalized)
            {
                return Err("Invalid Spotify playlist ID.".to_string());
            }
            let browse_id = format!("spotify:playlist:{normalized}");
            Ok((normalized, browse_id))
        }
    }
}

fn resolve_ytm_removal_pairs_for_client(
    client: &InnerTubeClient,
    browse_id: &str,
    track_ids: &[String],
    explicit_set_video_ids: &[String],
) -> Result<Vec<(String, String)>, String> {
    if !explicit_set_video_ids.is_empty() {
        return Ok(track_ids
            .iter()
            .zip(explicit_set_video_ids.iter())
            .map(|(vid, set_id)| {
                let normalized_vid = crate::clipboard_offer::parse_youtube_url(vid)
                    .and_then(|target| target.video_id().map(str::to_string))
                    .unwrap_or_else(|| vid.clone());
                (normalized_vid, set_id.clone())
            })
            .collect());
    }

    let detail = client.browse_collection(browse_id)?;
    resolve_ytm_removal_pairs(&detail.tracks, track_ids)
}

fn resolve_ytm_removal_pairs(
    tracks: &[Track],
    requested_video_ids: &[String],
) -> Result<Vec<(String, String)>, String> {
    let mut used_indices = vec![false; tracks.len()];
    let mut used_set_video_ids = HashSet::new();
    let mut pairs = Vec::new();
    let mut matched_without_set_id = false;

    for requested in requested_video_ids {
        let target_id = crate::clipboard_offer::parse_youtube_url(requested)
            .and_then(|target| target.video_id().map(str::to_string))
            .unwrap_or_else(|| requested.trim().to_string());

        for (idx, track) in tracks.iter().enumerate() {
            if used_indices[idx] || track.video_id != target_id {
                continue;
            }
            if let Some(set_video_id) = track
                .set_video_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                if !used_set_video_ids.insert(set_video_id.to_string()) {
                    continue;
                }
                used_indices[idx] = true;
                pairs.push((track.video_id.clone(), set_video_id.to_string()));
                break;
            } else {
                matched_without_set_id = true;
            }
        }
    }

    if pairs.is_empty() {
        if matched_without_set_id {
            return Err(
                "Matching tracks in this YouTube Music playlist do not include removable set_video_id entries (the playlist may be read-only or not owned by your account)."
                    .to_string(),
            );
        }
        return Err(
            "None of the requested track_ids were found in the YouTube Music playlist.".to_string(),
        );
    }

    Ok(pairs)
}

fn handle_get_history(handle: &AppHandle<AppState>, params: &Value) -> Result<Value, String> {
    let limit = optional_usize(params, "limit")?.unwrap_or(50);
    if limit == 0 {
        return Err("Parameter 'limit' must be >= 1.".to_string());
    }
    let refresh = optional_bool(params, "refresh", false)?;

    if let Some(provider) = optional_provider(params)? {
        let (has_auth, has_loaded_cloud, current_sections) =
            with_state(handle, false, move |s, _| {
                (
                    s.is_provider_authenticated(provider),
                    s.has_loaded_cloud_history_for(provider),
                    s.history_sections_for(provider),
                )
            })?;

        let (is_authenticated, sections) = if has_auth && (refresh || !has_loaded_cloud) {
            if let Some((epoch, cloud_sections)) = fetch_history_for(handle, provider)? {
                with_state(handle, true, move |s, tx| {
                    tx.instant();
                    s.apply_external_history_for(provider, epoch, cloud_sections);
                    (
                        s.is_provider_authenticated(provider),
                        s.history_sections_for(provider),
                    )
                })?
            } else {
                with_state(handle, false, move |s, _| {
                    (
                        s.is_provider_authenticated(provider),
                        s.history_sections_for(provider),
                    )
                })?
            }
        } else {
            (has_auth, current_sections)
        };

        return Ok(history_response_json(
            provider.id(),
            &[provider.id()],
            is_authenticated,
            &sections,
            limit,
        ));
    }

    let (connected, need_ytm, need_sp) = with_state(handle, false, move |s, _| {
        let connected = s.connected_providers();
        let need_ytm = connected.contains(&MusicProvider::YouTubeMusic)
            && (refresh || !s.has_loaded_cloud_history_for(MusicProvider::YouTubeMusic));
        let need_sp = connected.contains(&MusicProvider::Spotify)
            && (refresh || !s.has_loaded_cloud_history_for(MusicProvider::Spotify));
        (connected, need_ytm, need_sp)
    })?;

    let (ytm_fetch, sp_fetch) = match (need_ytm, need_sp) {
        (true, true) => {
            let h_ytm = handle.clone();
            let h_sp = handle.clone();
            thread::scope(|scope| {
                let ytm_task =
                    scope.spawn(move || fetch_history_for(&h_ytm, MusicProvider::YouTubeMusic));
                let sp_task =
                    scope.spawn(move || fetch_history_for(&h_sp, MusicProvider::Spotify));
                let ytm_res = ytm_task
                    .join()
                    .unwrap_or_else(|_| Err("YouTube Music history worker panicked.".to_string()));
                let sp_res = sp_task
                    .join()
                    .unwrap_or_else(|_| Err("Spotify history worker panicked.".to_string()));
                (Some(ytm_res), Some(sp_res))
            })
        }
        (true, false) => (Some(fetch_history_for(handle, MusicProvider::YouTubeMusic)), None),
        (false, true) => (None, Some(fetch_history_for(handle, MusicProvider::Spotify))),
        (false, false) => (None, None),
    };

    let (fetched_ytm, ytm_err) = match ytm_fetch {
        Some(Ok(data)) => (data, None),
        Some(Err(err)) => (None, Some(err)),
        None => (None, None),
    };
    let (fetched_sp, sp_err) = match sp_fetch {
        Some(Ok(data)) => (data, None),
        Some(Err(err)) => (None, Some(err)),
        None => (None, None),
    };

    let all_attempted_failed = match (need_ytm, need_sp) {
        (true, true) => ytm_err.is_some() && sp_err.is_some(),
        (true, false) => ytm_err.is_some() && connected.len() == 1,
        (false, true) => sp_err.is_some() && connected.len() == 1,
        (false, false) => false,
    };
    if all_attempted_failed {
        return match (ytm_err, sp_err) {
            (Some(e1), Some(e2)) => Err(format!(
                "Failed to load history across all providers (YouTube Music: {e1}; Spotify: {e2})"
            )),
            (Some(e), None) | (None, Some(e)) => Err(e),
            (None, None) => Err("Failed to load history.".to_string()),
        };
    }
    if let Some(err) = ytm_err {
        eprintln!("IPC: YouTube Music history fetch failed during unified get_history: {err}");
    }
    if let Some(err) = sp_err {
        eprintln!("IPC: Spotify history fetch failed during unified get_history: {err}");
    }

    let (connected_after, sections) = if fetched_ytm.is_some() || fetched_sp.is_some() {
        with_state(handle, true, move |s, tx| {
            tx.instant();
            if let Some((epoch, cloud_sections)) = fetched_ytm {
                s.apply_external_history_for(MusicProvider::YouTubeMusic, epoch, cloud_sections);
            }
            if let Some((epoch, cloud_sections)) = fetched_sp {
                s.apply_external_history_for(MusicProvider::Spotify, epoch, cloud_sections);
            }
            (s.connected_providers(), s.pooled_history_sections())
        })?
    } else {
        with_state(handle, false, |s, _| {
            (s.connected_providers(), s.pooled_history_sections())
        })?
    };

    let is_authenticated = !connected_after.is_empty();
    let provider_ids = provider_id_list(&connected_after);
    Ok(history_response_json(
        pooled_provider_label(&connected_after),
        &provider_ids,
        is_authenticated,
        &sections,
        limit,
    ))
}

#[derive(Debug, PartialEq)]
struct SessionSignalsQueryParams {
    scope: SessionSignalsScope,
    since_id: Option<u64>,
    since_ms: Option<u64>,
    limit: usize,
    kinds: Vec<SessionSignalKind>,
}

fn parse_session_signals_params(params: &Value) -> Result<SessionSignalsQueryParams, String> {
    if !params.is_null() && !params.is_object() {
        return Err(
            "Parameter payload for 'get_session_signals' must be a JSON object.".to_string(),
        );
    }

    let scope = match params.get("scope") {
        None | Some(Value::Null) => SessionSignalsScope::Session,
        Some(Value::String(raw)) => SessionSignalsScope::parse(raw)?,
        Some(_) => return Err("Parameter 'scope' must be a string.".to_string()),
    };
    let since_id = optional_u64(params, "since_id")?;
    let since_ms = optional_u64(params, "since_ms")?;
    let raw_limit = optional_usize(params, "limit")?.unwrap_or(DEFAULT_SESSION_SIGNALS_LIMIT);
    if raw_limit == 0 {
        return Err("Parameter 'limit' must be >= 1.".to_string());
    }
    let limit = raw_limit.clamp(1, MAX_SESSION_SIGNALS);
    let raw_kinds = optional_string_array(params, "kinds")?;
    let mut kinds = Vec::with_capacity(raw_kinds.len());
    for raw in raw_kinds {
        kinds.push(SessionSignalKind::parse(&raw)?);
    }

    Ok(SessionSignalsQueryParams {
        scope,
        since_id,
        since_ms,
        limit,
        kinds,
    })
}

fn handle_get_session_signals(handle: &AppHandle<AppState>, params: &Value) -> Result<Value, String> {
    let query = parse_session_signals_params(params)?;
    with_state(handle, false, move |s, _| {
        let kinds_filter = (!query.kinds.is_empty()).then_some(query.kinds.as_slice());
        let snapshot = s.session_signals.query_with_options(
            query.scope,
            query.since_id,
            query.since_ms,
            Some(query.limit),
            kinds_filter,
        );
        session_signals_snapshot_json(&snapshot)
    })
}

#[derive(Debug, PartialEq)]
struct TasteProfileQueryParams {
    days: u32,
    cooldown_hours: u32,
    limit: usize,
    provider: Option<MusicProvider>,
}

fn parse_taste_profile_params(params: &Value) -> Result<TasteProfileQueryParams, String> {
    if !params.is_null() && !params.is_object() {
        return Err(
            "Parameter payload for 'get_taste_profile' must be a JSON object.".to_string(),
        );
    }

    let days = match optional_u64(params, "days")? {
        None => DEFAULT_TASTE_PROFILE_DAYS,
        Some(0) => return Err("Parameter 'days' must be >= 1.".to_string()),
        Some(raw) => raw.min(u64::from(MAX_TASTE_PROFILE_DAYS)) as u32,
    };
    let cooldown_hours = match optional_u64(params, "cooldown_hours")? {
        None => DEFAULT_TASTE_COOLDOWN_HOURS,
        Some(0) => return Err("Parameter 'cooldown_hours' must be >= 1.".to_string()),
        Some(raw) => raw.min(u64::from(MAX_TASTE_COOLDOWN_HOURS)) as u32,
    };
    let raw_limit = optional_usize(params, "limit")?.unwrap_or(DEFAULT_TASTE_LIMIT);
    if raw_limit == 0 {
        return Err("Parameter 'limit' must be >= 1.".to_string());
    }
    let limit = raw_limit.clamp(1, MAX_TASTE_LIMIT);
    let provider = optional_provider(params)?;

    Ok(TasteProfileQueryParams {
        days,
        cooldown_hours,
        limit,
        provider,
    })
}

fn handle_get_taste_profile(handle: &AppHandle<AppState>, params: &Value) -> Result<Value, String> {
    let query = parse_taste_profile_params(params)?;
    with_state(handle, false, move |s, _| {
        let profile = s.session_signals.taste_profile(
            query.days,
            query.cooldown_hours,
            query.limit,
            query.provider,
        );
        taste_profile_json(&profile)
    })
}

fn handle_open_collection(handle: &AppHandle<AppState>, params: &Value) -> Result<Value, String> {
    let browse_id = required_str(params, "browse_id")?.to_string();
    let play = optional_bool(params, "play", false)?;
    let explicit_track_index = optional_usize(params, "track_index")?;
    let track_index = explicit_track_index.unwrap_or(0);
    let fallback_kind = optional_str(params, "kind")?
        .map(parse_browse_kind)
        .transpose()?
        .unwrap_or(BrowseKind::Playlist);
    let write = parse_queue_write_params(params)?;
    if play {
        precheck_expected_revision(handle, write.expected_revision)?;
    }
    let provider = match optional_provider(params)? {
        Some(provider) => provider,
        None if is_spotify_collection_ref(&browse_id) => MusicProvider::Spotify,
        None => with_state(handle, false, |s, _| default_provider_for_ipc(s))?,
    };

    let detail = match provider {
        MusicProvider::YouTubeMusic => {
            let auth = resolve_auth(handle)?;
            InnerTubeClient::new(auth).browse_collection(&browse_id)?
        }
        MusicProvider::Spotify => {
            let (_, spotify) = require_spotify_with_epoch(handle)?;
            spotify.browse_collection(&browse_id, fallback_kind)?
        }
    };

    if play
        && let Some(idx) = explicit_track_index
        && idx >= detail.tracks.len()
    {
        return Err(format!(
            "Parameter 'track_index' ({idx}) is out of bounds for '{}' ({} tracks).",
            detail.title,
            detail.tracks.len()
        ));
    }

    let detail_for_ui = detail.clone();
    let revision = with_state(handle, true, move |s, tx| {
        if play {
            check_expected_revision(s, write.expected_revision)?;
        }
        tx.instant();
        s.apply_external_collection_with_origin(detail_for_ui, play, track_index, write.origin);
        Ok::<_, String>(s.queue_revision())
    })??;

    let playing = play && !detail.tracks.is_empty();
    Ok(json!({
        "provider": detail.provider.id(),
        "browse_id": detail.browse_id,
        "title": detail.title,
        "subtitle": detail.subtitle,
        "kind": browse_kind_str(detail.kind),
        "track_count": detail.tracks.len(),
        "tracks": detail.tracks.iter().map(track_json).collect::<Vec<_>>(),
        "playing": playing,
        "track_index": if playing { Some(track_index) } else { None },
        "revision": revision,
    }))
}

fn handle_like_track(handle: &AppHandle<AppState>, params: &Value) -> Result<Value, String> {
    let liked = required_bool(params, "liked")?;
    let explicit_provider = optional_provider(params)?;
    let (provider, video_id) = match optional_str(params, "video_id")? {
        Some(vid) => {
            let provider = resolve_track_provider(handle, explicit_provider, Some(vid))?;
            let normalized_id = match provider {
                MusicProvider::YouTubeMusic => vid.to_string(),
                MusicProvider::Spotify => {
                    extract_spotify_track_id(vid).unwrap_or_else(|| vid.to_string())
                }
            };
            (provider, normalized_id)
        }
        None => with_state(handle, false, |s, _| {
            s.current_track()
                .map(|t| (t.provider, t.video_id.clone()))
        })?
        .ok_or_else(|| {
            "No track is currently playing and no 'video_id' was provided.".to_string()
        })?,
    };

    let epoch = match provider {
        MusicProvider::YouTubeMusic => {
            let (epoch, auth) = require_auth_with_epoch(handle)?;
            InnerTubeClient::new(Some(auth)).set_like(&video_id, liked)?;
            epoch
        }
        MusicProvider::Spotify => {
            let (epoch, spotify) = require_spotify_with_epoch(handle)?;
            spotify.set_like(&video_id, liked)?;
            epoch
        }
    };

    let video_id_for_ui = video_id.clone();
    with_state(handle, true, move |s, tx| {
        tx.instant();
        s.apply_external_like_for(provider, epoch, &video_id_for_ui, liked);
    })?;

    Ok(json!({
        "provider": provider.id(),
        "video_id": video_id,
        "liked": liked,
    }))
}

fn handle_list_themes(handle: &AppHandle<AppState>) -> Result<Value, String> {
    let (current_theme_id, current_theme_mode) =
        with_state(handle, false, |s, _| (s.theme_id.clone(), s.theme_mode))?;
    let themes: Vec<Value> = theme::all_themes()
        .iter()
        .map(|info| {
            json!({
                "id": info.id,
                "name": info.name,
            })
        })
        .collect();
    Ok(json!({
        "current_theme_id": current_theme_id,
        "current_theme_name": theme::theme_name(&current_theme_id),
        "current_theme_mode": theme_mode_str(current_theme_mode),
        "count": themes.len(),
        "themes": themes,
    }))
}

fn handle_set_theme(handle: &AppHandle<AppState>, params: &Value) -> Result<Value, String> {
    let raw_theme_id = optional_str(params, "theme_id")?;
    let raw_mode = optional_str(params, "mode")?;

    let resolved_theme_id: Option<&'static str> = if let Some(raw_theme) = raw_theme_id {
        let all = theme::all_themes();
        let matched = all
            .iter()
            .find(|t| t.id.eq_ignore_ascii_case(raw_theme))
            .or_else(|| all.iter().find(|t| t.name.eq_ignore_ascii_case(raw_theme)));
        match matched {
            Some(info) => Some(info.id.as_str()),
            None => {
                return Err(format!(
                    "Unknown theme '{raw_theme}'. Call list_themes to see all available themes."
                ));
            }
        }
    } else {
        None
    };

    let parsed_mode = raw_mode.map(parse_theme_mode).transpose()?;

    if resolved_theme_id.is_none() && parsed_mode.is_none() {
        return Err("Provide at least one of 'theme_id' or 'mode'.".to_string());
    }

    with_state(handle, true, move |s, tx| {
        if let Some(id) = resolved_theme_id {
            s.select_theme(id, tx);
        }
        if let Some(mode) = parsed_mode {
            s.set_theme_mode(mode, tx);
        }
        json!({
            "theme_id": s.theme_id,
            "theme_name": theme::theme_name(&s.theme_id),
            "theme_mode": theme_mode_str(s.theme_mode),
        })
    })
}

fn handle_navigate(handle: &AppHandle<AppState>, params: &Value) -> Result<Value, String> {
    let raw_tab = required_str(params, "tab")?;
    let tab = parse_nav_tab(raw_tab)?;
    let provider = optional_provider(params)?;

    with_state(handle, true, move |s, tx| {
        tx.instant();
        s.close_theme_picker();
        s.close_accounts_modal();
        s.close_create_playlist_modal();
        s.close_add_to_playlist_modal();
        s.close_speaker_picker();
        if let Some(provider) = provider {
            s.set_active_provider(provider);
        }
        s.select_tab(tab);
        json!({
            "active_tab": nav_tab_str(s.active_tab),
            "active_provider": s.active_provider.id(),
        })
    })
}

fn eq_json(eq: &EqSettings) -> Value {
    let available_presets: Vec<Value> = EqPreset::PRESET_CHOICES
        .iter()
        .map(|p| {
            json!({
                "id": p.id(),
                "label": p.label(),
            })
        })
        .collect();
    json!({
        "enabled": eq.enabled,
        "preset": eq.preset.id(),
        "preset_label": eq.preset.label(),
        "bands": eq.bands,
        "band_labels": EQ_BAND_LABELS,
        "frequencies_hz": EQ_FREQUENCIES_HZ,
        "preamp_db": eq.preamp_db,
        "available_presets": available_presets,
    })
}

fn handle_get_eq(handle: &AppHandle<AppState>) -> Result<Value, String> {
    let eq = with_state(handle, false, |s, _| s.eq.clone())?;
    Ok(eq_json(&eq))
}

fn handle_set_eq(handle: &AppHandle<AppState>, params: &Value) -> Result<Value, String> {
    if !params.is_object() {
        return Err("Parameter payload for 'set_eq' must be a JSON object.".to_string());
    }

    let reset = optional_bool(params, "reset", false)?;
    let preset = match optional_str(params, "preset")? {
        Some(raw) => match EqPreset::from_name(raw) {
            Some(EqPreset::Custom) => {
                let valid: Vec<&str> = EqPreset::PRESET_CHOICES.iter().map(|p| p.id()).collect();
                return Err(format!(
                    "EQ preset 'custom' cannot be selected directly; pass 'bands' or 'band_index' + 'gain_db' instead. Expected one of: {}.",
                    valid.join(", ")
                ));
            }
            Some(p) => Some(p),
            None => {
                let valid: Vec<&str> = EqPreset::PRESET_CHOICES.iter().map(|p| p.id()).collect();
                return Err(format!(
                    "Unknown EQ preset '{raw}'. Expected one of: {}.",
                    valid.join(", ")
                ));
            }
        },
        None => None,
    };
    let bands = optional_eq_bands(params)?;
    let band_index = optional_usize(params, "band_index")?;
    let gain_db = optional_f64(params, "gain_db")?;
    let single_band = match (band_index, gain_db) {
        (Some(idx), Some(gain)) => {
            if idx >= EQ_BAND_COUNT {
                return Err(format!(
                    "Parameter 'band_index' ({idx}) must be between 0 and {}.",
                    EQ_BAND_COUNT - 1
                ));
            }
            if !(f64::from(EQ_MIN_DB)..=f64::from(EQ_MAX_DB)).contains(&gain) {
                return Err(format!(
                    "Parameter 'gain_db' ({gain}) must be between {EQ_MIN_DB} and {EQ_MAX_DB} dB."
                ));
            }
            Some((idx, (gain as f32).clamp(EQ_MIN_DB, EQ_MAX_DB)))
        }
        (Some(_), None) | (None, Some(_)) => {
            return Err(
                "Parameters 'band_index' and 'gain_db' must be provided together.".to_string(),
            );
        }
        (None, None) => None,
    };
    let preamp_db = match optional_f64(params, "preamp_db")? {
        Some(val) => {
            if !(f64::from(EQ_PREAMP_MIN_DB)..=f64::from(EQ_PREAMP_MAX_DB)).contains(&val) {
                return Err(format!(
                    "Parameter 'preamp_db' ({val}) must be between {EQ_PREAMP_MIN_DB} and {EQ_PREAMP_MAX_DB} dB."
                ));
            }
            Some((val as f32).clamp(EQ_PREAMP_MIN_DB, EQ_PREAMP_MAX_DB))
        }
        None => None,
    };
    let enabled = optional_bool_opt(params, "enabled")?;

    if !reset
        && preset.is_none()
        && bands.is_none()
        && single_band.is_none()
        && preamp_db.is_none()
        && enabled.is_none()
    {
        return Err(
            "Provide at least one of 'enabled', 'preset', 'bands', 'band_index' + 'gain_db', 'preamp_db', or 'reset': true."
                .to_string(),
        );
    }

    with_state(handle, true, move |s, tx| {
        tx.instant();
        let mut next = s.eq.clone();
        if reset {
            next.reset_flat();
        }
        if let Some(p) = preset {
            next.apply_preset(p);
        }
        if let Some(arr) = bands {
            next.bands = arr;
            if arr.iter().any(|&b| b.abs() > 0.05) {
                next.enabled = true;
            }
        }
        if let Some((idx, gain)) = single_band {
            next.set_band(idx, gain);
        }
        if let Some(preamp) = preamp_db {
            next.preamp_db = preamp;
            if preamp.abs() > 0.05 {
                next.enabled = true;
            }
        }
        if let Some(is_enabled) = enabled {
            next.enabled = is_enabled;
        }
        let next = next.normalized();
        s.apply_eq_settings(next);
        eq_json(&s.eq)
    })
}

fn handle_set_audio_quality(handle: &AppHandle<AppState>, params: &Value) -> Result<Value, String> {
    let raw = required_str(params, "quality")?;
    let quality = AudioQuality::parse(raw).ok_or_else(|| {
        format!("Unknown audio quality '{raw}'. Expected one of: best, high, standard.")
    })?;

    with_state(handle, true, move |s, tx| {
        s.set_audio_quality(quality, tx);
        json!({
            "audio_quality": s.audio_quality.id(),
            "label": s.audio_quality.label(),
            "detail": s.audio_quality.detail_label(),
        })
    })
}

fn audio_output_device_json(dev: &AudioOutputDevice) -> Value {
    json!({
        "id": dev.id,
        "name": dev.name,
        "kind": dev.kind.id(),
        "is_active": dev.is_active,
        "is_default": dev.is_default,
        // AirPlay speakers are only listed while macOS plays to them and are
        // chosen in Control Center, not here.
        "selectable": dev.kind.is_local(),
    })
}

fn outputs_snapshot_json(snap: &AudioOutputsSnapshot) -> Value {
    let outputs: Vec<Value> = snap.devices.iter().map(audio_output_device_json).collect();
    let active = snap.devices.iter().find(|d| d.is_active).map(|d| d.name.as_str());
    json!({
        "outputs": outputs,
        "active_output": active,
        "last_error": snap.last_error,
    })
}

const ONE_OUTPUT_ONLY: &str =
    "Muzak plays to one output at a time. Use the Control Center sound menu for AirPlay or multi-room.";

/// `set_outputs` / `set_output` take one output (`output`, or a one-element
/// `outputs` array for older callers). Muzak plays to a single local device;
/// AirPlay and multi-room are chosen in macOS Control Center.
fn parse_set_outputs_params(params: &Value) -> Result<String, String> {
    if !params.is_object() {
        return Err("Parameter payload for 'set_outputs' must be a JSON object.".to_string());
    }
    if params.get("all_home").is_some_and(|v| !v.is_null())
        || params.get("toggle").is_some_and(|v| !v.is_null())
    {
        return Err(ONE_OUTPUT_ONLY.to_string());
    }
    let single = optional_str(params, "output")?;
    let list = match params.get("outputs") {
        None | Some(Value::Null) => None,
        Some(_) => Some(optional_string_array(params, "outputs")?),
    };
    let selector = match (single, list) {
        (Some(one), None) => one.to_string(),
        (None, Some(list)) => match list.as_slice() {
            [one] => one.clone(),
            [] => return Err("Parameter 'outputs' must name one output.".to_string()),
            _ => return Err(ONE_OUTPUT_ONLY.to_string()),
        },
        (Some(_), Some(_)) => {
            return Err("Pass either 'output' or 'outputs', not both.".to_string());
        }
        (None, None) => {
            return Err("Provide 'output' (an id or name from list_outputs).".to_string());
        }
    };
    let trimmed = selector.trim();
    if trimmed.is_empty() {
        return Err("Parameter 'output' must not be empty.".to_string());
    }
    Ok(trimmed.to_string())
}

fn handle_list_outputs(handle: &AppHandle<AppState>, params: &Value) -> Result<Value, String> {
    if !params.is_null() && !params.is_object() {
        return Err("Parameter payload for 'list_outputs' must be a JSON object.".to_string());
    }
    let refresh = optional_bool(params, "refresh", false)?;
    let snap = with_state(handle, true, move |s, _| {
        if !s.is_demo_scene {
            if refresh {
                s.audio.refresh_outputs();
            }
            s.outputs = s.audio.outputs_snapshot();
        }
        s.outputs.clone()
    })?;
    Ok(outputs_snapshot_json(&snap))
}

fn handle_set_outputs(handle: &AppHandle<AppState>, params: &Value) -> Result<Value, String> {
    let selector = parse_set_outputs_params(params)?;
    with_state(handle, true, move |s, tx| {
        tx.instant();
        s.try_select_output(&selector)?;
        Ok(outputs_snapshot_json(&s.outputs))
    })?
}

fn parse_provider(raw: &str) -> Result<MusicProvider, String> {
    MusicProvider::parse(raw).ok_or_else(|| {
        format!("Unknown provider '{raw}'. Expected one of: youtube_music, spotify.")
    })
}

fn optional_provider(params: &Value) -> Result<Option<MusicProvider>, String> {
    optional_str(params, "provider")?
        .map(parse_provider)
        .transpose()
}

fn optional_service_or_provider(params: &Value) -> Result<Option<MusicProvider>, String> {
    let service = optional_str(params, "service")?
        .map(parse_provider)
        .transpose()?;
    let provider = optional_str(params, "provider")?
        .map(parse_provider)
        .transpose()?;
    match (service, provider) {
        (Some(s), Some(p)) if s != p => Err(format!(
            "Conflicting 'service' ('{}') and 'provider' ('{}') parameters.",
            s.id(),
            p.id()
        )),
        (Some(s), _) => Ok(Some(s)),
        (None, Some(p)) => Ok(Some(p)),
        (None, None) => Ok(None),
    }
}

fn is_youtube_playlist_id(playlist_id: &str) -> bool {
    let trimmed = playlist_id.trim();
    trimmed.starts_with("VL")
        || trimmed.starts_with("PL")
        || trimmed.starts_with("FL")
        || trimmed.starts_with("LL")
        || trimmed.starts_with("LM")
        || trimmed.starts_with("UU")
        || trimmed.starts_with("OLAK")
        || trimmed.starts_with("RDCLAK")
        || crate::clipboard_offer::parse_youtube_url(trimmed).is_some()
}

fn infer_playlist_provider(
    playlist_id: &str,
    track_ids: &[String],
    explicit_provider: Option<MusicProvider>,
    default_provider: MusicProvider,
) -> MusicProvider {
    infer_playlist_provider_lazy(playlist_id, track_ids, explicit_provider, || default_provider)
}

fn infer_playlist_provider_lazy(
    playlist_id: &str,
    track_ids: &[String],
    explicit_provider: Option<MusicProvider>,
    default_provider: impl FnOnce() -> MusicProvider,
) -> MusicProvider {
    if let Some(provider) = explicit_provider {
        return provider;
    }
    let trimmed = playlist_id.trim();
    if is_spotify_collection_ref(trimmed) {
        return MusicProvider::Spotify;
    }
    if is_youtube_playlist_id(trimmed) {
        return MusicProvider::YouTubeMusic;
    }
    if crate::spotify::is_valid_spotify_id(trimmed) {
        return MusicProvider::Spotify;
    }
    if track_ids
        .iter()
        .any(|id| is_spotify_collection_ref(id) || extract_spotify_track_id(id).is_some())
    {
        return MusicProvider::Spotify;
    }
    default_provider()
}

fn pooled_provider_label(providers: &[MusicProvider]) -> &'static str {
    if providers.len() > 1 {
        "unified"
    } else {
        providers
            .first()
            .copied()
            .unwrap_or(MusicProvider::YouTubeMusic)
            .id()
    }
}

fn provider_id_list(providers: &[MusicProvider]) -> Vec<&'static str> {
    providers.iter().copied().map(MusicProvider::id).collect()
}

fn default_provider_for_ipc(s: &AppState) -> MusicProvider {
    let home = s.home_providers();
    if home.contains(&s.active_provider) {
        s.active_provider
    } else {
        home.into_iter().next().unwrap_or(MusicProvider::YouTubeMusic)
    }
}

fn resolve_track_provider(
    handle: &AppHandle<AppState>,
    explicit_provider: Option<MusicProvider>,
    video_id: Option<&str>,
) -> Result<MusicProvider, String> {
    if let Some(provider) = explicit_provider {
        return Ok(provider);
    }
    if let Some(vid) = video_id {
        if extract_spotify_track_id(vid).is_some() {
            return Ok(MusicProvider::Spotify);
        }
        let vid_owned = vid.to_string();
        return with_state(handle, false, move |s, _| {
            s.find_provider_for_known_track(&vid_owned)
                .unwrap_or_else(|| default_provider_for_ipc(s))
        });
    }
    with_state(handle, false, |s, _| default_provider_for_ipc(s))
}

struct PooledSearchOutcome {
    ytm: Option<SearchResults>,
    spotify: Option<SearchResults>,
    pooled: SearchResults,
}

fn fetch_search_for(
    handle: &AppHandle<AppState>,
    provider: MusicProvider,
    query: &str,
    filter: SearchFilter,
) -> Result<SearchResults, String> {
    match provider {
        MusicProvider::YouTubeMusic => {
            let auth = resolve_auth(handle)?;
            InnerTubeClient::new(auth).search(query, filter)
        }
        MusicProvider::Spotify => {
            let (_, spotify) = require_spotify_with_epoch(handle)?;
            spotify.search(query, filter)
        }
    }
}

fn search_both_providers(
    handle: &AppHandle<AppState>,
    query: &str,
    filter: SearchFilter,
) -> Result<PooledSearchOutcome, String> {
    let h_ytm = handle.clone();
    let h_sp = handle.clone();
    let (ytm_res, sp_res) = thread::scope(|scope| {
        let ytm_task = scope.spawn(move || {
            fetch_search_for(&h_ytm, MusicProvider::YouTubeMusic, query, filter)
        });
        let sp_task =
            scope.spawn(move || fetch_search_for(&h_sp, MusicProvider::Spotify, query, filter));
        let ytm_res = ytm_task
            .join()
            .unwrap_or_else(|_| Err("YouTube Music search worker panicked.".to_string()));
        let sp_res = sp_task
            .join()
            .unwrap_or_else(|_| Err("Spotify search worker panicked.".to_string()));
        (ytm_res, sp_res)
    });

    let (ytm, spotify) = match (ytm_res, sp_res) {
        (Ok(ytm), Ok(sp)) => (Some(ytm), Some(sp)),
        (Ok(ytm), Err(sp_err)) => {
            eprintln!("IPC: Spotify search failed during unified search: {sp_err}");
            (Some(ytm), None)
        }
        (Err(ytm_err), Ok(sp)) => {
            eprintln!("IPC: YouTube Music search failed during unified search: {ytm_err}");
            (None, Some(sp))
        }
        (Err(ytm_err), Err(sp_err)) => {
            return Err(format!(
                "Search failed across all providers (YouTube Music: {ytm_err}; Spotify: {sp_err})"
            ));
        }
    };

    let pooled = crate::state::pool_search_results(query, filter, ytm.as_ref(), spotify.as_ref())
        .unwrap_or_else(|| SearchResults {
            query: query.to_string(),
            filter,
            ..SearchResults::default()
        });

    Ok(PooledSearchOutcome {
        ytm,
        spotify,
        pooled,
    })
}

fn fetch_home_for(
    handle: &AppHandle<AppState>,
    provider: MusicProvider,
) -> Result<(u64, Vec<HomeShelf>), String> {
    match provider {
        MusicProvider::YouTubeMusic => {
            let (epoch, auth) = resolve_auth_with_epoch(handle)?;
            let fetched = InnerTubeClient::new(auth).fetch_home()?;
            Ok((epoch, fetched))
        }
        MusicProvider::Spotify => {
            let (epoch, spotify) = require_spotify_with_epoch(handle)?;
            let fetched = spotify.fetch_home()?;
            Ok((epoch, fetched))
        }
    }
}

#[derive(Clone, Copy)]
#[allow(dead_code)]
enum LibrarySliceKind {
    LikedSongs,
    Playlists,
    Albums,
    Artists,
    Full,
}

fn fetch_library_for(
    handle: &AppHandle<AppState>,
    provider: MusicProvider,
) -> Result<(u64, LibraryData), String> {
    match provider {
        MusicProvider::YouTubeMusic => {
            let (epoch, auth) = require_auth_with_epoch(handle)?;
            let library = InnerTubeClient::new(Some(auth)).fetch_library()?;
            Ok((epoch, library))
        }
        MusicProvider::Spotify => {
            let (epoch, spotify) = require_spotify_with_epoch(handle)?;
            let library = spotify.fetch_library()?;
            Ok((epoch, library))
        }
    }
}

fn resolve_pooled_library(
    handle: &AppHandle<AppState>,
    refresh: bool,
    kind: LibrarySliceKind,
) -> Result<(Vec<MusicProvider>, LibraryData), String> {
    let providers = with_state(handle, false, |s, _| s.connected_providers())?;
    if providers.is_empty() {
        return Err(
            "Not signed in to YouTube Music or Spotify. Connect an account in the app first."
                .to_string(),
        );
    }

    let want_ytm = providers.contains(&MusicProvider::YouTubeMusic);
    let want_sp = providers.contains(&MusicProvider::Spotify);

    let ((ytm_loaded, cached_ytm), (sp_loaded, cached_sp)) =
        with_state(handle, false, move |s, _| {
            let ytm = want_ytm.then(|| s.cached_library_for(MusicProvider::YouTubeMusic));
            let sp = want_sp.then(|| s.cached_library_for(MusicProvider::Spotify));
            (
                (s.has_loaded_library_for(MusicProvider::YouTubeMusic), ytm),
                (s.has_loaded_library_for(MusicProvider::Spotify), sp),
            )
        })?;

    let is_warm = |loaded: bool, lib: &LibraryData| {
        loaded
            && match kind {
                LibrarySliceKind::LikedSongs => !lib.liked_songs.is_empty(),
                LibrarySliceKind::Playlists => !lib.playlists.is_empty(),
                LibrarySliceKind::Albums => !lib.albums.is_empty(),
                LibrarySliceKind::Artists => !lib.artists.is_empty(),
                LibrarySliceKind::Full => {
                    !lib.liked_songs.is_empty()
                        || !lib.playlists.is_empty()
                        || !lib.albums.is_empty()
                        || !lib.artists.is_empty()
                }
            }
    };
    let warm_ytm = cached_ytm.filter(|lib| !refresh && is_warm(ytm_loaded, lib));
    let warm_sp = cached_sp.filter(|lib| !refresh && is_warm(sp_loaded, lib));

    let need_ytm = want_ytm && warm_ytm.is_none();
    let need_sp = want_sp && warm_sp.is_none();

    let (ytm_fetch, sp_fetch) = match (need_ytm, need_sp) {
        (true, true) => {
            let h_ytm = handle.clone();
            let h_sp = handle.clone();
            thread::scope(|scope| {
                let ytm_task =
                    scope.spawn(move || fetch_library_for(&h_ytm, MusicProvider::YouTubeMusic));
                let sp_task = scope.spawn(move || fetch_library_for(&h_sp, MusicProvider::Spotify));
                let ytm_res = ytm_task
                    .join()
                    .unwrap_or_else(|_| Err("YouTube Music library worker panicked.".to_string()));
                let sp_res = sp_task
                    .join()
                    .unwrap_or_else(|_| Err("Spotify library worker panicked.".to_string()));
                (Some(ytm_res), Some(sp_res))
            })
        }
        (true, false) => (Some(fetch_library_for(handle, MusicProvider::YouTubeMusic)), None),
        (false, true) => (None, Some(fetch_library_for(handle, MusicProvider::Spotify))),
        (false, false) => (None, None),
    };

    let (fetched_ytm, ytm_err) = match ytm_fetch {
        Some(Ok(data)) => (Some(data), None),
        Some(Err(err)) => (None, Some(err)),
        None => (None, None),
    };
    let (fetched_sp, sp_err) = match sp_fetch {
        Some(Ok(data)) => (Some(data), None),
        Some(Err(err)) => (None, Some(err)),
        None => (None, None),
    };

    let ytm_lib = fetched_ytm.as_ref().map(|(_, lib)| lib.clone()).or(warm_ytm);
    let sp_lib = fetched_sp.as_ref().map(|(_, lib)| lib.clone()).or(warm_sp);

    if ytm_lib.is_none() && sp_lib.is_none() {
        return match (ytm_err, sp_err) {
            (Some(e1), Some(e2)) => Err(format!(
                "Failed to load library across all providers (YouTube Music: {e1}; Spotify: {e2})"
            )),
            (Some(e), None) | (None, Some(e)) => Err(e),
            (None, None) => Err("Failed to load library.".to_string()),
        };
    }
    if let Some(err) = ytm_err {
        eprintln!("IPC: YouTube Music library fetch failed during unified library request: {err}");
    }
    if let Some(err) = sp_err {
        eprintln!("IPC: Spotify library fetch failed during unified library request: {err}");
    }

    if fetched_ytm.is_some() || fetched_sp.is_some() {
        with_state(handle, true, move |s, tx| {
            tx.instant();
            if let Some((epoch, lib)) = fetched_ytm {
                s.apply_external_library_for(MusicProvider::YouTubeMusic, epoch, lib);
            }
            if let Some((epoch, lib)) = fetched_sp {
                s.apply_external_library_for(MusicProvider::Spotify, epoch, lib);
            }
        })?;
    }

    let pooled =
        crate::state::pool_library_data(&ytm_lib.unwrap_or_default(), &sp_lib.unwrap_or_default());
    Ok((providers, pooled))
}

fn fetch_history_for(
    handle: &AppHandle<AppState>,
    provider: MusicProvider,
) -> Result<Option<(u64, Vec<HistorySection>)>, String> {
    match provider {
        MusicProvider::YouTubeMusic => {
            let (epoch, auth) = resolve_auth_with_epoch(handle)?;
            if let Some(creds) = auth {
                let cloud_sections = InnerTubeClient::new(Some(creds)).fetch_history()?;
                Ok(Some((epoch, cloud_sections)))
            } else {
                Ok(None)
            }
        }
        MusicProvider::Spotify => {
            let (epoch, spotify) = spotify_client_with_epoch(handle)?;
            if spotify.is_authenticated() {
                let cloud_sections = spotify.fetch_history()?;
                Ok(Some((epoch, cloud_sections)))
            } else {
                Ok(None)
            }
        }
    }
}

fn best_track_from_search(results: SearchResults) -> Option<Track> {
    if let Some(ShelfItem::Track(track)) = results.top_result {
        return Some(track);
    }
    results.songs.into_iter().next()
}

fn resolve_track(
    handle: &AppHandle<AppState>,
    explicit_provider: Option<MusicProvider>,
    video_id: Option<&str>,
    query: Option<&str>,
) -> Result<Track, String> {
    if let Some(vid) = video_id {
        let provider = resolve_track_provider(handle, explicit_provider, Some(vid))?;
        return resolve_track_for(handle, provider, Some(vid), None);
    }

    let Some(query) = query else {
        return Err("Provide either a non-empty 'video_id' or 'query' parameter.".to_string());
    };

    if let Some(provider) = explicit_provider {
        return resolve_track_for(handle, provider, None, Some(query));
    }

    let providers = with_state(handle, false, |s, _| s.search_providers())?;
    if providers.len() <= 1 {
        let provider = providers
            .into_iter()
            .next()
            .unwrap_or(MusicProvider::YouTubeMusic);
        return resolve_track_for(handle, provider, None, Some(query));
    }

    let song_pooled = search_both_providers(handle, query, SearchFilter::Songs)?;
    if let Some(track) = best_track_from_search(song_pooled.pooled) {
        return Ok(track);
    }

    let all_pooled = search_both_providers(handle, query, SearchFilter::All)?;
    if let Some(track) = best_track_from_search(all_pooled.pooled) {
        return Ok(track);
    }

    Err(format!("No matching song found for query: {query}"))
}

fn extract_spotify_track_id(input: &str) -> Option<String> {
    match crate::clipboard_offer::parse_spotify_url(input) {
        Some(crate::clipboard_offer::ClipboardMediaTarget::Track {
            provider: MusicProvider::Spotify,
            video_id,
            ..
        }) => Some(video_id),
        _ => None,
    }
}

fn is_spotify_collection_ref(browse_id: &str) -> bool {
    let trimmed = browse_id.trim();
    if trimmed
        .get(..8)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("spotify:"))
    {
        return true;
    }
    if let Ok(url) = url::Url::parse(trimmed)
        && url.host_str().is_some_and(|h| {
            h.eq_ignore_ascii_case("open.spotify.com") || h.eq_ignore_ascii_case("play.spotify.com")
        })
    {
        return true;
    }
    false
}

fn not_signed_in_error(provider: MusicProvider) -> String {
    format!(
        "Not signed in to {}. Sign in inside {} first.",
        provider.label(),
        app_env::app_bundle_name()
    )
}

fn spotify_client_with_epoch(
    handle: &AppHandle<AppState>,
) -> Result<(u64, SpotifyClient), String> {
    with_state(handle, false, |s, _| {
        (s.spotify_auth_epoch(), s.spotify_client())
    })
}

fn require_spotify_with_epoch(
    handle: &AppHandle<AppState>,
) -> Result<(u64, SpotifyClient), String> {
    let (epoch, is_auth, client) = with_state(handle, false, |s, _| {
        (
            s.spotify_auth_epoch(),
            s.is_provider_authenticated(MusicProvider::Spotify),
            s.spotify_client(),
        )
    })?;
    if !is_auth || !client.is_authenticated() {
        return Err(not_signed_in_error(MusicProvider::Spotify));
    }
    Ok((epoch, client))
}

fn resolve_auth_with_epoch(
    handle: &AppHandle<AppState>,
) -> Result<(u64, Option<AuthCredentials>), String> {
    let (epoch, mut auth) = with_state(handle, false, |s, _| (s.auth_epoch(), s.auth.clone()))?;
    if let Some(ref mut creds) = auth
        && creds.auth_user.is_none()
    {
        let client = InnerTubeClient::new(Some(creds.clone()));
        if let Some(resolved_user) = client.resolve_auth_user() {
            creds.auth_user = Some(resolved_user.clone());
            let _ = with_state(handle, true, move |s, _| {
                s.update_resolved_auth_user(epoch, resolved_user);
            });
        }
    }
    Ok((epoch, auth))
}

fn resolve_auth(handle: &AppHandle<AppState>) -> Result<Option<AuthCredentials>, String> {
    Ok(resolve_auth_with_epoch(handle)?.1)
}

fn require_auth_with_epoch(handle: &AppHandle<AppState>) -> Result<(u64, AuthCredentials), String> {
    let (epoch, auth) = resolve_auth_with_epoch(handle)?;
    match auth {
        Some(creds) => Ok((epoch, creds)),
        None => Err(not_signed_in_error(MusicProvider::YouTubeMusic)),
    }
}

fn resolve_track_for(
    handle: &AppHandle<AppState>,
    provider: MusicProvider,
    video_id: Option<&str>,
    query: Option<&str>,
) -> Result<Track, String> {
    match provider {
        MusicProvider::YouTubeMusic => {
            if let Some(vid) = video_id {
                let vid_owned = vid.to_string();
                if let Some(track) = with_state(handle, false, move |s, _| {
                    s.find_known_track_for(MusicProvider::YouTubeMusic, &vid_owned)
                })? {
                    return Ok(track);
                }

                let auth = resolve_auth(handle)?;
                if let Ok(tracks) = InnerTubeClient::new(auth).fetch_up_next(vid, None)
                    && let Some(found) = tracks.into_iter().find(|t| t.video_id == vid)
                {
                    return Ok(found);
                }

                return Ok(Track {
                    provider: MusicProvider::YouTubeMusic,
                    video_id: vid.to_string(),
                    title: vid.to_string(),
                    artist: "Unknown Artist".to_string(),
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
            }

            let Some(query) = query else {
                return Err(
                    "Provide either a non-empty 'video_id' or 'query' parameter.".to_string(),
                );
            };

            let auth = resolve_auth(handle)?;
            let client = InnerTubeClient::new(auth);
            let song_results = client.search(query, SearchFilter::Songs)?;
            if let Some(track) = song_results.songs.into_iter().next() {
                return Ok(track);
            }

            let all_results = client.search(query, SearchFilter::All)?;
            if let Some(ShelfItem::Track(track)) = all_results.top_result {
                return Ok(track);
            }
            if let Some(track) = all_results.songs.into_iter().next() {
                return Ok(track);
            }

            Err(format!("No matching song found for query: {query}"))
        }
        MusicProvider::Spotify => {
            let (_, spotify) = require_spotify_with_epoch(handle)?;
            if let Some(vid) = video_id {
                let id = extract_spotify_track_id(vid).unwrap_or_else(|| vid.trim().to_string());
                if id.is_empty() {
                    return Err("Parameter 'video_id' must not be empty.".to_string());
                }

                let id_for_lookup = id.clone();
                if let Some(track) = with_state(handle, false, move |s, _| {
                    s.find_known_track_for(MusicProvider::Spotify, &id_for_lookup)
                })? {
                    return Ok(track);
                }

                if let Ok(track) = spotify.fetch_track_metadata(&id) {
                    return Ok(track);
                }

                return Ok(Track {
                    provider: MusicProvider::Spotify,
                    video_id: id.clone(),
                    title: id,
                    artist: "Unknown Artist".to_string(),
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
            }

            let Some(query) = query else {
                return Err(
                    "Provide either a non-empty 'video_id' or 'query' parameter.".to_string(),
                );
            };

            let song_results = spotify.search(query, SearchFilter::Songs)?;
            if let Some(track) = song_results.songs.into_iter().next() {
                return Ok(track);
            }

            let all_results = spotify.search(query, SearchFilter::All)?;
            if let Some(ShelfItem::Track(track)) = all_results.top_result {
                return Ok(track);
            }
            if let Some(track) = all_results.songs.into_iter().next() {
                return Ok(track);
            }

            Err(format!("No matching song found for query: {query}"))
        }
    }
}

fn effective_snapshot_duration(state: &AppState, snap: &PlaybackSnapshot) -> f64 {
    if snap.duration_secs > 0.0 {
        snap.duration_secs
    } else {
        state.effective_duration()
    }
}

fn track_json(track: &Track) -> Value {
    json!({
        "provider": track.provider.id(),
        "video_id": track.video_id,
        "title": track.title,
        "artist": track.artist,
        "album": track.album,
        "duration": track.display_duration(),
        "duration_secs": track.duration_secs,
        "is_liked": track.is_liked,
    })
}

fn browse_summary_id(summary: &BrowseSummary) -> String {
    if let Some(pid) = summary
        .playlist_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return match summary.provider {
            MusicProvider::YouTubeMusic => crate::innertube::normalize_playlist_id(pid),
            MusicProvider::Spotify => parse_spotify_collection_id(pid, summary.kind).1,
        };
    }
    if summary.kind == BrowseKind::Playlist {
        return match summary.provider {
            MusicProvider::YouTubeMusic => {
                crate::innertube::normalize_playlist_id(&summary.browse_id)
            }
            MusicProvider::Spotify => {
                parse_spotify_collection_id(&summary.browse_id, BrowseKind::Playlist).1
            }
        };
    }
    summary.browse_id.clone()
}

fn parse_track_count_from_subtitle(subtitle: &str) -> Option<u64> {
    let tokens: Vec<&str> = subtitle.split_whitespace().collect();
    for pair in tokens.windows(2) {
        let unit = pair[1]
            .trim_matches(|c: char| !c.is_ascii_alphabetic())
            .to_ascii_lowercase();
        if !matches!(
            unit.as_str(),
            "song" | "songs" | "track" | "tracks" | "video" | "videos"
        ) {
            continue;
        }
        let num_raw = pair[0].trim_matches(|c: char| !c.is_ascii_alphanumeric());
        if num_raw.is_empty()
            || num_raw.starts_with(',')
            || num_raw.ends_with(',')
            || !num_raw.chars().all(|c| c.is_ascii_digit() || c == ',')
            || !num_raw.chars().any(|c| c.is_ascii_digit())
        {
            continue;
        }
        let digits: String = num_raw.chars().filter(|c| c.is_ascii_digit()).collect();
        if let Ok(count) = digits.parse::<u64>() {
            return Some(count);
        }
    }
    None
}

fn browse_summary_json(summary: &BrowseSummary) -> Value {
    json!({
        "id": browse_summary_id(summary),
        "browse_id": summary.browse_id,
        "playlist_id": summary.playlist_id,
        "title": summary.title,
        "subtitle": summary.subtitle,
        "service": summary.provider.id(),
        "provider": summary.provider.id(),
        "kind": browse_kind_str(summary.kind),
        "track_count": parse_track_count_from_subtitle(&summary.subtitle),
    })
}

fn shelf_item_json(item: &ShelfItem) -> Value {
    match item {
        ShelfItem::Track(track) => json!({
            "type": "track",
            "provider": track.provider.id(),
            "video_id": track.video_id,
            "title": track.title,
            "artist": track.artist,
            "album": track.album,
            "duration": track.display_duration(),
            "duration_secs": track.duration_secs,
            "is_liked": track.is_liked,
        }),
        ShelfItem::Browse(summary) => json!({
            "type": "browse",
            "provider": summary.provider.id(),
            "browse_id": summary.browse_id,
            "title": summary.title,
            "subtitle": summary.subtitle,
            "kind": browse_kind_str(summary.kind),
            "playlist_id": summary.playlist_id,
        }),
    }
}

fn search_results_json(
    provider: &str,
    providers: &[&str],
    filter: SearchFilter,
    results: &SearchResults,
) -> Value {
    json!({
        "provider": provider,
        "providers": providers,
        "query": results.query,
        "filter": search_filter_str(filter),
        "top_result": results.top_result.as_ref().map(shelf_item_json),
        "songs": results.songs.iter().map(track_json).collect::<Vec<_>>(),
        "albums": results.albums.iter().map(browse_summary_json).collect::<Vec<_>>(),
        "artists": results.artists.iter().map(browse_summary_json).collect::<Vec<_>>(),
        "playlists": results.playlists.iter().map(browse_summary_json).collect::<Vec<_>>(),
    })
}

fn history_response_json(
    provider: &str,
    providers: &[&str],
    is_authenticated: bool,
    sections: &[HistorySection],
    limit: usize,
) -> Value {
    let total_tracks: usize = sections.iter().map(|sec| sec.tracks.len()).sum();
    let mut remaining = limit;
    let mut returned_tracks = 0usize;
    let mut returned_sections = Vec::new();
    for sec in sections {
        if remaining == 0 {
            break;
        }
        if sec.tracks.is_empty() {
            continue;
        }
        let take = sec.tracks.len().min(remaining);
        let slice = &sec.tracks[..take];
        remaining -= take;
        returned_tracks += take;
        returned_sections.push(json!({
            "title": sec.title,
            "count": slice.len(),
            "tracks": slice.iter().map(track_json).collect::<Vec<_>>(),
        }));
    }

    json!({
        "provider": provider,
        "providers": providers,
        "is_authenticated": is_authenticated,
        "total_tracks": total_tracks,
        "returned_tracks": returned_tracks,
        "section_count": returned_sections.len(),
        "sections": returned_sections,
    })
}

fn session_signal_json(signal: &SessionSignal) -> Value {
    json!({
        "id": signal.id,
        "timestamp_ms": signal.timestamp_ms,
        "kind": signal.kind.as_str(),
        "track": (!signal.track.video_id.is_empty()).then(|| track_json(&signal.track)),
        "played_secs": signal.played_secs,
        "duration_secs": signal.duration_secs,
        "completion_ratio": signal.completion_ratio,
        "reason": signal.reason,
        "queued_by": signal.queued_by.map(|src| src.as_str()),
        "queue_change": signal.queue_change.as_ref().map(|change| json!({
            "source": change.origin,
            "new_len": change.new_len,
            "prev_len": change.prev_len,
            "revision": change.revision,
        })),
    })
}

fn session_signals_summary_json(summary: &SessionSignalsSummary) -> Value {
    json!({
        "liked_count": summary.liked_count,
        "unliked_count": summary.unliked_count,
        "completed_count": summary.completed_count,
        "skipped_early_count": summary.skipped_early_count,
        "skipped_mid_count": summary.skipped_mid_count,
        "replayed_count": summary.replayed_count,
        "queue_removed_count": summary.queue_removed_count,
        "queue_replaced_count": summary.queue_replaced_count,
    })
}

fn session_signals_snapshot_json(snapshot: &SessionSignalsSnapshot) -> Value {
    json!({
        "scope": snapshot.scope.as_str(),
        "cursor": snapshot.cursor,
        "session_started_at_ms": snapshot.session_started_at_ms,
        "returned_count": snapshot.returned_count,
        "truncated": snapshot.truncated,
        "summary": session_signals_summary_json(&snapshot.summary),
        "signals": snapshot.signals.iter().map(session_signal_json).collect::<Vec<_>>(),
    })
}

fn taste_track_score_json(track: &TasteTrackScore) -> Value {
    json!({
        "video_id": track.video_id,
        "provider": track.provider.id(),
        "title": track.title,
        "artist": track.artist,
        "album": track.album,
        "score": track.score,
        "likes": track.likes,
        "completions": track.completions,
        "replays": track.replays,
        "early_skips": track.early_skips,
        "last_seen_ms": track.last_seen_ms,
    })
}

fn taste_artist_score_json(artist: &TasteArtistScore) -> Value {
    json!({
        "artist": artist.artist,
        "score": artist.score,
        "likes": artist.likes,
        "completions": artist.completions,
        "replays": artist.replays,
        "early_skips": artist.early_skips,
        "queue_removals": artist.queue_removals,
        "unique_tracks": artist.unique_tracks,
        "last_seen_ms": artist.last_seen_ms,
    })
}

fn taste_cooldown_track_json(track: &TasteCooldownTrack) -> Value {
    json!({
        "video_id": track.video_id,
        "provider": track.provider.id(),
        "title": track.title,
        "artist": track.artist,
        "last_played_ms": track.last_played_ms,
        "last_kind": track.last_kind.as_str(),
    })
}

fn time_of_day_bucket_json(bucket: &TimeOfDayBucket) -> Value {
    json!({
        "positive_signals": bucket.positive_signals,
        "top_artists": bucket
            .top_artists
            .iter()
            .map(|entry| {
                json!({
                    "artist": entry.artist,
                    "count": entry.count,
                })
            })
            .collect::<Vec<_>>(),
    })
}

fn taste_profile_json(profile: &TasteProfile) -> Value {
    json!({
        "window_days": profile.window_days,
        "cooldown_hours": profile.cooldown_hours,
        "total_signals": profile.total_signals,
        "summary": session_signals_summary_json(&profile.summary),
        "top_tracks": profile
            .top_tracks
            .iter()
            .map(taste_track_score_json)
            .collect::<Vec<_>>(),
        "top_artists": profile
            .top_artists
            .iter()
            .map(taste_artist_score_json)
            .collect::<Vec<_>>(),
        "hard_vetoes": {
            "tracks": profile
                .hard_vetoes
                .tracks
                .iter()
                .map(taste_track_score_json)
                .collect::<Vec<_>>(),
            "artists": profile
                .hard_vetoes
                .artists
                .iter()
                .map(taste_artist_score_json)
                .collect::<Vec<_>>(),
        },
        "recent_cooldown": profile
            .recent_cooldown
            .iter()
            .map(taste_cooldown_track_json)
            .collect::<Vec<_>>(),
        "time_of_day": {
            "morning": time_of_day_bucket_json(&profile.time_of_day.morning),
            "afternoon": time_of_day_bucket_json(&profile.time_of_day.afternoon),
            "evening": time_of_day_bucket_json(&profile.time_of_day.evening),
            "late_night": time_of_day_bucket_json(&profile.time_of_day.late_night),
        },
        "mcp_feedback": {
            "total_signals": profile.mcp_feedback.total_signals,
            "accepted_count": profile.mcp_feedback.accepted_count,
            "rejected_count": profile.mcp_feedback.rejected_count,
            "acceptance_rate": profile.mcp_feedback.acceptance_rate,
        },
    })
}

fn home_shelves_json(provider: &str, providers: &[&str], shelves: &[HomeShelf]) -> Value {
    let items: Vec<Value> = shelves
        .iter()
        .map(|shelf| {
            json!({
                "title": shelf.title,
                "layout": shelf_layout_str(shelf.layout),
                "items": shelf.items.iter().map(shelf_item_json).collect::<Vec<_>>(),
            })
        })
        .collect();
    json!({
        "provider": provider,
        "providers": providers,
        "shelf_count": items.len(),
        "shelves": items,
    })
}

fn playback_json(snap: &PlaybackSnapshot, duration_secs: f64) -> Value {
    json!({
        "provider": snap.provider.id(),
        "status": playback_status_str(snap.status),
        "position_secs": snap.position_secs,
        "duration_secs": duration_secs,
        "volume": snap.volume,
        "is_muted": snap.is_muted,
        "error": snap.error,
        "codec": snap.codec,
        "bitrate_kbps": snap.bitrate_kbps,
    })
}

fn playback_status_str(status: PlaybackStatus) -> &'static str {
    match status {
        PlaybackStatus::Stopped => "stopped",
        PlaybackStatus::Buffering => "buffering",
        PlaybackStatus::Playing => "playing",
        PlaybackStatus::Paused => "paused",
        PlaybackStatus::Ended => "ended",
        PlaybackStatus::Error => "error",
    }
}

fn nav_tab_str(tab: NavTab) -> &'static str {
    match tab {
        NavTab::Home => "home",
        NavTab::Search => "search",
        NavTab::LikedSongs => "liked_songs",
        NavTab::Playlists => "playlists",
        NavTab::Albums => "albums",
        NavTab::Artists => "artists",
        NavTab::History => "history",
        NavTab::Queue => "queue",
        NavTab::Collection => "collection",
    }
}

fn theme_mode_str(mode: ThemeMode) -> &'static str {
    match mode {
        ThemeMode::Dark => "dark",
        ThemeMode::Light => "light",
        ThemeMode::System => "system",
    }
}

fn browse_kind_str(kind: BrowseKind) -> &'static str {
    match kind {
        BrowseKind::Album => "album",
        BrowseKind::Artist => "artist",
        BrowseKind::Playlist => "playlist",
    }
}

fn shelf_layout_str(layout: ShelfLayout) -> &'static str {
    match layout {
        ShelfLayout::TrackList => "track_list",
        ShelfLayout::CardGrid => "card_grid",
    }
}

fn search_filter_str(filter: SearchFilter) -> &'static str {
    match filter {
        SearchFilter::All => "all",
        SearchFilter::Songs => "songs",
        SearchFilter::Albums => "albums",
        SearchFilter::Artists => "artists",
        SearchFilter::Playlists => "playlists",
    }
}

fn parse_browse_kind(raw: &str) -> Result<BrowseKind, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "album" => Ok(BrowseKind::Album),
        "playlist" => Ok(BrowseKind::Playlist),
        "artist" => Ok(BrowseKind::Artist),
        _ => Err(format!(
            "Unknown collection kind '{raw}'. Expected one of: album, playlist, artist."
        )),
    }
}

fn parse_search_filter(raw: &str) -> Result<SearchFilter, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "all" => Ok(SearchFilter::All),
        "songs" => Ok(SearchFilter::Songs),
        "albums" => Ok(SearchFilter::Albums),
        "artists" => Ok(SearchFilter::Artists),
        "playlists" => Ok(SearchFilter::Playlists),
        _ => Err(format!(
            "Unknown search filter '{raw}'. Expected one of: all, songs, albums, artists, playlists."
        )),
    }
}

fn parse_theme_mode(raw: &str) -> Result<ThemeMode, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "dark" => Ok(ThemeMode::Dark),
        "light" => Ok(ThemeMode::Light),
        "system" => Ok(ThemeMode::System),
        _ => Err(format!(
            "Unknown theme mode '{raw}'. Expected one of: dark, light, system."
        )),
    }
}

fn parse_nav_tab(raw: &str) -> Result<NavTab, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "home" => Ok(NavTab::Home),
        "search" => Ok(NavTab::Search),
        "liked_songs" => Ok(NavTab::LikedSongs),
        "playlists" => Ok(NavTab::Playlists),
        "albums" => Ok(NavTab::Albums),
        "artists" => Ok(NavTab::Artists),
        "history" => Ok(NavTab::History),
        "queue" => Ok(NavTab::Queue),
        _ => Err(format!(
            "Unknown tab '{raw}'. Expected one of: home, search, liked_songs, playlists, albums, artists, history, queue."
        )),
    }
}

fn required_str<'a>(params: &'a Value, key: &str) -> Result<&'a str, String> {
    let Some(value) = params.get(key) else {
        return Err(format!("Missing required string parameter '{key}'."));
    };
    let Some(raw) = value.as_str() else {
        return Err(format!("Parameter '{key}' must be a string."));
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(format!("Parameter '{key}' must not be empty."));
    }
    Ok(trimmed)
}

fn optional_str<'a>(params: &'a Value, key: &str) -> Result<Option<&'a str>, String> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(raw)) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                Ok(None)
            } else {
                Ok(Some(trimmed))
            }
        }
        Some(_) => Err(format!("Parameter '{key}' must be a string.")),
    }
}

fn required_bool(params: &Value, key: &str) -> Result<bool, String> {
    let Some(value) = params.get(key) else {
        return Err(format!("Missing required boolean parameter '{key}'."));
    };
    value
        .as_bool()
        .ok_or_else(|| format!("Parameter '{key}' must be a boolean."))
}

fn optional_bool(params: &Value, key: &str, default: bool) -> Result<bool, String> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(Value::Bool(val)) => Ok(*val),
        Some(_) => Err(format!("Parameter '{key}' must be a boolean.")),
    }
}

fn optional_bool_opt(params: &Value, key: &str) -> Result<Option<bool>, String> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(val)) => Ok(Some(*val)),
        Some(_) => Err(format!("Parameter '{key}' must be a boolean.")),
    }
}

fn optional_f64(params: &Value, key: &str) -> Result<Option<f64>, String> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => {
            let Some(num) = value.as_f64() else {
                return Err(format!("Parameter '{key}' must be a number."));
            };
            if !num.is_finite() {
                return Err(format!("Parameter '{key}' must be a finite number."));
            }
            Ok(Some(num))
        }
    }
}

fn optional_eq_bands(params: &Value) -> Result<Option<[f32; EQ_BAND_COUNT]>, String> {
    match params.get("bands") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Array(items)) => {
            if items.len() != EQ_BAND_COUNT {
                return Err(format!(
                    "Parameter 'bands' must contain exactly {EQ_BAND_COUNT} numbers (got {}).",
                    items.len()
                ));
            }
            let mut bands = [0.0f32; EQ_BAND_COUNT];
            for (idx, item) in items.iter().enumerate() {
                let Some(num) = item.as_f64() else {
                    return Err(format!("Parameter 'bands[{idx}]' must be a number."));
                };
                if !num.is_finite() {
                    return Err(format!("Parameter 'bands[{idx}]' must be a finite number."));
                }
                if !(f64::from(EQ_MIN_DB)..=f64::from(EQ_MAX_DB)).contains(&num) {
                    return Err(format!(
                        "Parameter 'bands[{idx}]' ({num}) must be between {EQ_MIN_DB} and {EQ_MAX_DB} dB."
                    ));
                }
                bands[idx] = (num as f32).clamp(EQ_MIN_DB, EQ_MAX_DB);
            }
            Ok(Some(bands))
        }
        Some(_) => Err(format!(
            "Parameter 'bands' must be an array of {EQ_BAND_COUNT} numbers."
        )),
    }
}

fn required_f64(params: &Value, key: &str) -> Result<f64, String> {
    let Some(value) = params.get(key) else {
        return Err(format!("Missing required numeric parameter '{key}'."));
    };
    let Some(num) = value.as_f64() else {
        return Err(format!("Parameter '{key}' must be a number."));
    };
    if !num.is_finite() {
        return Err(format!("Parameter '{key}' must be a finite number."));
    }
    Ok(num)
}

fn parse_usize_value(value: &Value, key: &str) -> Result<usize, String> {
    let Some(n) = value.as_u64() else {
        return Err(format!(
            "Parameter '{key}' must be a non-negative integer."
        ));
    };
    usize::try_from(n).map_err(|_| format!("Parameter '{key}' is out of range."))
}

fn required_usize(params: &Value, key: &str) -> Result<usize, String> {
    let Some(value) = params.get(key) else {
        return Err(format!("Missing required integer parameter '{key}'."));
    };
    parse_usize_value(value, key)
}

fn optional_string_array(params: &Value, key: &str) -> Result<Vec<String>, String> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(items)) => {
            let mut out = Vec::with_capacity(items.len());
            for (idx, item) in items.iter().enumerate() {
                let Some(raw) = item.as_str() else {
                    return Err(format!("Parameter '{key}[{idx}]' must be a string."));
                };
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    return Err(format!("Parameter '{key}[{idx}]' must not be empty."));
                }
                out.push(trimmed.to_string());
            }
            Ok(out)
        }
        Some(_) => Err(format!("Parameter '{key}' must be an array of strings.")),
    }
}

fn required_non_empty_string_array(params: &Value, key: &str) -> Result<Vec<String>, String> {
    if matches!(params.get(key), None | Some(Value::Null)) {
        return Err(format!("Missing required array parameter '{key}'."));
    }
    let values = optional_string_array(params, key)?;
    if values.is_empty() {
        return Err(format!("Parameter '{key}' must contain at least one item."));
    }
    Ok(values)
}

fn optional_usize(params: &Value, key: &str) -> Result<Option<usize>, String> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => parse_usize_value(value, key).map(Some),
    }
}

fn optional_u64(params: &Value, key: &str) -> Result<Option<u64>, String> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_u64()
            .map(Some)
            .ok_or_else(|| format!("Parameter '{key}' must be a non-negative integer.")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session_signals::QueueSource;

    #[test]
    fn provider_and_spotify_ref_parsers() {
        assert_eq!(parse_provider("youtube_music"), Ok(MusicProvider::YouTubeMusic));
        assert_eq!(parse_provider("spotify"), Ok(MusicProvider::Spotify));
        assert_eq!(
            parse_provider("tidal"),
            Err("Unknown provider 'tidal'. Expected one of: youtube_music, spotify.".to_string())
        );

        assert_eq!(
            extract_spotify_track_id("spotify:track:4cOdK2wGLETKBW3PvgPWqT").as_deref(),
            Some("4cOdK2wGLETKBW3PvgPWqT")
        );
        assert_eq!(
            extract_spotify_track_id(
                "https://open.spotify.com/intl-en/track/4cOdK2wGLETKBW3PvgPWqT?si=123"
            )
            .as_deref(),
            Some("4cOdK2wGLETKBW3PvgPWqT")
        );
        assert_eq!(
            extract_spotify_track_id(
                "https://open.spotify.com/embed/track/4cOdK2wGLETKBW3PvgPWqT"
            )
            .as_deref(),
            Some("4cOdK2wGLETKBW3PvgPWqT")
        );
        assert_eq!(
            extract_spotify_track_id(
                "https://open.spotify.com/INTL-DE/embed/track/4cOdK2wGLETKBW3PvgPWqT?utm_source=generator"
            )
            .as_deref(),
            Some("4cOdK2wGLETKBW3PvgPWqT")
        );
        assert_eq!(
            extract_spotify_track_id("open.spotify.com/track/4cOdK2wGLETKBW3PvgPWqT").as_deref(),
            Some("4cOdK2wGLETKBW3PvgPWqT")
        );
        assert_eq!(extract_spotify_track_id("dQw4w9WgXcQ"), None);
        assert_eq!(extract_spotify_track_id("spotify:album:abc"), None);

        assert!(is_spotify_collection_ref("spotify:album:4aawyAB9vmqN3uQ7FjRGTy"));
        assert!(is_spotify_collection_ref("SPOTIFY:playlist:37i9dQZF1DXcBWIGoYBM5M"));
        assert!(is_spotify_collection_ref(
            "https://open.spotify.com/artist/0OdUWJ0sBjDrqHygGUXeCF"
        ));
        assert!(!is_spotify_collection_ref("MPREb_album123"));
        assert!(!is_spotify_collection_ref("🎵"));

        assert_eq!(parse_browse_kind("album"), Ok(BrowseKind::Album));
        assert_eq!(parse_browse_kind("Playlist"), Ok(BrowseKind::Playlist));
        assert_eq!(parse_browse_kind("artist"), Ok(BrowseKind::Artist));
        assert!(parse_browse_kind("podcast").is_err());
    }

    #[test]
    fn json_serializers_include_provider() {
        let track = Track {
            provider: MusicProvider::Spotify,
            video_id: "4cOdK2wGLETKBW3PvgPWqT".to_string(),
            title: "Song".to_string(),
            artist: "Artist".to_string(),
            artist_browse_id: None,
            album: Some("Album".to_string()),
            album_browse_id: None,
            duration_text: Some("3:33".to_string()),
            duration_secs: Some(213.0),
            thumbnail_url: None,
            playlist_id: None,
            set_video_id: None,
            is_liked: true,
        };
        assert_eq!(track_json(&track)["provider"], json!("spotify"));
        assert_eq!(
            shelf_item_json(&ShelfItem::Track(track.clone()))["provider"],
            json!("spotify")
        );

        let summary = BrowseSummary {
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
        assert_eq!(browse_summary_json(&summary)["provider"], json!("spotify"));
        assert_eq!(
            shelf_item_json(&ShelfItem::Browse(summary.clone()))["provider"],
            json!("spotify")
        );

        let home = home_shelves_json(
            "spotify",
            &["spotify"],
            &[HomeShelf {
                title: "Recently played".to_string(),
                layout: ShelfLayout::TrackList,
                items: vec![ShelfItem::Track(track.clone()), ShelfItem::Browse(summary)],
            }],
        );
        assert_eq!(home["provider"], json!("spotify"));
        assert_eq!(home["providers"], json!(["spotify"]));
        assert_eq!(home["shelf_count"], json!(1));

        assert_eq!(pooled_provider_label(&[]), "youtube_music");
        assert_eq!(
            pooled_provider_label(&[MusicProvider::Spotify]),
            "spotify"
        );
        assert_eq!(
            pooled_provider_label(&[MusicProvider::YouTubeMusic, MusicProvider::Spotify]),
            "unified"
        );
        assert_eq!(
            provider_id_list(&[MusicProvider::YouTubeMusic, MusicProvider::Spotify]),
            vec!["youtube_music", "spotify"]
        );

        let picked = best_track_from_search(SearchResults {
            query: "song".to_string(),
            filter: SearchFilter::All,
            top_result: Some(ShelfItem::Track(track.clone())),
            songs: Vec::new(),
            ..SearchResults::default()
        });
        assert_eq!(picked, Some(track));
    }

    #[test]
    fn parse_track_count_from_subtitle_handles_common_formats() {
        assert_eq!(parse_track_count_from_subtitle("12 songs"), Some(12));
        assert_eq!(parse_track_count_from_subtitle("1 song"), Some(1));
        assert_eq!(parse_track_count_from_subtitle("12 tracks"), Some(12));
        assert_eq!(parse_track_count_from_subtitle("0 tracks"), Some(0));
        assert_eq!(
            parse_track_count_from_subtitle("Playlist · 12 songs"),
            Some(12)
        );
        assert_eq!(parse_track_count_from_subtitle("Alex · 24 tracks"), Some(24));
        assert_eq!(
            parse_track_count_from_subtitle("Playlist · 1,234 songs · 4 hr"),
            Some(1234)
        );
        assert_eq!(parse_track_count_from_subtitle("Album · 2024"), None);
        assert_eq!(parse_track_count_from_subtitle("Artist"), None);
        assert_eq!(parse_track_count_from_subtitle(""), None);
    }

    #[test]
    fn infer_playlist_provider_prefers_explicit_then_prefix_then_default() {
        let no_tracks: &[String] = &[];
        assert_eq!(
            infer_playlist_provider(
                "PL123",
                no_tracks,
                Some(MusicProvider::Spotify),
                MusicProvider::YouTubeMusic
            ),
            MusicProvider::Spotify
        );
        assert_eq!(
            infer_playlist_provider(
                "spotify:playlist:37i9dQZF1DXcBWIGoYBM5M",
                no_tracks,
                None,
                MusicProvider::YouTubeMusic
            ),
            MusicProvider::Spotify
        );
        assert_eq!(
            infer_playlist_provider(
                "https://open.spotify.com/playlist/37i9dQZF1DXcBWIGoYBM5M",
                no_tracks,
                None,
                MusicProvider::YouTubeMusic
            ),
            MusicProvider::Spotify
        );
        assert_eq!(
            infer_playlist_provider("VLPLabc123", no_tracks, None, MusicProvider::Spotify),
            MusicProvider::YouTubeMusic
        );
        assert_eq!(
            infer_playlist_provider("PLabc123", no_tracks, None, MusicProvider::Spotify),
            MusicProvider::YouTubeMusic
        );
        assert_eq!(
            infer_playlist_provider("FLabc123", no_tracks, None, MusicProvider::Spotify),
            MusicProvider::YouTubeMusic
        );
        assert_eq!(
            infer_playlist_provider("LL", no_tracks, None, MusicProvider::Spotify),
            MusicProvider::YouTubeMusic
        );
        assert_eq!(
            infer_playlist_provider("LM", no_tracks, None, MusicProvider::Spotify),
            MusicProvider::YouTubeMusic
        );
        assert_eq!(
            infer_playlist_provider("UUabc123", no_tracks, None, MusicProvider::Spotify),
            MusicProvider::YouTubeMusic
        );
        assert_eq!(
            infer_playlist_provider("RDCLAK5uy_test", no_tracks, None, MusicProvider::Spotify),
            MusicProvider::YouTubeMusic
        );
        assert_eq!(
            infer_playlist_provider("OLAK5uy_test", no_tracks, None, MusicProvider::Spotify),
            MusicProvider::YouTubeMusic
        );
        assert_eq!(
            infer_playlist_provider(
                "37i9dQZF1DXcBWIGoYBM5M",
                no_tracks,
                None,
                MusicProvider::Spotify
            ),
            MusicProvider::Spotify
        );
        assert_eq!(
            infer_playlist_provider(
                "37i9dQZF1DXcBWIGoYBM5M",
                no_tracks,
                None,
                MusicProvider::YouTubeMusic
            ),
            MusicProvider::Spotify
        );
        assert_eq!(
            infer_playlist_provider(
                "custom_ambiguous_id",
                &["spotify:track:4cOdK2wGLETKBW3PvgPWqT".to_string()],
                None,
                MusicProvider::YouTubeMusic
            ),
            MusicProvider::Spotify
        );
        assert_eq!(
            infer_playlist_provider(
                "custom_ambiguous_id",
                no_tracks,
                None,
                MusicProvider::YouTubeMusic
            ),
            MusicProvider::YouTubeMusic
        );
    }

    #[test]
    fn normalize_playlist_ids_validates_spotify_playlist_kind_and_format() {
        assert_eq!(
            normalize_playlist_ids(
                MusicProvider::Spotify,
                "spotify:playlist:37i9dQZF1DXcBWIGoYBM5M"
            ),
            Ok((
                "37i9dQZF1DXcBWIGoYBM5M".to_string(),
                "spotify:playlist:37i9dQZF1DXcBWIGoYBM5M".to_string()
            ))
        );
        assert_eq!(
            normalize_playlist_ids(MusicProvider::Spotify, "37i9dQZF1DXcBWIGoYBM5M"),
            Ok((
                "37i9dQZF1DXcBWIGoYBM5M".to_string(),
                "spotify:playlist:37i9dQZF1DXcBWIGoYBM5M".to_string()
            ))
        );
        assert_eq!(
            normalize_playlist_ids(
                MusicProvider::Spotify,
                "spotify:album:4aawyAB9vmqN3uQ7FjRGTy"
            ),
            Err("Invalid Spotify playlist ID.".to_string())
        );
        assert_eq!(
            normalize_playlist_ids(
                MusicProvider::Spotify,
                "https://open.spotify.com/artist/4tZwfgrHOc3mvqYlEYSvVi"
            ),
            Err("Invalid Spotify playlist ID.".to_string())
        );
        assert_eq!(
            normalize_playlist_ids(MusicProvider::Spotify, "not-a-valid-id"),
            Err("Invalid Spotify playlist ID.".to_string())
        );
    }

    #[test]
    fn optional_service_or_provider_accepts_both_keys_and_rejects_conflicts() {
        assert_eq!(optional_service_or_provider(&json!({})), Ok(None));
        assert_eq!(
            optional_service_or_provider(&json!({ "service": "youtube" })),
            Ok(Some(MusicProvider::YouTubeMusic))
        );
        assert_eq!(
            optional_service_or_provider(&json!({ "service": "ytm" })),
            Ok(Some(MusicProvider::YouTubeMusic))
        );
        assert_eq!(
            optional_service_or_provider(&json!({ "provider": "spotify" })),
            Ok(Some(MusicProvider::Spotify))
        );
        assert_eq!(
            optional_service_or_provider(&json!({
                "service": "youtube",
                "provider": "youtube_music"
            })),
            Ok(Some(MusicProvider::YouTubeMusic))
        );
        assert!(
            optional_service_or_provider(&json!({
                "service": "youtube",
                "provider": "spotify"
            }))
            .is_err()
        );
        assert!(optional_service_or_provider(&json!({ "service": "tidal" })).is_err());
    }

    #[test]
    fn required_non_empty_string_array_validates_and_trims() {
        assert_eq!(
            required_non_empty_string_array(
                &json!({ "track_ids": ["  abc ", "def"] }),
                "track_ids"
            ),
            Ok(vec!["abc".to_string(), "def".to_string()])
        );
        assert!(required_non_empty_string_array(&json!({}), "track_ids").is_err());
        assert!(
            required_non_empty_string_array(&json!({ "track_ids": [] }), "track_ids").is_err()
        );
        assert!(
            required_non_empty_string_array(&json!({ "track_ids": ["   "] }), "track_ids").is_err()
        );
        assert!(
            required_non_empty_string_array(&json!({ "track_ids": [42] }), "track_ids").is_err()
        );
        assert!(
            required_non_empty_string_array(&json!({ "track_ids": "abc" }), "track_ids").is_err()
        );
        assert_eq!(
            optional_string_array(&json!({}), "track_ids"),
            Ok(Vec::<String>::new())
        );
    }

    #[test]
    fn browse_summary_json_includes_id_service_and_track_count() {
        let ytm_playlist = BrowseSummary {
            provider: MusicProvider::YouTubeMusic,
            browse_id: "VLPL12345".to_string(),
            title: "Focus Mix".to_string(),
            subtitle: "Playlist · 18 songs".to_string(),
            kind: BrowseKind::Playlist,
            thumbnail_url: None,
            playlist_id: Some("PL12345".to_string()),
            artist_browse_id: None,
            artist_name: None,
        };
        let encoded = browse_summary_json(&ytm_playlist);
        assert_eq!(encoded["id"], json!("PL12345"));
        assert_eq!(encoded["browse_id"], json!("VLPL12345"));
        assert_eq!(encoded["playlist_id"], json!("PL12345"));
        assert_eq!(encoded["service"], json!("youtube_music"));
        assert_eq!(encoded["provider"], json!("youtube_music"));
        assert_eq!(encoded["track_count"], json!(18));

        let spotify_playlist = BrowseSummary {
            provider: MusicProvider::Spotify,
            browse_id: "spotify:playlist:37i9dQZF1DXcBWIGoYBM5M".to_string(),
            title: "Late Night".to_string(),
            subtitle: "Alex · 24 tracks".to_string(),
            kind: BrowseKind::Playlist,
            thumbnail_url: None,
            playlist_id: Some("37i9dQZF1DXcBWIGoYBM5M".to_string()),
            artist_browse_id: None,
            artist_name: None,
        };
        let sp_encoded = browse_summary_json(&spotify_playlist);
        assert_eq!(sp_encoded["id"], json!("37i9dQZF1DXcBWIGoYBM5M"));
        assert_eq!(sp_encoded["service"], json!("spotify"));
        assert_eq!(sp_encoded["provider"], json!("spotify"));
        assert_eq!(sp_encoded["track_count"], json!(24));
    }

    #[test]
    fn resolve_ytm_removal_pairs_consumes_duplicates_and_reports_errors() {
        let mk_track = |video_id: &str, set_video_id: Option<&str>| Track {
            provider: MusicProvider::YouTubeMusic,
            video_id: video_id.to_string(),
            title: "Song".to_string(),
            artist: "Artist".to_string(),
            artist_browse_id: None,
            album: None,
            album_browse_id: None,
            duration_text: None,
            duration_secs: None,
            thumbnail_url: None,
            playlist_id: Some("PL123".to_string()),
            set_video_id: set_video_id.map(str::to_string),
            is_liked: false,
        };

        let tracks = vec![
            mk_track("vidA", Some("set1")),
            mk_track("vidA", Some("set2")),
            mk_track("vidB", Some("set3")),
        ];

        assert_eq!(
            resolve_ytm_removal_pairs(&tracks, &["vidA".to_string()]),
            Ok(vec![("vidA".to_string(), "set1".to_string())])
        );
        assert_eq!(
            resolve_ytm_removal_pairs(&tracks, &["vidA".to_string(), "vidA".to_string()]),
            Ok(vec![
                ("vidA".to_string(), "set1".to_string()),
                ("vidA".to_string(), "set2".to_string()),
            ])
        );
        assert!(resolve_ytm_removal_pairs(&tracks, &["missing".to_string()]).is_err());

        let readonly_tracks = vec![mk_track("vidA", None)];
        let err = resolve_ytm_removal_pairs(&readonly_tracks, &["vidA".to_string()])
            .expect_err("missing set_video_id should fail");
        assert!(err.contains("set_video_id"));
    }

    #[test]
    fn outputs_snapshot_json_reports_active_output_and_selectability() {
        let snap = AudioOutputsSnapshot {
            devices: vec![
                AudioOutputDevice {
                    id: "local:BuiltInSpeakerDevice".to_string(),
                    name: "MacBook Pro Speakers".to_string(),
                    kind: crate::models::AudioOutputKind::BuiltIn,
                    is_active: false,
                    is_default: false,
                    device_uid: Some("BuiltInSpeakerDevice".to_string()),
                },
                AudioOutputDevice {
                    id: "airplay:AirPlay".to_string(),
                    name: "Living Room".to_string(),
                    kind: crate::models::AudioOutputKind::AirPlay,
                    is_active: true,
                    is_default: true,
                    device_uid: Some("AirPlay".to_string()),
                },
            ],
            last_error: None,
        };

        let encoded = outputs_snapshot_json(&snap);
        assert_eq!(encoded["active_output"], json!("Living Room"));
        assert_eq!(encoded["last_error"], Value::Null);
        assert!(encoded.get("sync_offset_ms").is_none());

        let outputs = encoded["outputs"].as_array().expect("outputs array");
        assert_eq!(outputs.len(), 2);
        assert_eq!(outputs[0]["kind"], json!("built_in"));
        assert_eq!(outputs[0]["selectable"], json!(true));
        assert_eq!(outputs[1]["kind"], json!("air_play"));
        assert_eq!(outputs[1]["is_active"], json!(true));
        assert_eq!(outputs[1]["selectable"], json!(false));
        assert!(outputs[1].get("volume").is_none());
    }

    #[test]
    fn parse_set_outputs_params_takes_exactly_one_output() {
        assert!(parse_set_outputs_params(&json!({})).is_err());
        assert!(parse_set_outputs_params(&json!("Speakers")).is_err());
        assert!(parse_set_outputs_params(&json!({ "output": "   " })).is_err());
        assert!(parse_set_outputs_params(&json!({ "outputs": [] })).is_err());
        assert!(parse_set_outputs_params(&json!({ "outputs": [42] })).is_err());
        assert!(parse_set_outputs_params(&json!({ "output": "a", "outputs": ["b"] })).is_err());
        let multi = parse_set_outputs_params(&json!({ "outputs": ["Speakers", "Kitchen"] }))
            .expect_err("multi-select must fail");
        assert!(multi.contains("Control Center"));
        assert!(parse_set_outputs_params(&json!({ "all_home": true })).is_err());
        assert!(parse_set_outputs_params(&json!({ "toggle": "Kitchen" })).is_err());

        assert_eq!(
            parse_set_outputs_params(&json!({ "output": "  AirPods  " })),
            Ok("AirPods".to_string())
        );
        assert_eq!(
            parse_set_outputs_params(&json!({ "outputs": ["local:BuiltInSpeakerDevice"] })),
            Ok("local:BuiltInSpeakerDevice".to_string())
        );
    }

    #[test]
    fn nav_tab_parsers_and_serializers_support_albums_and_artists() {
        assert_eq!(parse_nav_tab("albums"), Ok(NavTab::Albums));
        assert_eq!(parse_nav_tab("Artists"), Ok(NavTab::Artists));
        assert_eq!(nav_tab_str(NavTab::Albums), "albums");
        assert_eq!(nav_tab_str(NavTab::Artists), "artists");
        let err = parse_nav_tab("radio").expect_err("unknown tab should error");
        assert!(err.contains("albums"));
        assert!(err.contains("artists"));
    }

    #[test]
    fn library_json_preserves_full_counts_and_applies_optional_limit() {
        let make_track = |id: &str| Track {
            provider: MusicProvider::YouTubeMusic,
            video_id: id.to_string(),
            title: format!("Song {id}"),
            artist: "Artist".to_string(),
            artist_browse_id: None,
            album: None,
            album_browse_id: None,
            duration_text: None,
            duration_secs: None,
            thumbnail_url: None,
            playlist_id: None,
            set_video_id: None,
            is_liked: true,
        };
        let make_browse = |id: &str, kind: BrowseKind| BrowseSummary {
            provider: MusicProvider::Spotify,
            browse_id: id.to_string(),
            title: format!("Item {id}"),
            subtitle: String::new(),
            kind,
            thumbnail_url: None,
            playlist_id: None,
            artist_browse_id: None,
            artist_name: None,
        };
        let lib = LibraryData {
            liked_songs: vec![make_track("t1"), make_track("t2"), make_track("t3")],
            playlists: vec![
                make_browse("pl1", BrowseKind::Playlist),
                make_browse("pl2", BrowseKind::Playlist),
            ],
            albums: vec![
                make_browse("alb1", BrowseKind::Album),
                make_browse("alb2", BrowseKind::Album),
                make_browse("alb3", BrowseKind::Album),
            ],
            artists: vec![
                make_browse("art1", BrowseKind::Artist),
                make_browse("art2", BrowseKind::Artist),
            ],
        };

        let full = library_json("unified", &["youtube_music", "spotify"], &lib, None);
        assert_eq!(full["provider"], json!("unified"));
        assert_eq!(full["providers"], json!(["youtube_music", "spotify"]));
        assert_eq!(full["counts"]["liked_songs"], json!(3));
        assert_eq!(full["counts"]["playlists"], json!(2));
        assert_eq!(full["counts"]["albums"], json!(3));
        assert_eq!(full["counts"]["artists"], json!(2));
        assert_eq!(full["liked_songs"].as_array().unwrap().len(), 3);
        assert_eq!(full["playlists"].as_array().unwrap().len(), 2);
        assert_eq!(full["albums"].as_array().unwrap().len(), 3);
        assert_eq!(full["artists"].as_array().unwrap().len(), 2);

        let limited = library_json("unified", &["youtube_music", "spotify"], &lib, Some(1));
        assert_eq!(limited["counts"]["liked_songs"], json!(3));
        assert_eq!(limited["counts"]["playlists"], json!(2));
        assert_eq!(limited["counts"]["albums"], json!(3));
        assert_eq!(limited["counts"]["artists"], json!(2));
        assert_eq!(limited["liked_songs"].as_array().unwrap().len(), 1);
        assert_eq!(limited["playlists"].as_array().unwrap().len(), 1);
        assert_eq!(limited["albums"].as_array().unwrap().len(), 1);
        assert_eq!(limited["artists"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn parse_session_signals_params_validates_defaults_bounds_and_kinds() {
        let defaults = SessionSignalsQueryParams {
            scope: SessionSignalsScope::Session,
            since_id: None,
            since_ms: None,
            limit: DEFAULT_SESSION_SIGNALS_LIMIT,
            kinds: Vec::new(),
        };
        assert_eq!(defaults.limit, 50);
        assert_eq!(parse_session_signals_params(&json!({})), Ok(defaults));
        assert_eq!(
            parse_session_signals_params(&Value::Null),
            Ok(SessionSignalsQueryParams {
                scope: SessionSignalsScope::Session,
                since_id: None,
                since_ms: None,
                limit: DEFAULT_SESSION_SIGNALS_LIMIT,
                kinds: Vec::new(),
            })
        );
        assert_eq!(
            parse_session_signals_params(&json!({
                "scope": null,
                "since_id": null,
                "since_ms": null,
                "limit": null,
                "kinds": null,
            })),
            Ok(SessionSignalsQueryParams {
                scope: SessionSignalsScope::Session,
                since_id: None,
                since_ms: None,
                limit: DEFAULT_SESSION_SIGNALS_LIMIT,
                kinds: Vec::new(),
            })
        );
        assert_eq!(
            parse_session_signals_params(&json!({
                "kinds": [],
            })),
            Ok(SessionSignalsQueryParams {
                scope: SessionSignalsScope::Session,
                since_id: None,
                since_ms: None,
                limit: DEFAULT_SESSION_SIGNALS_LIMIT,
                kinds: Vec::new(),
            })
        );

        assert_eq!(
            parse_session_signals_params(&json!({
                "scope": "all",
                "since_id": 0,
                "since_ms": 1_700_000_000_000u64,
                "limit": 15,
                "kinds": ["liked", "SKIPPED_EARLY", " queue_removed "]
            })),
            Ok(SessionSignalsQueryParams {
                scope: SessionSignalsScope::All,
                since_id: Some(0),
                since_ms: Some(1_700_000_000_000),
                limit: 15,
                kinds: vec![
                    SessionSignalKind::Liked,
                    SessionSignalKind::SkippedEarly,
                    SessionSignalKind::QueueRemoved,
                ],
            })
        );

        assert_eq!(
            parse_session_signals_params(&json!({
                "scope": " SESSION ",
                "since_id": 42,
                "since_ms": 0,
                "limit": MAX_SESSION_SIGNALS + 500,
                "kinds": ["completed", "skipped_mid", "replayed", "unliked"]
            })),
            Ok(SessionSignalsQueryParams {
                scope: SessionSignalsScope::Session,
                since_id: Some(42),
                since_ms: Some(0),
                limit: MAX_SESSION_SIGNALS,
                kinds: vec![
                    SessionSignalKind::Completed,
                    SessionSignalKind::SkippedMid,
                    SessionSignalKind::Replayed,
                    SessionSignalKind::Unliked,
                ],
            })
        );

        assert!(parse_session_signals_params(&json!({ "scope": "lifetime" })).is_err());
        assert!(parse_session_signals_params(&json!({ "scope": "" })).is_err());
        assert!(parse_session_signals_params(&json!({ "scope": 123 })).is_err());
        assert!(parse_session_signals_params(&json!({ "scope": true })).is_err());

        assert_eq!(
            parse_session_signals_params(&json!({ "limit": 0 })),
            Err("Parameter 'limit' must be >= 1.".to_string())
        );
        assert!(parse_session_signals_params(&json!({ "limit": -5 })).is_err());
        assert!(parse_session_signals_params(&json!({ "limit": "50" })).is_err());
        assert!(parse_session_signals_params(&json!({ "limit": 10.5 })).is_err());

        assert!(parse_session_signals_params(&json!({ "since_id": -1 })).is_err());
        assert!(parse_session_signals_params(&json!({ "since_id": 1.5 })).is_err());
        assert!(parse_session_signals_params(&json!({ "since_id": "10" })).is_err());

        assert!(parse_session_signals_params(&json!({ "since_ms": -1 })).is_err());
        assert!(parse_session_signals_params(&json!({ "since_ms": 1.5 })).is_err());
        assert!(parse_session_signals_params(&json!({ "since_ms": "1000" })).is_err());

        assert!(parse_session_signals_params(&json!({ "kinds": "liked" })).is_err());
        assert!(parse_session_signals_params(&json!({ "kinds": [""] })).is_err());
        assert!(parse_session_signals_params(&json!({ "kinds": [123] })).is_err());
        assert!(parse_session_signals_params(&json!("invalid")).is_err());

        let unknown_err = parse_session_signals_params(&json!({ "kinds": ["liked", "disliked"] }))
            .expect_err("unknown signal kind should fail");
        assert!(unknown_err.contains("liked"));
        assert!(unknown_err.contains("unliked"));
        assert!(unknown_err.contains("completed"));
        assert!(unknown_err.contains("skipped_early"));
        assert!(unknown_err.contains("skipped_mid"));
        assert!(unknown_err.contains("replayed"));
        assert!(unknown_err.contains("queue_removed"));
    }

    #[test]
    fn session_signals_snapshot_json_serializes_expected_shape() {
        let spotify_track = Track {
            provider: MusicProvider::Spotify,
            video_id: "4cOdK2wGLETKBW3PvgPWqT".to_string(),
            title: "Song One".to_string(),
            artist: "Artist One".to_string(),
            artist_browse_id: None,
            album: Some("Album One".to_string()),
            album_browse_id: None,
            duration_text: Some("3:33".to_string()),
            duration_secs: Some(213.0),
            thumbnail_url: None,
            playlist_id: None,
            set_video_id: None,
            is_liked: true,
        };
        let ytm_track = Track {
            provider: MusicProvider::YouTubeMusic,
            video_id: "dQw4w9WgXcQ".to_string(),
            title: "Song Two".to_string(),
            artist: "Artist Two".to_string(),
            artist_browse_id: None,
            album: None,
            album_browse_id: None,
            duration_text: None,
            duration_secs: Some(180.0),
            thumbnail_url: None,
            playlist_id: None,
            set_video_id: None,
            is_liked: false,
        };

        let snapshot = SessionSignalsSnapshot {
            scope: SessionSignalsScope::All,
            cursor: 12,
            session_started_at_ms: 1_700_000_000_000,
            returned_count: 2,
            truncated: true,
            summary: SessionSignalsSummary {
                liked_count: 3,
                unliked_count: 1,
                completed_count: 4,
                skipped_early_count: 2,
                skipped_mid_count: 1,
                replayed_count: 1,
                queue_removed_count: 2,
                queue_replaced_count: 0,
            },
            signals: vec![
                SessionSignal {
                    id: 11,
                    timestamp_ms: 1_700_000_010_000,
                    kind: SessionSignalKind::SkippedEarly,
                    track: spotify_track,
                    played_secs: Some(18.5),
                    duration_secs: Some(213.0),
                    completion_ratio: Some(0.0869),
                    reason: Some("next_track".to_string()),
                    queued_by: Some(QueueSource::Mcp),
                    queue_change: None,
                },
                SessionSignal {
                    id: 12,
                    timestamp_ms: 1_700_000_020_000,
                    kind: SessionSignalKind::Liked,
                    track: ytm_track,
                    played_secs: None,
                    duration_secs: None,
                    completion_ratio: None,
                    reason: None,
                    queued_by: None,
                    queue_change: None,
                },
            ],
        };

        let encoded = session_signals_snapshot_json(&snapshot);
        let root = encoded.as_object().expect("snapshot root object");
        assert_eq!(root.len(), 7);
        assert!(encoded["signals"][0]["queue_change"].is_null());
        assert_eq!(encoded["scope"], json!("all"));
        assert_eq!(encoded["cursor"], json!(12));
        assert_eq!(encoded["session_started_at_ms"], json!(1_700_000_000_000u64));
        assert_eq!(encoded["returned_count"], json!(2));
        assert_eq!(encoded["truncated"], json!(true));

        let summary = encoded["summary"].as_object().expect("summary object");
        assert_eq!(summary.len(), 8);
        assert_eq!(encoded["summary"]["queue_replaced_count"], json!(0));
        assert_eq!(encoded["summary"]["liked_count"], json!(3));
        assert_eq!(encoded["summary"]["unliked_count"], json!(1));
        assert_eq!(encoded["summary"]["completed_count"], json!(4));
        assert_eq!(encoded["summary"]["skipped_early_count"], json!(2));
        assert_eq!(encoded["summary"]["skipped_mid_count"], json!(1));
        assert_eq!(encoded["summary"]["replayed_count"], json!(1));
        assert_eq!(encoded["summary"]["queue_removed_count"], json!(2));

        let signals = encoded["signals"].as_array().expect("signals array");
        assert_eq!(signals.len(), 2);

        let first = signals[0].as_object().expect("first signal object");
        assert_eq!(first.len(), 10);
        assert_eq!(signals[0]["id"], json!(11));
        assert_eq!(signals[0]["timestamp_ms"], json!(1_700_000_010_000u64));
        assert_eq!(signals[0]["kind"], json!("skipped_early"));
        assert_eq!(signals[0]["played_secs"], json!(18.5));
        assert_eq!(signals[0]["duration_secs"], json!(213.0));
        assert_eq!(signals[0]["completion_ratio"], json!(0.0869));
        assert_eq!(signals[0]["reason"], json!("next_track"));
        assert_eq!(signals[0]["queued_by"], json!("mcp"));
        assert_eq!(signals[0]["track"]["provider"], json!("spotify"));
        assert_eq!(signals[0]["track"]["video_id"], json!("4cOdK2wGLETKBW3PvgPWqT"));
        assert_eq!(signals[0]["track"]["title"], json!("Song One"));
        assert_eq!(signals[0]["track"]["artist"], json!("Artist One"));
        assert_eq!(signals[0]["track"]["album"], json!("Album One"));
        assert_eq!(signals[0]["track"]["duration"], json!("3:33"));
        assert_eq!(signals[0]["track"]["duration_secs"], json!(213.0));
        assert_eq!(signals[0]["track"]["is_liked"], json!(true));

        let second = signals[1].as_object().expect("second signal object");
        assert_eq!(second.len(), 10);
        assert_eq!(signals[1]["id"], json!(12));
        assert_eq!(signals[1]["timestamp_ms"], json!(1_700_000_020_000u64));
        assert_eq!(signals[1]["kind"], json!("liked"));
        assert_eq!(signals[1]["played_secs"], Value::Null);
        assert_eq!(signals[1]["duration_secs"], Value::Null);
        assert_eq!(signals[1]["completion_ratio"], Value::Null);
        assert_eq!(signals[1]["reason"], Value::Null);
        assert_eq!(signals[1]["queued_by"], Value::Null);
        assert_eq!(signals[1]["track"]["provider"], json!("youtube_music"));
        assert_eq!(signals[1]["track"]["video_id"], json!("dQw4w9WgXcQ"));
        assert_eq!(signals[1]["track"]["title"], json!("Song Two"));
        assert_eq!(signals[1]["track"]["artist"], json!("Artist Two"));
        assert_eq!(signals[1]["track"]["album"], Value::Null);
        assert_eq!(signals[1]["track"]["duration"], json!("3:00"));
        assert_eq!(signals[1]["track"]["duration_secs"], json!(180.0));
        assert_eq!(signals[1]["track"]["is_liked"], json!(false));
    }

    #[test]
    fn parse_taste_profile_params_validates_defaults_bounds_and_provider() {
        let defaults = TasteProfileQueryParams {
            days: DEFAULT_TASTE_PROFILE_DAYS,
            cooldown_hours: DEFAULT_TASTE_COOLDOWN_HOURS,
            limit: DEFAULT_TASTE_LIMIT,
            provider: None,
        };
        assert_eq!(defaults.days, 30);
        assert_eq!(defaults.cooldown_hours, 48);
        assert_eq!(defaults.limit, 20);
        assert_eq!(parse_taste_profile_params(&json!({})), Ok(defaults));
        assert_eq!(
            parse_taste_profile_params(&Value::Null),
            Ok(TasteProfileQueryParams {
                days: DEFAULT_TASTE_PROFILE_DAYS,
                cooldown_hours: DEFAULT_TASTE_COOLDOWN_HOURS,
                limit: DEFAULT_TASTE_LIMIT,
                provider: None,
            })
        );
        assert_eq!(
            parse_taste_profile_params(&json!({
                "days": null,
                "cooldown_hours": null,
                "limit": null,
                "provider": null,
            })),
            Ok(TasteProfileQueryParams {
                days: DEFAULT_TASTE_PROFILE_DAYS,
                cooldown_hours: DEFAULT_TASTE_COOLDOWN_HOURS,
                limit: DEFAULT_TASTE_LIMIT,
                provider: None,
            })
        );

        assert_eq!(
            parse_taste_profile_params(&json!({
                "days": 90,
                "cooldown_hours": 12,
                "limit": 15,
                "provider": "spotify",
            })),
            Ok(TasteProfileQueryParams {
                days: 90,
                cooldown_hours: 12,
                limit: 15,
                provider: Some(MusicProvider::Spotify),
            })
        );

        assert_eq!(
            parse_taste_profile_params(&json!({
                "days": MAX_TASTE_PROFILE_DAYS + 500,
                "cooldown_hours": MAX_TASTE_COOLDOWN_HOURS + 500,
                "limit": MAX_TASTE_LIMIT + 500,
                "provider": "youtube_music",
            })),
            Ok(TasteProfileQueryParams {
                days: MAX_TASTE_PROFILE_DAYS,
                cooldown_hours: MAX_TASTE_COOLDOWN_HOURS,
                limit: MAX_TASTE_LIMIT,
                provider: Some(MusicProvider::YouTubeMusic),
            })
        );

        assert_eq!(
            parse_taste_profile_params(&json!({ "days": 0 })),
            Err("Parameter 'days' must be >= 1.".to_string())
        );
        assert!(parse_taste_profile_params(&json!({ "days": -3 })).is_err());
        assert!(parse_taste_profile_params(&json!({ "days": 7.5 })).is_err());
        assert!(parse_taste_profile_params(&json!({ "days": "30" })).is_err());

        assert_eq!(
            parse_taste_profile_params(&json!({ "cooldown_hours": 0 })),
            Err("Parameter 'cooldown_hours' must be >= 1.".to_string())
        );
        assert!(parse_taste_profile_params(&json!({ "cooldown_hours": -1 })).is_err());
        assert!(parse_taste_profile_params(&json!({ "cooldown_hours": 2.5 })).is_err());
        assert!(parse_taste_profile_params(&json!({ "cooldown_hours": "48" })).is_err());

        assert_eq!(
            parse_taste_profile_params(&json!({ "limit": 0 })),
            Err("Parameter 'limit' must be >= 1.".to_string())
        );
        assert!(parse_taste_profile_params(&json!({ "limit": -5 })).is_err());
        assert!(parse_taste_profile_params(&json!({ "limit": 10.5 })).is_err());
        assert!(parse_taste_profile_params(&json!({ "limit": "20" })).is_err());

        assert!(parse_taste_profile_params(&json!({ "provider": "tidal" })).is_err());
        assert!(parse_taste_profile_params(&json!("invalid")).is_err());
    }

    #[test]
    fn taste_profile_json_serializes_expected_shape() {
        use crate::session_signals::{
            TasteHardVetoes, TasteMcpFeedback, TasteTimeOfDay, TimeOfDayArtistCount,
        };

        let profile = TasteProfile {
            window_days: 30,
            cooldown_hours: 48,
            total_signals: 14,
            summary: SessionSignalsSummary {
                liked_count: 4,
                unliked_count: 1,
                completed_count: 5,
                skipped_early_count: 2,
                skipped_mid_count: 1,
                replayed_count: 1,
                queue_removed_count: 0,
                queue_replaced_count: 0,
            },
            top_tracks: vec![TasteTrackScore {
                video_id: "vid1".to_string(),
                provider: MusicProvider::YouTubeMusic,
                title: "Track One".to_string(),
                artist: "Artist One".to_string(),
                album: Some("Album One".to_string()),
                score: 9.5,
                likes: 1,
                completions: 3,
                replays: 1,
                early_skips: 0,
                last_seen_ms: 1_700_000_100_000,
            }],
            top_artists: vec![TasteArtistScore {
                artist: "Artist One".to_string(),
                score: 12.0,
                likes: 2,
                completions: 4,
                replays: 1,
                early_skips: 0,
                queue_removals: 0,
                unique_tracks: 2,
                last_seen_ms: 1_700_000_100_000,
            }],
            hard_vetoes: TasteHardVetoes {
                tracks: vec![TasteTrackScore {
                    video_id: "4cOdK2wGLETKBW3PvgPWqT".to_string(),
                    provider: MusicProvider::Spotify,
                    title: "Skipped Track".to_string(),
                    artist: "Skipped Artist".to_string(),
                    album: None,
                    score: -6.0,
                    likes: 0,
                    completions: 0,
                    replays: 0,
                    early_skips: 2,
                    last_seen_ms: 1_700_000_050_000,
                }],
                artists: vec![TasteArtistScore {
                    artist: "Skipped Artist".to_string(),
                    score: -8.0,
                    likes: 0,
                    completions: 0,
                    replays: 0,
                    early_skips: 2,
                    queue_removals: 1,
                    unique_tracks: 1,
                    last_seen_ms: 1_700_000_050_000,
                }],
            },
            recent_cooldown: vec![TasteCooldownTrack {
                video_id: "vid1".to_string(),
                provider: MusicProvider::YouTubeMusic,
                title: "Track One".to_string(),
                artist: "Artist One".to_string(),
                last_played_ms: 1_700_000_100_000,
                last_kind: SessionSignalKind::Completed,
            }],
            time_of_day: TasteTimeOfDay {
                morning: TimeOfDayBucket {
                    positive_signals: 2,
                    top_artists: vec![TimeOfDayArtistCount {
                        artist: "Morning Artist".to_string(),
                        count: 2,
                    }],
                },
                afternoon: TimeOfDayBucket {
                    positive_signals: 0,
                    top_artists: Vec::new(),
                },
                evening: TimeOfDayBucket {
                    positive_signals: 5,
                    top_artists: vec![TimeOfDayArtistCount {
                        artist: "Artist One".to_string(),
                        count: 3,
                    }],
                },
                late_night: TimeOfDayBucket {
                    positive_signals: 1,
                    top_artists: Vec::new(),
                },
            },
            mcp_feedback: TasteMcpFeedback {
                total_signals: 5,
                accepted_count: 4,
                rejected_count: 1,
                acceptance_rate: Some(0.8),
            },
        };

        let encoded = taste_profile_json(&profile);
        let root = encoded.as_object().expect("taste profile root");
        assert_eq!(root.len(), 10);
        assert_eq!(encoded["window_days"], json!(30));
        assert_eq!(encoded["cooldown_hours"], json!(48));
        assert_eq!(encoded["total_signals"], json!(14));
        assert_eq!(encoded["summary"]["completed_count"], json!(5));
        assert_eq!(encoded["summary"]["liked_count"], json!(4));

        let top_track = encoded["top_tracks"][0].as_object().expect("top track");
        assert_eq!(top_track.len(), 11);
        assert_eq!(encoded["top_tracks"][0]["video_id"], json!("vid1"));
        assert_eq!(encoded["top_tracks"][0]["provider"], json!("youtube_music"));
        assert_eq!(encoded["top_tracks"][0]["album"], json!("Album One"));
        assert_eq!(encoded["top_tracks"][0]["score"], json!(9.5));

        let top_artist = encoded["top_artists"][0].as_object().expect("top artist");
        assert_eq!(top_artist.len(), 9);
        assert_eq!(encoded["top_artists"][0]["artist"], json!("Artist One"));
        assert_eq!(encoded["top_artists"][0]["unique_tracks"], json!(2));

        assert_eq!(encoded["hard_vetoes"]["tracks"][0]["provider"], json!("spotify"));
        assert_eq!(encoded["hard_vetoes"]["tracks"][0]["album"], Value::Null);
        assert_eq!(encoded["hard_vetoes"]["artists"][0]["queue_removals"], json!(1));

        let cooldown = encoded["recent_cooldown"][0]
            .as_object()
            .expect("cooldown track");
        assert_eq!(cooldown.len(), 6);
        assert_eq!(encoded["recent_cooldown"][0]["last_kind"], json!("completed"));

        assert_eq!(encoded["time_of_day"]["morning"]["positive_signals"], json!(2));
        assert_eq!(
            encoded["time_of_day"]["morning"]["top_artists"][0]["artist"],
            json!("Morning Artist")
        );
        assert_eq!(encoded["time_of_day"]["morning"]["top_artists"][0]["count"], json!(2));
        assert_eq!(encoded["time_of_day"]["afternoon"]["positive_signals"], json!(0));
        assert_eq!(encoded["time_of_day"]["evening"]["positive_signals"], json!(5));
        assert_eq!(encoded["time_of_day"]["late_night"]["positive_signals"], json!(1));

        let mcp_feedback = encoded["mcp_feedback"].as_object().expect("mcp feedback");
        assert_eq!(mcp_feedback.len(), 4);
        assert_eq!(encoded["mcp_feedback"]["total_signals"], json!(5));
        assert_eq!(encoded["mcp_feedback"]["accepted_count"], json!(4));
        assert_eq!(encoded["mcp_feedback"]["rejected_count"], json!(1));
        assert_eq!(encoded["mcp_feedback"]["acceptance_rate"], json!(0.8));
    }

    #[test]
    fn parse_batch_queue_params_validates_bounds_and_defaults() {
        assert!(parse_batch_queue_params(BatchQueueAction::Set, &json!({})).is_err());
        assert!(
            parse_batch_queue_params(BatchQueueAction::Set, &json!({ "tracks": "not-array" }))
                .is_err()
        );
        assert!(
            parse_batch_queue_params(BatchQueueAction::Set, &json!({ "tracks": [] })).is_err()
        );

        let too_many: Vec<Value> = (0..=MAX_BATCH_QUEUE_TRACKS)
            .map(|i| json!({ "video_id": format!("vid{i}") }))
            .collect();
        let err = parse_batch_queue_params(
            BatchQueueAction::AddMany,
            &json!({ "tracks": too_many }),
        )
        .expect_err("over 50 tracks should fail");
        assert!(err.contains("50"));

        let parsed_set = parse_batch_queue_params(
            BatchQueueAction::Set,
            &json!({
                "provider": "spotify",
                "tracks": [
                    { "video_id": "4cOdK2wGLETKBW3PvgPWqT", "title": "Song", "artist": "Artist" }
                ]
            }),
        )
        .expect("valid set params");
        assert!(parsed_set.play_now);
        assert_eq!(parsed_set.start_index, 0);
        assert_eq!(parsed_set.default_provider, Some(MusicProvider::Spotify));
        let first = parsed_set.items[0].as_ref().expect("first spec");
        assert_eq!(first.provider, None);

        let parsed_add = parse_batch_queue_params(
            BatchQueueAction::AddMany,
            &json!({
                "tracks": [{ "query": "test song" }],
                "start_index": 2
            }),
        )
        .expect("valid add_many params");
        assert!(!parsed_add.play_now);
        assert_eq!(parsed_add.start_index, 2);

        let parsed_next = parse_batch_queue_params(
            BatchQueueAction::PlayNextMany,
            &json!({
                "tracks": [{ "query": "test song" }],
                "play_now": true
            }),
        )
        .expect("valid play_next_many params");
        assert!(parsed_next.play_now);
    }

    #[test]
    fn fast_path_track_builds_without_network_for_ytm_and_spotify() {
        let ytm_spec = BatchQueueTrackSpec {
            video_id: Some("dQw4w9WgXcQ".to_string()),
            query: None,
            provider: Some(MusicProvider::YouTubeMusic),
            title: Some("Song YTM".to_string()),
            artist: Some("Artist YTM".to_string()),
            album: Some("Album YTM".to_string()),
            duration: Some("3:33".to_string()),
            duration_secs: Some(213.0),
            thumbnail_url: Some("https://example.invalid/thumb.jpg".to_string()),
            allow_versions: None,
            allow_weak: None,
        };
        let ytm_track = try_build_fast_path_track_with_resolver(&ytm_spec, None, |_| {
            panic!("explicit provider should not invoke fallback resolver")
        })
        .expect("fast path ok")
        .expect("should build track");
        assert_eq!(ytm_track.provider, MusicProvider::YouTubeMusic);
        assert_eq!(ytm_track.video_id, "dQw4w9WgXcQ");
        assert_eq!(ytm_track.title, "Song YTM");
        assert_eq!(ytm_track.artist, "Artist YTM");
        assert_eq!(ytm_track.album.as_deref(), Some("Album YTM"));
        assert_eq!(ytm_track.duration_text.as_deref(), Some("3:33"));
        assert_eq!(ytm_track.duration_secs, Some(213.0));
        assert_eq!(
            ytm_track.thumbnail_url.as_deref(),
            Some("https://example.invalid/thumb.jpg")
        );
        assert!(!ytm_track.is_liked);

        let spotify_uri_spec = BatchQueueTrackSpec {
            video_id: Some("spotify:track:4cOdK2wGLETKBW3PvgPWqT".to_string()),
            query: None,
            provider: None,
            title: Some("Song Spotify".to_string()),
            artist: Some("Artist Spotify".to_string()),
            album: None,
            duration: None,
            duration_secs: None,
            thumbnail_url: None,
            allow_versions: None,
            allow_weak: None,
        };
        let spotify_track = try_build_fast_path_track_with_resolver(
            &spotify_uri_spec,
            Some(MusicProvider::YouTubeMusic),
            |_| panic!("spotify URI should infer provider even with top-level fallback provider"),
        )
        .expect("fast path ok")
        .expect("should build spotify track");
        assert_eq!(spotify_track.provider, MusicProvider::Spotify);
        assert_eq!(spotify_track.video_id, "4cOdK2wGLETKBW3PvgPWqT");

        let fallback_spec = BatchQueueTrackSpec {
            video_id: Some("abc123xyz".to_string()),
            query: None,
            provider: None,
            title: Some("Song Fallback".to_string()),
            artist: Some("Artist Fallback".to_string()),
            album: None,
            duration: None,
            duration_secs: None,
            thumbnail_url: None,
            allow_versions: None,
            allow_weak: None,
        };
        let fallback_track = try_build_fast_path_track_with_resolver(&fallback_spec, None, |vid| {
            assert_eq!(vid, "abc123xyz");
            Ok(MusicProvider::YouTubeMusic)
        })
        .expect("fast path ok")
        .expect("should build via fallback provider");
        assert_eq!(fallback_track.provider, MusicProvider::YouTubeMusic);
        assert_eq!(fallback_track.video_id, "abc123xyz");

        let default_provider_track = try_build_fast_path_track_with_resolver(
            &fallback_spec,
            Some(MusicProvider::Spotify),
            |_| panic!("top-level default_provider should satisfy raw video_id"),
        )
        .expect("fast path ok")
        .expect("should build via default_provider");
        assert_eq!(default_provider_track.provider, MusicProvider::Spotify);
        assert_eq!(default_provider_track.video_id, "abc123xyz");

        let incomplete_spec = BatchQueueTrackSpec {
            video_id: Some("dQw4w9WgXcQ".to_string()),
            query: None,
            provider: Some(MusicProvider::YouTubeMusic),
            title: Some("Only Title".to_string()),
            artist: None,
            album: None,
            duration: None,
            duration_secs: None,
            thumbnail_url: None,
            allow_versions: None,
            allow_weak: None,
        };
        assert_eq!(
            try_build_fast_path_track_with_resolver(&incomplete_spec, None, |_| {
                Ok(MusicProvider::YouTubeMusic)
            }),
            Ok(None)
        );
    }

    #[test]
    fn batch_queue_collects_partial_failures_and_errors_when_all_fail() {
        let parsed = parse_batch_queue_params(
            BatchQueueAction::AddMany,
            &json!({
                "tracks": [
                    { "video_id": "vid_ok", "title": "Good", "artist": "Artist", "provider": "youtube_music" },
                    { "title": "Missing id and query" },
                    42,
                    { "video_id": "vid_bad" }
                ]
            }),
        )
        .expect("structural parse succeeds");

        let default_provider = parsed.default_provider;
        let plan = plan_batch_queue_items(
            parsed.items,
            default_provider,
            false,
            false,
            |_| panic!("no text items"),
            |spec| {
                if let Some(track) = try_build_fast_path_track_with_resolver(
                    spec,
                    default_provider,
                    |_| Ok(MusicProvider::YouTubeMusic),
                )? {
                    return Ok(track);
                }
                Err("No matching song found".to_string())
            },
        );

        assert_eq!(plan.tracks.len(), 1);
        assert_eq!(plan.tracks[0].video_id, "vid_ok");
        assert_eq!(plan.failed.len(), 3);
        assert_eq!(plan.failed[0].index, 1);
        assert_eq!(plan.failed[1].index, 2);
        assert_eq!(plan.failed[2].index, 3);
        assert_eq!(plan.failed[2].input, json!("vid_bad"));

        let all_bad = parse_batch_queue_params(
            BatchQueueAction::Set,
            &json!({
                "tracks": [
                    { "title": "Missing id and query" },
                    { "video_id": "vid_neg", "duration_secs": -5.0 }
                ]
            }),
        )
        .expect("structural parse succeeds");
        let plan = plan_batch_queue_items(
            all_bad.items,
            None,
            false,
            false,
            |_| panic!("no text items"),
            |_| Err("unexpected".to_string()),
        );
        assert!(plan.tracks.is_empty() && plan.unmatched.is_empty());
        assert!(all_failed_error(&plan.failed).contains("2 failed"));
    }

    fn rt(id: &str, title: &str, artist: &str) -> Track {
        Track {
            provider: MusicProvider::YouTubeMusic,
            video_id: id.to_string(),
            title: title.to_string(),
            artist: artist.to_string(),
            artist_browse_id: None,
            album: None,
            album_browse_id: None,
            duration_text: None,
            duration_secs: Some(180.0),
            thumbnail_url: None,
            playlist_id: None,
            set_video_id: None,
            is_liked: false,
        }
    }

    /// Fake resolver: scores a fixed candidate list per request with the
    /// real matcher, no network.
    fn fake_resolve(jobs: &[TextResolveJob]) -> Vec<Result<TrackResolution, String>> {
        let catalog = vec![
            rt("hive", "Hive", "Earl Sweatshirt"),
            rt("norf", "Norf Norf", "Vince Staples"),
            rt("helen", "Lord, You're Holy", "Helen Baylor"),
            rt("hair_live", "Hair (Live)", "Graham Central Station"),
            rt("tms", "TIME MOVING SLOW", "¥$"),
        ];
        jobs.iter()
            .map(|job| {
                if job.request.query.as_deref() == Some("boom") {
                    return Err("network down".to_string());
                }
                let mut ranked = track_match::rank_tracks(
                    &job.request,
                    &catalog,
                    track_match::CandidateSource::Songs,
                );
                let best = (ranked[0].confidence >= MatchConfidence::Weak).then(|| ranked.remove(0));
                ranked.truncate(3);
                Ok(TrackResolution {
                    request: job.request.clone(),
                    confidence: best.as_ref().map(|b| b.confidence).unwrap_or_default(),
                    best,
                    alternatives: ranked,
                    searched: vec![format!("songs: {}", job.request.search_text())],
                    error: None,
                })
            })
            .collect()
    }

    #[test]
    fn batch_queue_parses_text_item_shapes_and_flags() {
        let parsed = parse_batch_queue_params(
            BatchQueueAction::Set,
            &json!({
                "allow_weak": true,
                "allow_versions": true,
                "tracks": [
                    "Vince Staples Norf Norf",
                    { "artist": "Vince Staples", "title": "Norf Norf", "album": "Summertime '06" },
                    { "query": "x", "allow_weak": false, "allow_versions": false },
                    { "artist": "Only Artist" },
                    "   ",
                    { "query": "y", "allow_weak": "yes" }
                ]
            }),
        )
        .unwrap();
        assert!(parsed.allow_weak && parsed.allow_versions);
        let s0 = parsed.items[0].as_ref().unwrap();
        assert_eq!(s0.query.as_deref(), Some("Vince Staples Norf Norf"));
        let s1 = parsed.items[1].as_ref().unwrap();
        let req = spec_text_request(s1, true).unwrap();
        assert_eq!(req.artist.as_deref(), Some("Vince Staples"));
        assert_eq!(req.title.as_deref(), Some("Norf Norf"));
        assert_eq!(req.album.as_deref(), Some("Summertime '06"));
        assert!(req.allow_versions);
        let s2 = parsed.items[2].as_ref().unwrap();
        assert_eq!(s2.allow_weak, Some(false));
        assert!(!spec_text_request(s2, true).unwrap().allow_versions);
        assert!(parsed.items[3].is_err());
        assert!(parsed.items[4].is_err());
        assert!(parsed.items[5].is_err());

        // video_id items stay on the trusted path even with title/artist.
        let vid = parse_batch_queue_track_item(
            0,
            &json!({ "video_id": "abc", "title": "T", "artist": "A" }),
        )
        .unwrap();
        assert!(spec_text_request(&vid, false).is_none());
    }

    #[test]
    fn batch_queue_plan_splits_matched_and_unmatched_in_order() {
        let parsed = parse_batch_queue_params(
            BatchQueueAction::Set,
            &json!({
                "tracks": [
                    { "video_id": "trusted", "title": "T", "artist": "A", "provider": "youtube_music" },
                    { "artist": "Vince Staples", "title": "Norf Norf" },
                    "Holy Other Yr Love",
                    { "artist": "BADBADNOTGOOD", "title": "Time Moves Slow", "allow_weak": true },
                    { "artist": "Graham Central Station", "title": "Hair" },
                    { "artist": "Graham Central Station", "title": "Hair (Live)" },
                    "Vince Staples Norf Norf",
                    { "query": "boom" }
                ]
            }),
        )
        .unwrap();
        let plan = plan_batch_queue_items(
            parsed.items,
            None,
            parsed.allow_versions,
            parsed.allow_weak,
            fake_resolve,
            |spec| {
                try_build_fast_path_track_with_resolver(spec, None, |_| {
                    Ok(MusicProvider::YouTubeMusic)
                })?
                .ok_or_else(|| "no".to_string())
            },
        );
        let ids: Vec<&str> = plan.tracks.iter().map(|t| t.video_id.as_str()).collect();
        assert_eq!(ids, vec!["trusted", "norf", "tms", "hair_live", "norf"]);
        let matched: Vec<(usize, MatchConfidence, bool)> = plan
            .matched
            .iter()
            .map(|m| (m.index, m.confidence, m.weak))
            .collect();
        assert_eq!(
            matched,
            vec![
                (1, MatchConfidence::Exact, false),
                (3, MatchConfidence::Weak, true),
                (5, MatchConfidence::Exact, false),
                (6, MatchConfidence::Exact, false),
            ]
        );
        let unmatched: Vec<(usize, MatchConfidence)> = plan
            .unmatched
            .iter()
            .map(|u| (u.index, u.resolution.confidence))
            .collect();
        // Holy Other: nothing plausible; GCS "Hair": only a live version.
        assert_eq!(
            unmatched,
            vec![(2, MatchConfidence::None), (4, MatchConfidence::Version)]
        );
        assert_eq!(plan.failed.len(), 1);
        assert_eq!(plan.failed[0].index, 7);
        assert_eq!(plan.failed[0].error, "network down");

        let mut response = json!({});
        attach_batch_plan_json(&mut response, &plan);
        assert_eq!(response["matched"][1]["weak"], json!(true));
        assert_eq!(response["matched"][0]["artists"], json!(["Vince Staples"]));
        assert!(response["matched"][0].get("weak").is_none());
        assert_eq!(response["unmatched"][1]["confidence"], json!("version"));
        assert_eq!(response["unmatched"][1]["best"]["video_id"], json!("hair_live"));
        assert!(response["unmatched_note"].is_string());
    }

    #[test]
    fn batch_queue_plan_version_accepted_with_allow_versions() {
        let parsed = parse_batch_queue_params(
            BatchQueueAction::AddMany,
            &json!({
                "allow_versions": true,
                "tracks": [{ "artist": "Graham Central Station", "title": "Hair" }]
            }),
        )
        .unwrap();
        let plan = plan_batch_queue_items(
            parsed.items,
            None,
            parsed.allow_versions,
            parsed.allow_weak,
            fake_resolve,
            |_| Err("unused".to_string()),
        );
        assert_eq!(plan.tracks.len(), 1);
        assert!(plan.unmatched.is_empty());
    }

    #[test]
    fn batch_queue_different_version_is_not_queued_even_if_one_was_named() {
        // Asked for a remix, only a live take exists: 'version', not queued.
        let parsed = parse_batch_queue_params(
            BatchQueueAction::AddMany,
            &json!({ "tracks": [{ "artist": "Graham Central Station", "title": "Hair (Remix)" }] }),
        )
        .unwrap();
        let plan = plan_batch_queue_items(parsed.items, None, false, false, fake_resolve, |_| {
            Err("unused".to_string())
        });
        assert!(plan.tracks.is_empty());
        assert_eq!(plan.unmatched[0].resolution.confidence, MatchConfidence::Version);
    }

    #[test]
    fn batch_queue_artist_plus_query_uses_query_as_title() {
        let spec = parse_batch_queue_track_item(
            0,
            &json!({ "artist": "Vince Staples", "query": "Norf Norf" }),
        )
        .unwrap();
        let req = spec_text_request(&spec, false).unwrap();
        assert_eq!(req.artist.as_deref(), Some("Vince Staples"));
        assert_eq!(req.title.as_deref(), Some("Norf Norf"));
        let (reqs, _) = parse_resolve_tracks_params(&json!({
            "tracks": [{ "artist": "Teebs", "query": "Why Not" }]
        }))
        .unwrap();
        assert_eq!(reqs[0].title.as_deref(), Some("Why Not"));
    }

    #[test]
    fn batch_queue_start_index_is_remapped_onto_queued_tracks() {
        let parsed = parse_batch_queue_params(
            BatchQueueAction::Set,
            &json!({
                "start_index": 3,
                "tracks": [
                    "Holy Other Yr Love",
                    { "artist": "Vince Staples", "title": "Norf Norf" },
                    "Harto Falión evilgiane pray4me",
                    "Holy Other Yr Love",
                    { "artist": "Graham Central Station", "title": "Hair (Live)" },
                    { "artist": "Earl Sweatshirt", "title": "Hive" }
                ]
            }),
        )
        .unwrap();
        let plan = plan_batch_queue_items(parsed.items, None, false, false, fake_resolve, |_| {
            Err("unused".to_string())
        });
        assert_eq!(plan.track_inputs, vec![1, 4, 5]);
        // Input 3 was dropped: start at the next queued item (input 4).
        assert_eq!(plan.remap_start_index(3), 1);
        assert_eq!(plan.remap_start_index(4), 1);
        assert_eq!(plan.remap_start_index(5), 2);
        assert_eq!(plan.remap_start_index(0), 0);
        assert_eq!(plan.remap_start_index(1), 0);
        // Past the last queued item: clamp to the last one.
        assert_eq!(plan.remap_start_index(99), 2);
    }

    #[test]
    fn batch_queue_all_unmatched_reports_no_change() {
        let parsed = parse_batch_queue_params(
            BatchQueueAction::Set,
            &json!({ "tracks": ["Holy Other Yr Love", "Harto Falión evilgiane pray4me"] }),
        )
        .unwrap();
        let plan = plan_batch_queue_items(
            parsed.items,
            None,
            false,
            false,
            fake_resolve,
            |_| Err("unused".to_string()),
        );
        assert!(plan.tracks.is_empty());
        assert_eq!(plan.unmatched.len(), 2);
        let summary = json!({ "revision": 7, "queue_len": 3, "queue_index": 0, "now_playing": null });
        let resp = batch_no_change_response("set", &plan, &summary);
        assert_eq!(resp["queue_unchanged"], json!(true));
        assert_eq!(resp["added_count"], json!(0));
        assert_eq!(resp["revision"], json!(7));
        assert_eq!(resp["unmatched"].as_array().unwrap().len(), 2);
        assert!(resp["note"].as_str().unwrap().contains("not changed"));
    }

    #[test]
    fn resolve_tracks_params_validation() {
        assert!(parse_resolve_tracks_params(&json!({})).is_err());
        assert!(parse_resolve_tracks_params(&json!({ "tracks": [] })).is_err());
        assert!(parse_resolve_tracks_params(&json!({ "tracks": "x" })).is_err());
        let too_many: Vec<Value> = (0..26).map(|i| json!(format!("song {i}"))).collect();
        let err = parse_resolve_tracks_params(&json!({ "tracks": too_many })).unwrap_err();
        assert!(err.contains("maximum of 25"), "{err}");
        assert!(parse_resolve_tracks_params(&json!({ "tracks": [{ "artist": "A" }] })).is_err());
        assert!(parse_resolve_tracks_params(&json!({ "tracks": [7] })).is_err());

        let (reqs, provider) = parse_resolve_tracks_params(&json!({
            "allow_versions": true,
            "provider": "youtube_music",
            "tracks": [
                "Teebs Why Not",
                { "artist": "Teebs", "title": "Why Not", "album": "Ardour" },
                { "query": "Harrison Recently", "allow_versions": false }
            ]
        }))
        .unwrap();
        assert_eq!(provider, Some(MusicProvider::YouTubeMusic));
        assert_eq!(reqs[0].query.as_deref(), Some("Teebs Why Not"));
        assert!(reqs[0].allow_versions);
        assert_eq!(reqs[1].artist.as_deref(), Some("Teebs"));
        assert_eq!(reqs[1].album.as_deref(), Some("Ardour"));
        assert!(!reqs[2].allow_versions);
    }

    #[test]
    fn resolve_tracks_json_shapes() {
        let req = TrackRequest::from_artist_title("Vince Staples", "Norf Norf");
        let res = fake_resolve(&[TextResolveJob { provider: None, request: req }])
            .remove(0)
            .unwrap();
        let v = track_resolution_json(0, &res);
        assert_eq!(v["confidence"], json!("exact"));
        assert_eq!(v["best"]["video_id"], json!("norf"));
        assert_eq!(v["best"]["source"], json!("songs"));
        assert_eq!(v["best"]["confidence"], json!("exact"));
        assert!(v["best"]["reasons"].is_array());
        assert!(v["alternatives"].as_array().unwrap().len() <= 3);
        assert_eq!(v["request"]["artist"], json!("Vince Staples"));
        assert!(v.get("error").is_none());

        let summary = confidence_summary_json([
            MatchConfidence::Exact,
            MatchConfidence::Exact,
            MatchConfidence::Weak,
            MatchConfidence::None,
        ]);
        assert_eq!(summary, json!({ "exact": 2, "version": 0, "weak": 1, "none": 1 }));
    }

    #[test]
    fn get_status_has_no_removed_settings() {
        let mut state = AppState::new_with_theme_overrides(None, None);
        state.is_demo_scene = true;
        let status = status_json(&state);
        assert!(status.get("youtube_backend").is_none());
        assert!(status.get("sync_offset_ms").is_none());
        assert!(status["active_outputs"].is_array());
    }

    fn ipc_test_track(id: &str) -> Track {
        Track {
            provider: MusicProvider::YouTubeMusic,
            video_id: id.to_string(),
            title: format!("Title {id}"),
            artist: "Artist".to_string(),
            artist_browse_id: None,
            album: None,
            album_browse_id: None,
            duration_text: None,
            duration_secs: Some(180.0),
            thumbnail_url: None,
            playlist_id: None,
            set_video_id: None,
            is_liked: false,
        }
    }

    fn ipc_test_state() -> AppState {
        let mut state = AppState::new_with_theme_overrides(None, None);
        state.is_demo_scene = true;
        state.session_signals = crate::session_signals::SessionSignalsLog::in_memory();
        state.active_tab = NavTab::Queue;
        state
    }

    #[test]
    fn queue_write_params_default_and_parse_labels() {
        let defaults = parse_queue_write_params(&json!({ "action": "set" })).unwrap();
        assert_eq!(
            defaults,
            QueueWriteParams {
                expected_revision: None,
                replace_current: false,
                origin: QueueOrigin::Agent(None),
            }
        );
        let full = parse_queue_write_params(&json!({
            "expected_revision": 7,
            "replace_current": true,
            "source_label": "dj",
            "agent": "ignored",
        }))
        .unwrap();
        assert_eq!(full.expected_revision, Some(7));
        assert!(full.replace_current);
        assert_eq!(full.origin.label(), "agent:dj");
        let alias = parse_queue_write_params(&json!({ "agent": "rebuild" })).unwrap();
        assert_eq!(alias.origin.label(), "agent:rebuild");
        assert!(parse_queue_write_params(&json!({ "expected_revision": -1 })).is_err());
        assert!(parse_queue_write_params(&json!({ "expected_revision": "3" })).is_err());
        assert!(parse_queue_write_params(&json!({ "replace_current": "yes" })).is_err());
    }

    #[test]
    fn stale_expected_revision_is_rejected_with_queue_summary() {
        let mut state = ipc_test_state();
        state.play_tracks_from(vec![ipc_test_track("a"), ipc_test_track("b")], 0);
        let current = state.queue_revision();
        assert!(check_expected_revision(&state, None).is_ok());
        assert!(check_expected_revision(&state, Some(current)).is_ok());

        let queue_before: Vec<String> = state.queue.iter().map(|t| t.video_id.clone()).collect();
        let err = check_expected_revision(&state, Some(current - 1)).unwrap_err();
        assert!(err.starts_with(&format!(
            "queue changed since you read it (expected revision {}, now {current})",
            current - 1
        )));
        let summary_start = err.find("Current queue: ").unwrap() + "Current queue: ".len();
        let summary: Value = serde_json::from_str(&err[summary_start..]).unwrap();
        assert_eq!(summary["revision"], json!(current));
        assert_eq!(summary["queue_len"], json!(2));
        assert_eq!(summary["queue_index"], json!(0));
        assert_eq!(summary["now_playing"]["video_id"], json!("a"));
        let queue_after: Vec<String> = state.queue.iter().map(|t| t.video_id.clone()).collect();
        assert_eq!(queue_before, queue_after);
        assert_eq!(state.queue_revision(), current);

        // A user action in between invalidates an agent's read.
        state.enqueue_track(ipc_test_track("c"));
        assert!(check_expected_revision(&state, Some(current)).is_err());
    }

    #[test]
    fn protected_current_track_error_names_the_track() {
        let mut state = ipc_test_state();
        state.play_tracks_from(vec![ipc_test_track("a"), ipc_test_track("b")], 0);
        let err = current_track_protected_error(&state, 0, "remove");
        assert!(err.contains("'Title a' by Artist"));
        assert!(err.contains("replace_current: true"));
        assert!(err.contains("\"revision\""));
    }

}
