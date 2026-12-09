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
use std::time::{Duration, Instant};

use rune::{AppHandle, Tx};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::app_env;
use crate::audio::eq::{
    EQ_BAND_COUNT, EQ_BAND_LABELS, EQ_FREQUENCIES_HZ, EQ_MAX_DB, EQ_MIN_DB, EQ_PREAMP_MAX_DB,
    EQ_PREAMP_MIN_DB, EqPreset, EqSettings,
};
use crate::innertube::InnerTubeClient;
use crate::models::{
    AudioOutputDevice, AudioOutputsSnapshot, AudioQuality, AuthCredentials, BrowseKind,
    BrowseSummary, HistorySection, HomeShelf, LibraryData, MusicProvider, NavTab,
    PlaybackSnapshot, PlaybackStatus, PlaylistPrivacy, SYNC_OFFSET_MAX_MS, SYNC_OFFSET_MIN_MS,
    SearchFilter, SearchResults, ShareTarget, ShelfItem, ShelfLayout, Track,
};
use crate::session_signals::{
    DEFAULT_SESSION_SIGNALS_LIMIT, DEFAULT_TASTE_COOLDOWN_HOURS, DEFAULT_TASTE_LIMIT,
    DEFAULT_TASTE_PROFILE_DAYS, MAX_SESSION_SIGNALS, MAX_TASTE_COOLDOWN_HOURS, MAX_TASTE_LIMIT,
    MAX_TASTE_PROFILE_DAYS, QueueSource, SessionSignal, SessionSignalKind, SessionSignalsScope,
    SessionSignalsSnapshot, SessionSignalsSummary, TasteArtistScore, TasteCooldownTrack,
    TasteProfile, TasteTrackScore, TimeOfDayBucket,
};
use crate::settings::YouTubePlaybackBackend;
use crate::spotify::{SpotifyClient, parse_spotify_collection_id};
use crate::state::AppState;
use crate::theme::{self, ThemeMode};

const IO_TIMEOUT: Duration = Duration::from_secs(30);
const UI_DISPATCH_TIMEOUT: Duration = Duration::from_secs(5);
const OUTPUT_REFRESH_WAIT_TIMEOUT: Duration = Duration::from_millis(3200);
const OUTPUT_REFRESH_POLL_INTERVAL: Duration = Duration::from_millis(75);
const CONNECT_POLL_INTERVAL: Duration = Duration::from_millis(100);
const CONNECT_POLL_ATTEMPTS: usize = 50;
const MAX_LINE_BYTES: u64 = 1024 * 1024;
const MAX_CONCURRENT_CONNECTIONS: usize = 32;
const MAX_BATCH_QUEUE_TRACKS: usize = 50;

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

    stream
        .set_read_timeout(Some(IO_TIMEOUT))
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
        "set_youtube_backend" => handle_set_youtube_backend(handle, params),
        "list_outputs" => handle_list_outputs(handle, params),
        "set_outputs" => handle_set_outputs(handle, params),
        "set_output_volume" => handle_set_output_volume(handle, params),
        "set_sync_offset" => handle_set_sync_offset(handle, params),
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
        "active_tab": nav_tab_str(s.active_tab),
        "theme_id": s.theme_id,
        "theme_name": theme::theme_name(&s.theme_id),
        "theme_mode": theme_mode_str(s.theme_mode),
        "audio_quality": s.audio_quality.id(),
        "youtube_backend": s.youtube_backend.id(),
        "eq": {
            "enabled": s.eq.enabled,
            "preset": s.eq.preset.id(),
        },
        "active_outputs": active_outputs,
        "sync_offset_ms": outputs_snap.sync_offset_ms,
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

fn handle_play_track(handle: &AppHandle<AppState>, params: &Value) -> Result<Value, String> {
    let video_id = optional_str(params, "video_id")?;
    let query = optional_str(params, "query")?;
    let populate_radio = optional_bool(params, "populate_radio", true)?;
    let explicit_provider = optional_provider(params)?;

    let track = resolve_track(handle, explicit_provider, video_id, query)?;
    let track_for_ui = track.clone();
    with_state(handle, true, move |s, tx| {
        tx.instant();
        s.play_track_with_options_and_source(track_for_ui, populate_radio, QueueSource::Mcp);
    })?;

    Ok(json!({
        "now_playing": track_json(&track),
        "populate_radio": populate_radio,
        "status": "buffering",
    }))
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
                    "queued_by": s.queue_sources.get(index).map(|src| src.as_str()),
                })
            })
            .collect();
        json!({
            "queue_index": s.queue_index,
            "queue_len": s.queue.len(),
            "tracks": tracks,
        })
    })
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

    if !raw_item.is_object() {
        return Err(fail(format!(
            "Parameter 'tracks[{index}]' must be a JSON object."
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

    if video_id.is_none() && query.is_none() {
        return Err(fail(
            "Provide either a non-empty 'video_id' or 'query' parameter.".to_string(),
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

fn resolve_batch_queue_items(
    items: Vec<Result<BatchQueueTrackSpec, BatchQueueItemFailure>>,
    mut resolve_spec: impl FnMut(&BatchQueueTrackSpec) -> Result<Track, String>,
) -> Result<(Vec<Track>, Vec<BatchQueueItemFailure>), String> {
    let mut resolved = Vec::with_capacity(items.len());
    let mut failed = Vec::new();

    for (index, item) in items.into_iter().enumerate() {
        match item {
            Ok(spec) => match resolve_spec(&spec) {
                Ok(track) => resolved.push(track),
                Err(error) => {
                    let input = spec
                        .video_id
                        .clone()
                        .or_else(|| spec.query.clone())
                        .map(Value::String)
                        .unwrap_or(Value::Null);
                    failed.push(BatchQueueItemFailure {
                        index,
                        input,
                        error,
                    });
                }
            },
            Err(failure) => failed.push(failure),
        }
    }

    if resolved.is_empty() {
        let summary = failed
            .iter()
            .take(3)
            .map(|f| format!("[{}] {}", f.index, f.error))
            .collect::<Vec<_>>()
            .join("; ");
        return Err(format!(
            "Failed to resolve any tracks ({} failed): {summary}",
            failed.len()
        ));
    }

    Ok((resolved, failed))
}

fn batch_failure_json(failure: &BatchQueueItemFailure) -> Value {
    json!({
        "index": failure.index,
        "input": failure.input,
        "error": failure.error,
    })
}

fn handle_queue_modify_batch(
    handle: &AppHandle<AppState>,
    action: BatchQueueAction,
    params: &Value,
) -> Result<Value, String> {
    let parsed = parse_batch_queue_params(action, params)?;
    let default_provider = parsed.default_provider;
    let (resolved, failed) = resolve_batch_queue_items(parsed.items, |spec| {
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
    })?;

    let play_now = parsed.play_now;
    let start_index = parsed.start_index;
    let action_for_state = parsed.action;
    let (added_count, queue_index, queue_len, now_playing) =
        with_state(handle, true, move |s, tx| {
            tx.instant();
            let added_count = match action_for_state {
                BatchQueueAction::AddMany => {
                    let prev_len = s.queue.len();
                    let count = s.enqueue_tracks_with_source(resolved, QueueSource::Mcp);
                    if play_now && count > 0 {
                        s.play_queue_index(prev_len);
                    }
                    count
                }
                BatchQueueAction::PlayNextMany => {
                    s.play_next_many_with_source(resolved, QueueSource::Mcp, play_now)
                }
                BatchQueueAction::Set => {
                    let count = resolved.len();
                    let clamped_start = start_index.min(count.saturating_sub(1));
                    s.set_queue_with_source(resolved, clamped_start, play_now, QueueSource::Mcp);
                    count
                }
            };
            (
                added_count,
                s.queue_index,
                s.queue.len(),
                s.current_track().map(track_json),
            )
        })?;

    Ok(json!({
        "action": parsed.action.as_str(),
        "added_count": added_count,
        "failed": failed.iter().map(batch_failure_json).collect::<Vec<_>>(),
        "queue_index": queue_index,
        "queue_len": queue_len,
        "now_playing": now_playing,
    }))
}

fn handle_queue_modify(handle: &AppHandle<AppState>, params: &Value) -> Result<Value, String> {
    let raw_action = required_str(params, "action")?;
    match raw_action.to_ascii_lowercase().as_str() {
        "add" => {
            let video_id = optional_str(params, "video_id")?;
            let query = optional_str(params, "query")?;
            let explicit_provider = optional_provider(params)?;
            let track = resolve_track(handle, explicit_provider, video_id, query)?;
            let track_for_ui = track.clone();
            let (index, queue_len) = with_state(handle, true, move |s, tx| {
                tx.instant();
                let index = s.enqueue_track_with_source(track_for_ui, QueueSource::Mcp);
                (index, s.queue.len())
            })?;
            Ok(json!({
                "action": "add",
                "index": index,
                "track": track_json(&track),
                "queue_len": queue_len,
            }))
        }
        "add_many" => handle_queue_modify_batch(handle, BatchQueueAction::AddMany, params),
        "play_next_many" => {
            handle_queue_modify_batch(handle, BatchQueueAction::PlayNextMany, params)
        }
        "set" => handle_queue_modify_batch(handle, BatchQueueAction::Set, params),
        "play_index" => {
            let index = required_usize(params, "index")?;
            with_state(handle, true, move |s, tx| {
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
                }))
            })?
        }
        "remove" => {
            let index = required_usize(params, "index")?;
            with_state(handle, true, move |s, tx| {
                if index >= s.queue.len() {
                    return Err(format!(
                        "Queue index {index} is out of bounds (queue length {}).",
                        s.queue.len()
                    ));
                }
                let removed = track_json(&s.queue[index]);
                tx.instant();
                s.remove_from_queue_with_reason(index, "ipc_removed");
                Ok(json!({
                    "action": "remove",
                    "removed": removed,
                    "queue_index": s.queue_index,
                    "queue_len": s.queue.len(),
                }))
            })?
        }
        "clear" => {
            let include_current = optional_bool(params, "include_current", false)?;
            with_state(handle, true, move |s, tx| {
                tx.instant();
                if include_current {
                    s.clear_entire_queue();
                } else {
                    s.clear_upcoming_queue();
                }
                json!({
                    "action": "clear",
                    "queue_index": s.queue_index,
                    "queue_len": s.queue.len(),
                })
            })
        }
        _ => Err(format!(
            "Unknown queue_modify action '{raw_action}'. Expected one of: add, add_many, play_next_many, set, play_index, remove, clear."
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
    with_state(handle, true, move |s, tx| {
        tx.instant();
        s.apply_external_collection(detail_for_ui, play, track_index);
    })?;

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

fn parse_set_youtube_backend_params(params: &Value) -> Result<YouTubePlaybackBackend, String> {
    let raw = required_str(params, "backend")?;
    let backend = YouTubePlaybackBackend::parse(raw).ok_or_else(|| {
        format!("Unknown YouTube backend '{raw}'. Expected one of: webkit, direct.")
    })?;
    #[cfg(not(target_os = "macos"))]
    if backend == YouTubePlaybackBackend::WebKit {
        return Err("WebKit playback backend is only supported on macOS.".to_string());
    }
    Ok(backend)
}

fn apply_set_youtube_backend(
    s: &mut AppState,
    backend: YouTubePlaybackBackend,
    tx: &mut Tx,
) -> Value {
    s.set_youtube_backend(backend, tx);
    json!({
        "youtube_backend": s.youtube_backend.id(),
        "label": s.youtube_backend.label(),
        "detail": s.youtube_backend.detail_label(),
    })
}

fn handle_set_youtube_backend(
    handle: &AppHandle<AppState>,
    params: &Value,
) -> Result<Value, String> {
    let backend = parse_set_youtube_backend_params(params)?;
    with_state(handle, true, move |s, tx| {
        apply_set_youtube_backend(s, backend, tx)
    })
}

fn audio_output_device_json(dev: &AudioOutputDevice) -> Value {
    json!({
        "id": dev.id,
        "name": dev.name,
        "kind": dev.kind.id(),
        "is_active": dev.is_active,
        "volume": dev.volume,
        "is_default": dev.is_default,
        "is_stereo_pair": dev.is_stereo_pair,
        "requires_home_access": dev.requires_home_access,
        "model": dev.model,
        "host": dev.host,
        "port": dev.port,
        "status_error": dev.status_error,
    })
}

fn outputs_snapshot_json(snap: &AudioOutputsSnapshot) -> Value {
    let outputs: Vec<Value> = snap.devices.iter().map(audio_output_device_json).collect();
    let active_count = snap.devices.iter().filter(|d| d.is_active).count();
    json!({
        "outputs": outputs,
        "active_count": active_count,
        "sync_offset_ms": snap.sync_offset_ms,
        "is_discovering": snap.is_discovering,
        "last_error": snap.last_error,
    })
}

#[derive(Debug, PartialEq, Eq)]
enum SetOutputsRequest {
    Toggle(String),
    Select {
        outputs: Vec<String>,
        all_home: Option<bool>,
    },
}

fn parse_set_outputs_params(params: &Value) -> Result<SetOutputsRequest, String> {
    if !params.is_object() {
        return Err("Parameter payload for 'set_outputs' must be a JSON object.".to_string());
    }

    let outputs = match params.get("outputs") {
        None | Some(Value::Null) => None,
        Some(_) => Some(optional_string_array(params, "outputs")?),
    };
    let all_home = optional_bool_opt(params, "all_home")?;
    let toggle = match params.get("toggle") {
        None | Some(Value::Null) => None,
        Some(Value::String(raw)) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Err("Parameter 'toggle' must not be empty.".to_string());
            }
            Some(trimmed.to_string())
        }
        Some(_) => return Err("Parameter 'toggle' must be a string.".to_string()),
    };

    if outputs.is_none() && all_home.is_none() && toggle.is_none() {
        return Err("Provide at least one of 'outputs', 'all_home', or 'toggle'.".to_string());
    }

    if let Some(target) = toggle {
        if outputs.is_some() || all_home.is_some() {
            return Err(
                "Parameter 'toggle' cannot be combined with 'outputs' or 'all_home'.".to_string(),
            );
        }
        return Ok(SetOutputsRequest::Toggle(target));
    }

    Ok(SetOutputsRequest::Select {
        outputs: outputs.unwrap_or_default(),
        all_home,
    })
}

fn parse_set_output_volume_params(params: &Value) -> Result<(String, f32), String> {
    if !params.is_object() {
        return Err("Parameter payload for 'set_output_volume' must be a JSON object.".to_string());
    }
    let output = required_str(params, "output")?.to_string();
    let volume = required_f64(params, "volume")?;
    if !(0.0..=1.0).contains(&volume) {
        return Err("Parameter 'volume' must be between 0.0 and 1.0.".to_string());
    }
    Ok((output, volume as f32))
}

fn parse_set_sync_offset_params(params: &Value) -> Result<i32, String> {
    if !params.is_object() {
        return Err("Parameter payload for 'set_sync_offset' must be a JSON object.".to_string());
    }
    let Some(value) = params.get("offset_ms") else {
        return Err("Missing required integer parameter 'offset_ms'.".to_string());
    };
    let raw = if let Some(n) = value.as_i64() {
        n
    } else if value.as_u64().is_some() {
        return Err(format!(
            "Parameter 'offset_ms' must be between {SYNC_OFFSET_MIN_MS} and {SYNC_OFFSET_MAX_MS} ms."
        ));
    } else {
        return Err("Parameter 'offset_ms' must be an integer.".to_string());
    };
    if !(i64::from(SYNC_OFFSET_MIN_MS)..=i64::from(SYNC_OFFSET_MAX_MS)).contains(&raw) {
        return Err(format!(
            "Parameter 'offset_ms' ({raw}) must be between {SYNC_OFFSET_MIN_MS} and {SYNC_OFFSET_MAX_MS} ms."
        ));
    }
    Ok(raw as i32)
}

fn handle_list_outputs(handle: &AppHandle<AppState>, params: &Value) -> Result<Value, String> {
    if !params.is_null() && !params.is_object() {
        return Err("Parameter payload for 'list_outputs' must be a JSON object.".to_string());
    }
    let refresh = optional_bool(params, "refresh", false)?;

    let (is_demo, mut snap, should_wait, start_gen, needs_sync) =
        with_state(handle, false, move |s, _| {
            if s.is_demo_scene {
                return (true, s.outputs.clone(), false, 0u64, false);
            }
            let mut start_gen = s.audio.output_scan_generation();
            let has_completed_initial = s.audio.has_completed_initial_output_scan();
            let initial_snap = s.audio.outputs_snapshot();
            let needs_refresh = refresh || !has_completed_initial;
            if needs_refresh && !initial_snap.is_discovering {
                start_gen = s.audio.output_scan_generation();
                s.audio.refresh_outputs();
            }
            let current_gen = s.audio.output_scan_generation();
            let updated = if needs_refresh || current_gen > start_gen {
                s.audio.outputs_snapshot()
            } else {
                initial_snap
            };
            let wait = (needs_refresh || updated.is_discovering) && current_gen <= start_gen;
            let sync = s.outputs != updated;
            (false, updated, wait, start_gen, sync)
        })?;

    if !is_demo && should_wait {
        let started = Instant::now();
        while started.elapsed() < OUTPUT_REFRESH_WAIT_TIMEOUT {
            thread::sleep(OUTPUT_REFRESH_POLL_INTERVAL);
            let (next_snap, current_gen) = with_state(handle, false, |s, _| {
                (s.audio.outputs_snapshot(), s.audio.output_scan_generation())
            })?;
            snap = next_snap;
            if current_gen > start_gen {
                break;
            }
        }
    }

    if !is_demo && (should_wait || needs_sync) {
        let snap_for_ui = snap.clone();
        with_state(handle, true, move |s, _| {
            s.outputs = snap_for_ui;
        })?;
    }

    Ok(outputs_snapshot_json(&snap))
}

fn handle_set_outputs(handle: &AppHandle<AppState>, params: &Value) -> Result<Value, String> {
    let request = parse_set_outputs_params(params)?;
    with_state(handle, true, move |s, tx| {
        tx.instant();
        let snap = match request {
            SetOutputsRequest::Toggle(selector) => s.audio.toggle_output(&selector)?,
            SetOutputsRequest::Select { outputs, all_home } => {
                s.audio.set_outputs(&outputs, all_home)?
            }
        };
        s.outputs = snap.clone();
        Ok(outputs_snapshot_json(&snap))
    })?
}

fn handle_set_output_volume(handle: &AppHandle<AppState>, params: &Value) -> Result<Value, String> {
    let (selector, volume) = parse_set_output_volume_params(params)?;
    with_state(handle, true, move |s, tx| {
        tx.instant();
        let snap = s.audio.set_output_volume(&selector, volume)?;
        s.outputs = snap.clone();
        let mut payload = outputs_snapshot_json(&snap);
        if let Some(obj) = payload.as_object_mut() {
            obj.insert("target".to_string(), json!(selector));
            obj.insert("volume".to_string(), json!(volume));
        }
        Ok(payload)
    })?
}

fn handle_set_sync_offset(handle: &AppHandle<AppState>, params: &Value) -> Result<Value, String> {
    let offset_ms = parse_set_sync_offset_params(params)?;
    with_state(handle, true, move |s, tx| {
        tx.instant();
        s.set_sync_offset_ms(offset_ms, true);
        outputs_snapshot_json(&s.outputs)
    })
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
        "track": track_json(&signal.track),
        "played_secs": signal.played_secs,
        "duration_secs": signal.duration_secs,
        "completion_ratio": signal.completion_ratio,
        "reason": signal.reason,
        "queued_by": signal.queued_by.map(|src| src.as_str()),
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
    fn outputs_snapshot_json_serializes_devices_and_counts() {
        let snap = AudioOutputsSnapshot {
            devices: vec![
                AudioOutputDevice {
                    id: "local:BuiltInSpeakerDevice".to_string(),
                    name: "MacBook Pro Speakers".to_string(),
                    kind: crate::models::AudioOutputKind::BuiltIn,
                    is_active: false,
                    volume: 1.0,
                    is_default: true,
                    is_stereo_pair: false,
                    requires_home_access: false,
                    model: None,
                    host: None,
                    port: None,
                    device_uid: Some("BuiltInSpeakerDevice".to_string()),
                    group_id: None,
                    status_error: None,
                },
                AudioOutputDevice {
                    id: "airplay:AA:BB:CC:DD:EE:FF".to_string(),
                    name: "Living Room".to_string(),
                    kind: crate::models::AudioOutputKind::HomePod,
                    is_active: true,
                    volume: 0.85,
                    is_default: false,
                    is_stereo_pair: true,
                    requires_home_access: true,
                    model: Some("AudioAccessory5,1".to_string()),
                    host: Some("192.0.2.10".to_string()),
                    port: Some(7000),
                    device_uid: None,
                    group_id: Some("group-1".to_string()),
                    status_error: None,
                },
            ],
            sync_offset_ms: -40,
            is_discovering: false,
            last_error: None,
        };

        let encoded = outputs_snapshot_json(&snap);
        assert_eq!(encoded["active_count"], json!(1));
        assert_eq!(encoded["sync_offset_ms"], json!(-40));
        assert_eq!(encoded["is_discovering"], json!(false));
        assert_eq!(encoded["last_error"], Value::Null);

        let outputs = encoded["outputs"].as_array().expect("outputs array");
        assert_eq!(outputs.len(), 2);
        assert_eq!(outputs[0]["kind"], json!("built_in"));
        assert_eq!(outputs[0]["is_default"], json!(true));
        assert_eq!(outputs[0]["is_active"], json!(false));
        assert_eq!(outputs[0]["host"], Value::Null);
        assert_eq!(outputs[0]["port"], Value::Null);

        assert_eq!(outputs[1]["id"], json!("airplay:AA:BB:CC:DD:EE:FF"));
        assert_eq!(outputs[1]["name"], json!("Living Room"));
        assert_eq!(outputs[1]["kind"], json!("home_pod"));
        assert_eq!(outputs[1]["is_active"], json!(true));
        assert!((outputs[1]["volume"].as_f64().unwrap() - 0.85).abs() < 1e-5);
        assert_eq!(outputs[1]["is_stereo_pair"], json!(true));
        assert_eq!(outputs[1]["requires_home_access"], json!(true));
        assert_eq!(outputs[1]["model"], json!("AudioAccessory5,1"));
        assert_eq!(outputs[1]["host"], json!("192.0.2.10"));
        assert_eq!(outputs[1]["port"], json!(7000));
        assert_eq!(outputs[1]["status_error"], Value::Null);
    }

    #[test]
    fn parse_set_outputs_params_validates_inputs() {
        assert!(parse_set_outputs_params(&json!({})).is_err());
        assert!(parse_set_outputs_params(&json!("Living Room")).is_err());
        assert!(parse_set_outputs_params(&json!({ "outputs": "Living Room" })).is_err());
        assert!(parse_set_outputs_params(&json!({ "outputs": [42] })).is_err());
        assert!(parse_set_outputs_params(&json!({ "outputs": ["   "] })).is_err());
        assert!(parse_set_outputs_params(&json!({ "all_home": "yes" })).is_err());
        assert!(parse_set_outputs_params(&json!({ "toggle": 123 })).is_err());
        assert!(parse_set_outputs_params(&json!({ "toggle": "   " })).is_err());
        assert!(
            parse_set_outputs_params(&json!({
                "toggle": "Living Room",
                "all_home": true
            }))
            .is_err()
        );
        assert!(
            parse_set_outputs_params(&json!({
                "toggle": "Living Room",
                "outputs": ["Office"]
            }))
            .is_err()
        );

        assert_eq!(
            parse_set_outputs_params(&json!({
                "outputs": [" Living Room ", "Office", "Kitchen"]
            })),
            Ok(SetOutputsRequest::Select {
                outputs: vec![
                    "Living Room".to_string(),
                    "Office".to_string(),
                    "Kitchen".to_string(),
                ],
                all_home: None,
            })
        );
        assert_eq!(
            parse_set_outputs_params(&json!({ "all_home": true })),
            Ok(SetOutputsRequest::Select {
                outputs: Vec::new(),
                all_home: Some(true),
            })
        );
        assert_eq!(
            parse_set_outputs_params(&json!({
                "outputs": ["MacBook Pro Speakers"],
                "all_home": false
            })),
            Ok(SetOutputsRequest::Select {
                outputs: vec!["MacBook Pro Speakers".to_string()],
                all_home: Some(false),
            })
        );
        assert_eq!(
            parse_set_outputs_params(&json!({ "toggle": "  Living Room  " })),
            Ok(SetOutputsRequest::Toggle("Living Room".to_string()))
        );
    }

    #[test]
    fn parse_set_output_volume_params_validates_target_and_range() {
        assert!(parse_set_output_volume_params(&json!({})).is_err());
        assert!(parse_set_output_volume_params(&json!({ "volume": 0.5 })).is_err());
        assert!(
            parse_set_output_volume_params(&json!({ "output": "   ", "volume": 0.5 })).is_err()
        );
        assert!(parse_set_output_volume_params(&json!({ "output": "Living Room" })).is_err());
        assert!(
            parse_set_output_volume_params(&json!({ "output": "Living Room", "volume": -0.01 }))
                .is_err()
        );
        assert!(
            parse_set_output_volume_params(&json!({ "output": "Living Room", "volume": 1.01 }))
                .is_err()
        );
        assert!(
            parse_set_output_volume_params(&json!({ "output": "Living Room", "volume": "loud" }))
                .is_err()
        );

        let (target, vol) =
            parse_set_output_volume_params(&json!({ "output": " Living Room ", "volume": 0.75 }))
                .expect("valid volume");
        assert_eq!(target, "Living Room");
        assert!((vol - 0.75).abs() < 1e-6);

        let (_, zero) =
            parse_set_output_volume_params(&json!({ "output": "airplay:1", "volume": 0.0 }))
                .expect("min volume");
        assert_eq!(zero, 0.0);

        let (_, full) =
            parse_set_output_volume_params(&json!({ "output": "airplay:1", "volume": 1.0 }))
                .expect("max volume");
        assert_eq!(full, 1.0);
    }

    #[test]
    fn parse_set_sync_offset_params_validates_bounds() {
        assert!(parse_set_sync_offset_params(&json!({})).is_err());
        assert!(parse_set_sync_offset_params(&json!({ "offset_ms": "100" })).is_err());
        assert!(parse_set_sync_offset_params(&json!({ "offset_ms": 12.5 })).is_err());
        assert!(parse_set_sync_offset_params(&json!({ "offset_ms": -501 })).is_err());
        assert!(parse_set_sync_offset_params(&json!({ "offset_ms": 501 })).is_err());

        assert_eq!(
            parse_set_sync_offset_params(&json!({ "offset_ms": SYNC_OFFSET_MIN_MS })),
            Ok(SYNC_OFFSET_MIN_MS)
        );
        assert_eq!(
            parse_set_sync_offset_params(&json!({ "offset_ms": 0 })),
            Ok(0)
        );
        assert_eq!(
            parse_set_sync_offset_params(&json!({ "offset_ms": SYNC_OFFSET_MAX_MS })),
            Ok(SYNC_OFFSET_MAX_MS)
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
                },
            ],
        };

        let encoded = session_signals_snapshot_json(&snapshot);
        let root = encoded.as_object().expect("snapshot root object");
        assert_eq!(root.len(), 7);
        assert_eq!(encoded["scope"], json!("all"));
        assert_eq!(encoded["cursor"], json!(12));
        assert_eq!(encoded["session_started_at_ms"], json!(1_700_000_000_000u64));
        assert_eq!(encoded["returned_count"], json!(2));
        assert_eq!(encoded["truncated"], json!(true));

        let summary = encoded["summary"].as_object().expect("summary object");
        assert_eq!(summary.len(), 7);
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
        assert_eq!(first.len(), 9);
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
        assert_eq!(second.len(), 9);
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
                    "not-an-object",
                    { "query": "will_fail" }
                ]
            }),
        )
        .expect("structural parse succeeds");

        let default_provider = parsed.default_provider;
        let (resolved, failed) = resolve_batch_queue_items(parsed.items, |spec| {
            if let Some(track) = try_build_fast_path_track_with_resolver(
                spec,
                default_provider,
                |_| Ok(MusicProvider::YouTubeMusic),
            )? {
                return Ok(track);
            }
            Err("No matching song found".to_string())
        })
        .expect("partial success should return resolved tracks and failures");

        assert_eq!(resolved.len(), 1);
        assert_eq!(resolved[0].video_id, "vid_ok");
        assert_eq!(failed.len(), 3);
        assert_eq!(failed[0].index, 1);
        assert_eq!(failed[1].index, 2);
        assert_eq!(failed[2].index, 3);
        assert_eq!(failed[2].input, json!("will_fail"));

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
        let err = resolve_batch_queue_items(all_bad.items, |_| {
            Err("unexpected".to_string())
        })
        .expect_err("all-failed batch must return Err");
        assert!(err.contains("2 failed"));
    }

    #[test]
    fn get_status_includes_youtube_backend_and_set_youtube_backend_switches() {
        let mut state = AppState::new_with_theme_overrides(None, None);
        state.is_demo_scene = true;
        state.youtube_backend = YouTubePlaybackBackend::WebKit;

        let initial_status = status_json(&state);
        assert_eq!(initial_status["youtube_backend"], json!("webkit"));

        let mut tx = Tx::default();
        let direct = parse_set_youtube_backend_params(&json!({ "backend": "direct" }))
            .expect("direct backend should parse");
        let direct_resp = apply_set_youtube_backend(&mut state, direct, &mut tx);
        assert_eq!(direct_resp["youtube_backend"], json!("direct"));
        assert_eq!(direct_resp["label"], json!(YouTubePlaybackBackend::Direct.label()));
        assert_eq!(
            direct_resp["detail"],
            json!(YouTubePlaybackBackend::Direct.detail_label())
        );
        assert_eq!(status_json(&state)["youtube_backend"], json!("direct"));

        #[cfg(target_os = "macos")]
        {
            let webkit = parse_set_youtube_backend_params(&json!({ "backend": "webkit" }))
                .expect("webkit backend should parse");
            let webkit_resp = apply_set_youtube_backend(&mut state, webkit, &mut tx);
            assert_eq!(webkit_resp["youtube_backend"], json!("webkit"));
            assert_eq!(webkit_resp["label"], json!(YouTubePlaybackBackend::WebKit.label()));
            assert_eq!(
                webkit_resp["detail"],
                json!(YouTubePlaybackBackend::WebKit.detail_label())
            );
            assert_eq!(status_json(&state)["youtube_backend"], json!("webkit"));
        }
        #[cfg(not(target_os = "macos"))]
        {
            let webkit_err = parse_set_youtube_backend_params(&json!({ "backend": "webkit" }))
                .expect_err("webkit backend should fail on non-macOS");
            assert_eq!(
                webkit_err,
                "WebKit playback backend is only supported on macOS."
            );
        }

        let err = parse_set_youtube_backend_params(&json!({ "backend": "invalid" }))
            .expect_err("unknown backend should fail");
        assert_eq!(
            err,
            "Unknown YouTube backend 'invalid'. Expected one of: webkit, direct."
        );
    }
}
