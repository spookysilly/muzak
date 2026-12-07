use std::collections::VecDeque;
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
#[cfg(unix)]
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::models::AudioQuality;

use super::{ResolvedStream, sanitize_ext};

const YTDLP_TIMEOUT: Duration = Duration::from_secs(45);
const WORKER_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const CANCEL_POLL_INTERVAL: Duration = Duration::from_millis(25);
const SHUTDOWN_GRACE_PERIOD: Duration = Duration::from_millis(300);
const SHUTDOWN_POLL_INTERVAL: Duration = Duration::from_millis(15);
const MAX_IGNORED_LINES: usize = 64;

const WORKER_PY_SCRIPT: &str = r#"import json
import sys

real_stdout = sys.stdout
sys.stdout = sys.stderr

import yt_dlp

DEFAULT_FORMAT = "140/bestaudio[ext=m4a]/bestaudio"
ydl_cache_key = None
ydl = None
fallback_ydl_key = None
fallback_ydl = None

def close_ydl(inst):
    if inst is None:
        return
    try:
        if getattr(inst, "params", None) is not None:
            inst.params["cookiefile"] = None
        if getattr(inst, "cookiejar", None) is not None:
            inst.cookiejar.filename = None
    except Exception:
        pass
    try:
        inst.close()
    except Exception:
        pass

def build_ydl(fmt, cookiefile, auth_user):
    opts = {
        "quiet": True,
        "no_warnings": True,
        "noplaylist": True,
        "skip_download": True,
        "format": fmt,
        "source_address": "0.0.0.0",
        "socket_timeout": 15,
    }
    if cookiefile:
        opts["cookiefile"] = cookiefile
        opts["extractor_args"] = {"youtube": {"player_client": ["web_music", "web", "tv"]}}
        if auth_user is not None and str(auth_user).strip() != "":
            opts["http_headers"] = {"X-Goog-AuthUser": str(auth_user).strip()}
    inst = yt_dlp.YoutubeDL(opts)
    try:
        if getattr(inst, "cookiejar", None) is not None:
            inst.cookiejar.filename = None
    except Exception:
        pass
    return inst

def get_ydl(fmt, cookiefile, auth_user):
    global ydl_cache_key, ydl
    key = (fmt, cookiefile, auth_user)
    if ydl is not None and ydl_cache_key == key:
        return ydl
    close_ydl(ydl)
    ydl = None
    ydl_cache_key = None
    ydl = build_ydl(fmt, cookiefile, auth_user)
    ydl_cache_key = key
    return ydl

def get_fallback_ydl(fmt):
    global fallback_ydl_key, fallback_ydl
    if fallback_ydl is not None and fallback_ydl_key == fmt:
        return fallback_ydl
    close_ydl(fallback_ydl)
    fallback_ydl = None
    fallback_ydl_key = None
    fallback_ydl = build_ydl(fmt, None, None)
    fallback_ydl_key = fmt
    return fallback_ydl

def send(obj):
    real_stdout.write(json.dumps(obj) + "\n")
    real_stdout.flush()

try:
    send({"ready": True})
    while True:
        raw_line = sys.stdin.readline()
        if not raw_line:
            break
        line = raw_line.strip()
        if not line:
            continue
        req_id = None
        try:
            req = json.loads(line)
            req_id = req.get("id")
            vid = str(req.get("video_id", "")).strip()
            if not vid:
                raise ValueError("video_id cannot be empty")
            raw_fmt = req.get("format")
            fmt = str(raw_fmt).strip() if isinstance(raw_fmt, str) else ""
            if not fmt:
                fmt = DEFAULT_FORMAT
            raw_cookiefile = req.get("cookiefile")
            cookiefile = (
                raw_cookiefile.strip()
                if isinstance(raw_cookiefile, str) and raw_cookiefile.strip()
                else None
            )
            raw_auth_user = req.get("auth_user")
            auth_user = (
                str(raw_auth_user).strip()
                if raw_auth_user is not None and str(raw_auth_user).strip() != ""
                else None
            )
            watch_url = f"https://music.youtube.com/watch?v={vid}"
            if cookiefile:
                try:
                    active_ydl = get_ydl(fmt, cookiefile, auth_user)
                    info = active_ydl.extract_info(watch_url, download=False)
                    if not isinstance(info, dict):
                        raise RuntimeError("yt-dlp returned empty metadata")
                except Exception:
                    fb_ydl = get_fallback_ydl(fmt)
                    info = fb_ydl.extract_info(watch_url, download=False)
            else:
                active_ydl = get_ydl(fmt, None, None)
                info = active_ydl.extract_info(watch_url, download=False)
            if not isinstance(info, dict):
                raise RuntimeError("yt-dlp returned empty metadata")
            req_formats = info.get("requested_formats")
            if (
                isinstance(req_formats, list)
                and len(req_formats) > 0
                and isinstance(req_formats[0], dict)
                and req_formats[0].get("url")
            ):
                sel = req_formats[0]
            else:
                sel = info
            payload = {
                "url": sel.get("url") or info.get("url"),
                "format_id": sel.get("format_id") or info.get("format_id"),
                "ext": sel.get("ext") or info.get("ext"),
                "audio_ext": sel.get("audio_ext") or info.get("audio_ext"),
                "acodec": sel.get("acodec") or info.get("acodec"),
                "duration": info.get("duration") if info.get("duration") is not None else sel.get("duration"),
                "filesize": sel.get("filesize") or info.get("filesize"),
                "abr": sel.get("abr") if sel.get("abr") is not None else info.get("abr"),
                "tbr": sel.get("tbr") if sel.get("tbr") is not None else info.get("tbr"),
                "available_at": sel.get("available_at") if sel.get("available_at") is not None else info.get("available_at"),
                "http_headers": sel.get("http_headers") or info.get("http_headers") or {},
            }
            send({"id": req_id, "ok": True, "info": payload})
        except BrokenPipeError:
            break
        except Exception as exc:
            send({"id": req_id, "ok": False, "error": str(exc)})
except BrokenPipeError:
    pass
finally:
    close_ydl(ydl)
    close_ydl(fallback_ydl)
"#;

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct YtdlpAuthConfig {
    pub(crate) cookie: String,
    pub(crate) auth_user: Option<String>,
}

impl std::fmt::Debug for YtdlpAuthConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("YtdlpAuthConfig")
            .field("cookie", &"[redacted]")
            .field("auth_user", &self.auth_user)
            .finish()
    }
}

struct PrivateCookieFile {
    path: PathBuf,
}

impl PrivateCookieFile {
    fn create(cookie_header: &str) -> Result<Self, String> {
        let contents = build_netscape_cookies_txt(cookie_header)?;
        let config_path = crate::auth::config_path();
        let dir = config_path
            .parent()
            .ok_or_else(|| "missing config directory".to_string())?;
        fs::create_dir_all(dir).map_err(|_| "failed to create config directory".to_string())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
                .map_err(|_| "failed to set config directory permissions".to_string())?;
        }

        static COOKIE_FILE_SEQ: AtomicU64 = AtomicU64::new(1);
        let pid = std::process::id();
        let mut created_path = None;
        for _ in 0..8 {
            let seq = COOKIE_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
            let candidate = dir.join(format!(".ytdlp-cookies.{pid}.{seq}.txt"));
            match open_private_cookie_file(&candidate) {
                Ok(mut file) => {
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        if file
                            .set_permissions(fs::Permissions::from_mode(0o600))
                            .is_err()
                        {
                            let _ = fs::remove_file(&candidate);
                            return Err(
                                "failed to set private cookie file permissions".to_string()
                            );
                        }
                    }
                    if file
                        .write_all(contents.as_bytes())
                        .and_then(|()| file.sync_all())
                        .is_err()
                    {
                        let _ = fs::remove_file(&candidate);
                        return Err("failed to write private cookie file".to_string());
                    }
                    created_path = Some(candidate);
                    break;
                }
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(_) => return Err("failed to create private cookie file".to_string()),
            }
        }

        let path = created_path.ok_or_else(|| "failed to create private cookie file".to_string())?;
        Ok(Self { path })
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn remove_now(&self) {
        let _ = fs::remove_file(&self.path);
    }
}

impl Drop for PrivateCookieFile {
    fn drop(&mut self) {
        self.remove_now();
    }
}

fn remove_process_cookie_files() {
    let config_path = crate::auth::config_path();
    let Some(dir) = config_path.parent() else {
        return;
    };
    let prefix = format!(".ytdlp-cookies.{}.", std::process::id());
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with(&prefix))
        {
            let _ = fs::remove_file(path);
        }
    }
}

fn open_private_cookie_file(path: &Path) -> io::Result<fs::File> {
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts.open(path)
}

fn build_netscape_cookies_txt(cookie_header: &str) -> Result<String, String> {
    let cleaned = strip_cookie_header_prefix(cookie_header);
    let mut out = String::from("# Netscape HTTP Cookie File\n");
    let mut count = 0usize;

    for segment in cleaned.split(';') {
        let Some((raw_name, raw_value)) = segment.split_once('=') else {
            continue;
        };
        let name = raw_name.trim();
        let value = raw_value.trim();
        if name.is_empty()
            || value.is_empty()
            || has_control_chars(name)
            || has_control_chars(value)
        {
            continue;
        }
        let (domain, include_subdomains) = if name.starts_with("__Host-") {
            ("music.youtube.com", "FALSE")
        } else {
            (".youtube.com", "TRUE")
        };
        out.push_str(domain);
        out.push('\t');
        out.push_str(include_subdomains);
        out.push_str("\t/\tTRUE\t2147483647\t");
        out.push_str(name);
        out.push('\t');
        out.push_str(value);
        out.push('\n');
        count += 1;
    }

    if count == 0 {
        return Err("no valid cookies".to_string());
    }
    Ok(out)
}

fn strip_cookie_header_prefix(raw: &str) -> &str {
    let trimmed = raw.trim();
    if trimmed
        .as_bytes()
        .get(..7)
        .is_some_and(|b| b.eq_ignore_ascii_case(b"cookie:"))
    {
        trimmed[7..].trim()
    } else {
        trimmed
    }
}

fn has_control_chars(value: &str) -> bool {
    value.bytes().any(|b| b < 0x20 || b == 0x7f)
}

fn resolve_auth_user(auth: &YtdlpAuthConfig) -> String {
    auth.auth_user
        .as_deref()
        .and_then(crate::auth::normalize_auth_user)
        .unwrap_or("0")
        .to_string()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ResolvePriority {
    Interactive,
    Background,
}

pub(crate) struct YtdlpWorker {
    // Kept separate from the dispatcher JoinHandle so dropping the last
    // Arc<YtdlpWorker> runs Drop even while the dispatcher thread is alive.
    inner: Arc<WorkerInner>,
    dispatcher: Mutex<Option<JoinHandle<()>>>,
}

struct WorkerConfig {
    auth: Option<YtdlpAuthConfig>,
    cookie_file: Option<Arc<PrivateCookieFile>>,
}

struct WorkerInner {
    queue: Mutex<QueueState>,
    queue_cv: Condvar,
    config: Mutex<WorkerConfig>,
    next_id: AtomicU64,
    is_shutdown: AtomicBool,
    is_daemon_unavailable: AtomicBool,
    active_stdin: Mutex<Option<ChildStdin>>,
    active_child: Mutex<Option<Child>>,
}

struct QueueState {
    interactive_queue: VecDeque<Arc<PendingRequest>>,
    background_queue: VecDeque<Arc<PendingRequest>>,
    in_flight: Option<Arc<PendingRequest>>,
    is_started: bool,
}

struct PendingRequest {
    id: u64,
    video_id: String,
    quality: AudioQuality,
    format: &'static str,
    cookie_file: Option<Arc<PrivateCookieFile>>,
    auth_user: Option<String>,
    auth: Option<YtdlpAuthConfig>,
    is_cancelled: AtomicBool,
    result: Mutex<Option<Result<ResolvedStream, String>>>,
    cv: Condvar,
}

enum SpawnError {
    NotFound,
    Failed,
    Shutdown,
}

enum WorkerExchangeError {
    ProcessBroken,
    Shutdown,
}

impl PendingRequest {
    fn new(
        id: u64,
        video_id: String,
        quality: AudioQuality,
        cookie_file: Option<Arc<PrivateCookieFile>>,
        auth_user: Option<String>,
        auth: Option<YtdlpAuthConfig>,
    ) -> Self {
        Self {
            id,
            video_id,
            quality,
            format: quality.ytdlp_format(),
            cookie_file,
            auth_user,
            auth,
            is_cancelled: AtomicBool::new(false),
            result: Mutex::new(None),
            cv: Condvar::new(),
        }
    }

    fn is_cancelled(&self) -> bool {
        self.is_cancelled.load(Ordering::Acquire)
    }

    fn cancel(&self) {
        self.is_cancelled.store(true, Ordering::Release);
        self.cv.notify_all();
    }

    fn complete(&self, res: Result<ResolvedStream, String>) {
        let mut slot = lock_unpoison(&self.result);
        if slot.is_none() {
            *slot = Some(res);
        }
        self.cv.notify_all();
    }
}

impl WorkerInner {
    fn is_shutdown(&self) -> bool {
        self.is_shutdown.load(Ordering::Acquire)
    }

    fn terminate_active_child(&self) {
        let stdin = lock_unpoison(&self.active_stdin).take();
        drop(stdin);

        let child = lock_unpoison(&self.active_child).take();
        let Some(mut child) = child else {
            return;
        };

        let deadline = Instant::now() + SHUTDOWN_GRACE_PERIOD;
        loop {
            match child.try_wait() {
                Ok(Some(_)) => return,
                Ok(None) => {
                    if Instant::now() >= deadline {
                        kill_child_process_group(&mut child);
                        return;
                    }
                    thread::sleep(SHUTDOWN_POLL_INTERVAL);
                }
                Err(_) => {
                    kill_child_process_group(&mut child);
                    return;
                }
            }
        }
    }
}

impl YtdlpWorker {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: Arc::new(WorkerInner {
                queue: Mutex::new(QueueState {
                    interactive_queue: VecDeque::new(),
                    background_queue: VecDeque::new(),
                    in_flight: None,
                    is_started: false,
                }),
                queue_cv: Condvar::new(),
                config: Mutex::new(WorkerConfig {
                    auth: None,
                    cookie_file: None,
                }),
                next_id: AtomicU64::new(1),
                is_shutdown: AtomicBool::new(false),
                is_daemon_unavailable: AtomicBool::new(false),
                active_stdin: Mutex::new(None),
                active_child: Mutex::new(None),
            }),
            dispatcher: Mutex::new(None),
        })
    }

    pub(crate) fn set_auth(&self, auth: Option<YtdlpAuthConfig>) {
        let is_signing_out = auth.is_none();
        let old_cookie_file = {
            let mut config = lock_unpoison(&self.inner.config);
            if self.inner.is_shutdown() {
                config.auth = None;
                config.cookie_file.take()
            } else if config.auth == auth {
                return;
            } else {
                config.auth = auth;
                config.cookie_file.take()
            }
        };
        drop(old_cookie_file);
        if is_signing_out {
            self.inner.terminate_active_child();
        }
    }

    pub(crate) fn prewarm(self: &Arc<Self>) {
        if self.inner.is_shutdown() || self.inner.is_daemon_unavailable.load(Ordering::Acquire) {
            return;
        }
        {
            let state = lock_unpoison(&self.inner.queue);
            if state.is_started {
                return;
            }
        }

        let mut dispatcher_guard = lock_unpoison(&self.dispatcher);
        {
            let mut state = lock_unpoison(&self.inner.queue);
            if state.is_started || self.inner.is_shutdown() {
                return;
            }
            state.is_started = true;
        }

        let inner = Arc::clone(&self.inner);
        match thread::Builder::new()
            .name("ytdlp-worker".to_string())
            .spawn(move || dispatcher_loop(inner))
        {
            Ok(handle) => {
                *dispatcher_guard = Some(handle);
            }
            Err(_) => {
                let mut state = lock_unpoison(&self.inner.queue);
                state.is_started = false;
                self.inner
                    .is_daemon_unavailable
                    .store(true, Ordering::Release);
            }
        }
    }

    pub(crate) fn resolve(
        self: &Arc<Self>,
        video_id: &str,
        quality: AudioQuality,
        priority: ResolvePriority,
        cancel: Option<&dyn Fn() -> bool>,
    ) -> Result<ResolvedStream, String> {
        let trimmed = video_id.trim();
        if trimmed.is_empty() {
            return Err("video_id cannot be empty".to_string());
        }
        if cancel.is_some_and(|c| c()) || self.inner.is_shutdown() {
            return Err("cancelled".to_string());
        }

        let auth_snapshot = {
            let config = lock_unpoison(&self.inner.config);
            config.auth.clone()
        };

        if self.inner.is_daemon_unavailable.load(Ordering::Acquire) {
            let combined_cancel = || self.inner.is_shutdown() || cancel.is_some_and(|c| c());
            return resolve_stream_via_cli(
                trimmed,
                quality,
                auth_snapshot.as_ref(),
                Some(&combined_cancel),
            );
        }

        self.prewarm();

        if self.inner.is_daemon_unavailable.load(Ordering::Acquire) {
            let combined_cancel = || self.inner.is_shutdown() || cancel.is_some_and(|c| c());
            return resolve_stream_via_cli(
                trimmed,
                quality,
                auth_snapshot.as_ref(),
                Some(&combined_cancel),
            );
        }

        let (cookie_file, auth_user, auth_snapshot) = {
            let mut config = lock_unpoison(&self.inner.config);
            if self.inner.is_shutdown() {
                (None, None, None)
            } else if let Some(auth) = config.auth.clone() {
                let file = match config.cookie_file.as_ref() {
                    Some(existing) => Some(Arc::clone(existing)),
                    None => match PrivateCookieFile::create(&auth.cookie) {
                        Ok(created) => {
                            let arc = Arc::new(created);
                            config.cookie_file = Some(Arc::clone(&arc));
                            Some(arc)
                        }
                        Err(_) => None,
                    },
                };
                match file {
                    Some(file) => (Some(file), Some(resolve_auth_user(&auth)), Some(auth)),
                    None => (None, None, None),
                }
            } else {
                (None, None, None)
            }
        };

        let id = self.inner.next_id.fetch_add(1, Ordering::Relaxed);
        let req = Arc::new(PendingRequest::new(
            id,
            trimmed.to_string(),
            quality,
            cookie_file,
            auth_user,
            auth_snapshot,
        ));

        {
            let mut state = lock_unpoison(&self.inner.queue);
            if self.inner.is_shutdown() {
                return Err("cancelled".to_string());
            }
            match priority {
                ResolvePriority::Interactive => state.interactive_queue.push_back(Arc::clone(&req)),
                ResolvePriority::Background => state.background_queue.push_back(Arc::clone(&req)),
            }
        }
        self.inner.queue_cv.notify_one();

        let started = Instant::now();
        let mut slot = lock_unpoison(&req.result);
        loop {
            if let Some(res) = slot.take() {
                return res;
            }
            if cancel.is_some_and(|c| c()) {
                req.is_cancelled.store(true, Ordering::Release);
                return Err("cancelled".to_string());
            }
            if self.inner.is_shutdown() {
                req.is_cancelled.store(true, Ordering::Release);
                return Err("cancelled".to_string());
            }
            if started.elapsed() >= WORKER_REQUEST_TIMEOUT {
                req.is_cancelled.store(true, Ordering::Release);
                drop(slot);
                self.inner.terminate_active_child();
                return Err(format!(
                    "yt-dlp worker timed out after {}s while resolving {trimmed}",
                    WORKER_REQUEST_TIMEOUT.as_secs()
                ));
            }
            let (next_slot, _) = req
                .cv
                .wait_timeout(slot, CANCEL_POLL_INTERVAL)
                .unwrap_or_else(PoisonError::into_inner);
            slot = next_slot;
        }
    }

    pub(crate) fn shutdown(&self) {
        let pending_to_wake = {
            let mut state = lock_unpoison(&self.inner.queue);
            self.inner.is_shutdown.store(true, Ordering::Release);
            let mut to_wake = Vec::with_capacity(
                state.interactive_queue.len()
                    + state.background_queue.len()
                    + usize::from(state.in_flight.is_some()),
            );
            to_wake.extend(state.interactive_queue.drain(..));
            to_wake.extend(state.background_queue.drain(..));
            if let Some(in_flight) = state.in_flight.clone() {
                to_wake.push(in_flight);
            }
            to_wake
        };

        self.inner.queue_cv.notify_all();
        for req in pending_to_wake {
            req.cancel();
            req.complete(Err("cancelled".to_string()));
        }

        self.inner.terminate_active_child();

        let handle = lock_unpoison(&self.dispatcher).take();
        if let Some(handle) = handle {
            let _ = handle.join();
        }

        let old_cookie_file = {
            let mut config = lock_unpoison(&self.inner.config);
            config.auth = None;
            config.cookie_file.take()
        };
        if let Some(ref file) = old_cookie_file {
            file.remove_now();
        }
        drop(old_cookie_file);
        remove_process_cookie_files();
    }
}

impl Drop for YtdlpWorker {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn dispatcher_loop(inner: Arc<WorkerInner>) {
    let mut reader: Option<BufReader<ChildStdout>> = None;

    if !inner.is_shutdown() {
        match spawn_worker_process(&inner) {
            Ok(new_reader) => {
                reader = Some(new_reader);
            }
            Err(SpawnError::Shutdown) => return,
            Err(SpawnError::NotFound) => {
                inner.is_daemon_unavailable.store(true, Ordering::Release);
            }
            Err(SpawnError::Failed) => {}
        }
    }

    loop {
        let req = {
            let mut state = lock_unpoison(&inner.queue);
            loop {
                if inner.is_shutdown() {
                    state.in_flight = None;
                    drop(state);
                    drop(reader);
                    inner.terminate_active_child();
                    return;
                }
                if let Some(next) = state
                    .interactive_queue
                    .pop_front()
                    .or_else(|| state.background_queue.pop_front())
                {
                    if next.is_cancelled() {
                        continue;
                    }
                    state.in_flight = Some(Arc::clone(&next));
                    break next;
                }
                state = inner
                    .queue_cv
                    .wait(state)
                    .unwrap_or_else(PoisonError::into_inner);
            }
        };

        let result = process_request(&inner, &mut reader, &req);

        {
            let mut state = lock_unpoison(&inner.queue);
            state.in_flight = None;
        }

        req.complete(result);

        if inner.is_shutdown() {
            break;
        }
    }

    drop(reader);
    inner.terminate_active_child();
}

fn process_request(
    inner: &WorkerInner,
    reader: &mut Option<BufReader<ChildStdout>>,
    req: &PendingRequest,
) -> Result<ResolvedStream, String> {
    if req.is_cancelled() || inner.is_shutdown() {
        return Err("cancelled".to_string());
    }

    if inner.is_daemon_unavailable.load(Ordering::Acquire) {
        let cancel_fn = || req.is_cancelled() || inner.is_shutdown();
        return resolve_stream_via_cli(
            &req.video_id,
            req.quality,
            req.auth.as_ref(),
            Some(&cancel_fn),
        );
    }

    let mut has_restarted = false;
    loop {
        if reader.is_none() {
            match spawn_worker_process(inner) {
                Ok(new_reader) => {
                    *reader = Some(new_reader);
                }
                Err(SpawnError::Shutdown) => return Err("cancelled".to_string()),
                Err(SpawnError::NotFound | SpawnError::Failed) => {
                    inner.is_daemon_unavailable.store(true, Ordering::Release);
                    let cancel_fn = || req.is_cancelled() || inner.is_shutdown();
                    return resolve_stream_via_cli(
                        &req.video_id,
                        req.quality,
                        req.auth.as_ref(),
                        Some(&cancel_fn),
                    );
                }
            }
        }

        let Some(active_reader) = reader.as_mut() else {
            unreachable!();
        };

        match exchange_request(inner, active_reader, req) {
            Ok(res) => return res,
            Err(WorkerExchangeError::Shutdown) => {
                *reader = None;
                inner.terminate_active_child();
                return Err("cancelled".to_string());
            }
            Err(WorkerExchangeError::ProcessBroken) => {
                *reader = None;
                inner.terminate_active_child();
                if req.is_cancelled() || inner.is_shutdown() {
                    return Err("cancelled".to_string());
                }
                if has_restarted {
                    inner.is_daemon_unavailable.store(true, Ordering::Release);
                    let cancel_fn = || req.is_cancelled() || inner.is_shutdown();
                    return resolve_stream_via_cli(
                        &req.video_id,
                        req.quality,
                        req.auth.as_ref(),
                        Some(&cancel_fn),
                    );
                }
                has_restarted = true;
            }
        }
    }
}

fn spawn_worker_process(inner: &WorkerInner) -> Result<BufReader<ChildStdout>, SpawnError> {
    if inner.is_shutdown() {
        return Err(SpawnError::Shutdown);
    }

    let uvx = resolve_uvx_binary();
    let mut cmd = Command::new(&uvx);
    cmd.args([
        "--from",
        "yt-dlp[default]",
        "python3",
        "-u",
        "-c",
        WORKER_PY_SCRIPT,
    ])
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    .stderr(Stdio::null());
    #[cfg(unix)]
    cmd.process_group(0);
    let mut child = cmd.spawn().map_err(|err| {
        if err.kind() == io::ErrorKind::NotFound {
            SpawnError::NotFound
        } else {
            SpawnError::Failed
        }
    })?;

    let Some(stdin) = child.stdin.take() else {
        kill_child_process_group(&mut child);
        return Err(SpawnError::Failed);
    };
    let Some(stdout) = child.stdout.take() else {
        drop(stdin);
        kill_child_process_group(&mut child);
        return Err(SpawnError::Failed);
    };

    {
        let mut stdin_guard = lock_unpoison(&inner.active_stdin);
        *stdin_guard = Some(stdin);
    }
    {
        let mut child_guard = lock_unpoison(&inner.active_child);
        *child_guard = Some(child);
    }

    // Re-check under the queue mutex so shutdown() cannot miss the child we just registered.
    let is_shutting_down = {
        let _state = lock_unpoison(&inner.queue);
        inner.is_shutdown()
    };
    if is_shutting_down {
        inner.terminate_active_child();
        return Err(SpawnError::Shutdown);
    }

    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    for _ in 0..MAX_IGNORED_LINES {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => {
                inner.terminate_active_child();
                return Err(if inner.is_shutdown() {
                    SpawnError::Shutdown
                } else {
                    SpawnError::Failed
                });
            }
            Ok(_) => {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                if let Ok(val) = serde_json::from_str::<Value>(trimmed)
                    && val.get("ready").and_then(Value::as_bool) == Some(true)
                {
                    return Ok(reader);
                }
            }
            Err(_) => {
                inner.terminate_active_child();
                return Err(if inner.is_shutdown() {
                    SpawnError::Shutdown
                } else {
                    SpawnError::Failed
                });
            }
        }
    }

    inner.terminate_active_child();
    Err(SpawnError::Failed)
}

fn exchange_request(
    inner: &WorkerInner,
    reader: &mut BufReader<ChildStdout>,
    req: &PendingRequest,
) -> Result<Result<ResolvedStream, String>, WorkerExchangeError> {
    let cookiefile = req
        .cookie_file
        .as_ref()
        .map(|file| file.path().to_string_lossy().into_owned());
    let mut wire = serde_json::json!({
        "id": req.id,
        "video_id": req.video_id,
        "format": req.format,
        "cookiefile": cookiefile,
        "auth_user": req.auth_user,
    })
    .to_string();
    wire.push('\n');

    {
        let mut stdin_guard = lock_unpoison(&inner.active_stdin);
        let Some(stdin) = stdin_guard.as_mut() else {
            return Err(if inner.is_shutdown() {
                WorkerExchangeError::Shutdown
            } else {
                WorkerExchangeError::ProcessBroken
            });
        };
        if stdin
            .write_all(wire.as_bytes())
            .and_then(|()| stdin.flush())
            .is_err()
        {
            return Err(if inner.is_shutdown() {
                WorkerExchangeError::Shutdown
            } else {
                WorkerExchangeError::ProcessBroken
            });
        }
    }

    let mut line = String::new();
    for _ in 0..MAX_IGNORED_LINES {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => {
                return Err(if inner.is_shutdown() {
                    WorkerExchangeError::Shutdown
                } else {
                    WorkerExchangeError::ProcessBroken
                });
            }
            Ok(_) => {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
                    continue;
                };
                if val.get("id").and_then(Value::as_u64) != Some(req.id) {
                    continue;
                }
                if val.get("ok").and_then(Value::as_bool) == Some(true) {
                    let Some(info) = val.get("info") else {
                        return Ok(Err("yt-dlp worker response missing info payload".to_string()));
                    };
                    return Ok(parse_ytdlp_stream_value(&req.video_id, info));
                }
                let err_msg = val
                    .get("error")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("yt-dlp worker extraction failed")
                    .to_string();
                return Ok(Err(err_msg));
            }
            Err(_) => {
                return Err(if inner.is_shutdown() {
                    WorkerExchangeError::Shutdown
                } else {
                    WorkerExchangeError::ProcessBroken
                });
            }
        }
    }

    Err(WorkerExchangeError::ProcessBroken)
}

pub(crate) fn resolve_ytdlp_binary() -> String {
    if let Ok(custom) = std::env::var("YOUTUBE_RUNE_YTDLP") {
        let trimmed = custom.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    for candidate in ["/opt/homebrew/bin/yt-dlp", "/usr/local/bin/yt-dlp"] {
        if Path::new(candidate).is_file() {
            return candidate.to_string();
        }
    }
    "yt-dlp".to_string()
}

fn resolve_uvx_binary() -> String {
    if let Some(home) = std::env::var_os("HOME") {
        let local_uvx = PathBuf::from(home).join(".local").join("bin").join("uvx");
        if local_uvx.is_file() {
            return local_uvx.to_string_lossy().into_owned();
        }
    }
    for candidate in ["/opt/homebrew/bin/uvx", "/usr/local/bin/uvx"] {
        if Path::new(candidate).is_file() {
            return candidate.to_string();
        }
    }
    "uvx".to_string()
}

pub(crate) fn resolve_stream_via_cli(
    video_id: &str,
    quality: AudioQuality,
    auth: Option<&YtdlpAuthConfig>,
    cancel: Option<&dyn Fn() -> bool>,
) -> Result<ResolvedStream, String> {
    let trimmed = video_id.trim();
    if trimmed.is_empty() {
        return Err("video_id cannot be empty".to_string());
    }
    if cancel.is_some_and(|c| c()) {
        return Err("cancelled".to_string());
    }

    let watch_url = format!("https://music.youtube.com/watch?v={trimmed}");
    let format = quality.ytdlp_format();

    if let Some(cfg) = auth
        && let Ok(cookie_file) = PrivateCookieFile::create(&cfg.cookie)
    {
        let cookie_path = cookie_file.path().to_string_lossy().into_owned();
        let auth_header = format!("X-Goog-AuthUser:{}", resolve_auth_user(cfg));
        let auth_args = [
            "-4",
            "--no-update",
            "--no-warnings",
            "--no-playlist",
            "--cookies",
            cookie_path.as_str(),
            "--extractor-args",
            "youtube:player_client=web_music,web,tv",
            "--add-header",
            auth_header.as_str(),
            "-f",
            format,
            "-j",
            watch_url.as_str(),
        ];
        let auth_result = run_ytdlp_cli_with_args(&auth_args, trimmed, cancel);
        drop(cookie_file);
        match auth_result {
            Ok(stream) => return Ok(stream),
            Err(_) if cancel.is_some_and(|c| c()) => return Err("cancelled".to_string()),
            Err(_) => {}
        }
    }

    let ytdlp_args = [
        "-4",
        "--no-update",
        "--no-warnings",
        "--no-playlist",
        "-f",
        format,
        "-j",
        watch_url.as_str(),
    ];
    run_ytdlp_cli_with_args(&ytdlp_args, trimmed, cancel)
}

fn run_ytdlp_cli_with_args(
    ytdlp_args: &[&str],
    video_id: &str,
    cancel: Option<&dyn Fn() -> bool>,
) -> Result<ResolvedStream, String> {
    let uvx = resolve_uvx_binary();
    let mut uvx_args = Vec::with_capacity(ytdlp_args.len() + 3);
    uvx_args.push("--from");
    uvx_args.push("yt-dlp[default]");
    uvx_args.push("yt-dlp");
    uvx_args.extend_from_slice(ytdlp_args);

    let uvx_err = match run_ytdlp_json(&uvx, &uvx_args, video_id, cancel) {
        Ok(stream) => return Ok(stream),
        Err(err) => {
            if cancel.is_some_and(|c| c()) {
                return Err("cancelled".to_string());
            }
            err
        }
    };

    let ytdlp = resolve_ytdlp_binary();
    match run_ytdlp_json(&ytdlp, ytdlp_args, video_id, cancel) {
        Ok(stream) => Ok(stream),
        Err(system_err) => {
            if cancel.is_some_and(|c| c()) {
                return Err("cancelled".to_string());
            }
            Err(format!(
                "yt-dlp stream resolution failed for {video_id} (uvx: {uvx_err}; system: {system_err})"
            ))
        }
    }
}

fn run_ytdlp_json(
    binary: &str,
    args: &[&str],
    video_id: &str,
    cancel: Option<&dyn Fn() -> bool>,
) -> Result<ResolvedStream, String> {
    let mut cmd = Command::new(binary);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    cmd.process_group(0);
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("failed to launch {binary}: {e}"))?;

    let Some(mut stdout_pipe) = child.stdout.take() else {
        kill_child_process_group(&mut child);
        return Err("failed to capture yt-dlp stdout".to_string());
    };
    let Some(mut stderr_pipe) = child.stderr.take() else {
        kill_child_process_group(&mut child);
        return Err("failed to capture yt-dlp stderr".to_string());
    };

    let stdout_thread = thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout_pipe.read_to_end(&mut buf);
        buf
    });
    let stderr_thread = thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stderr_pipe.read_to_end(&mut buf);
        buf
    });

    let started = Instant::now();
    let status = loop {
        if cancel.is_some_and(|c| c()) {
            kill_child_process_group(&mut child);
            return Err("cancelled".to_string());
        }
        if started.elapsed() >= YTDLP_TIMEOUT {
            kill_child_process_group(&mut child);
            return Err(format!(
                "{binary} timed out after {}s while resolving {video_id}",
                YTDLP_TIMEOUT.as_secs()
            ));
        }
        match child.try_wait() {
            Ok(Some(exit_status)) => break exit_status,
            Ok(None) => thread::sleep(CANCEL_POLL_INTERVAL),
            Err(e) => {
                kill_child_process_group(&mut child);
                return Err(format!("error waiting on {binary}: {e}"));
            }
        }
    };

    let stdout_bytes = stdout_thread.join().unwrap_or_default();
    let stderr_bytes = stderr_thread.join().unwrap_or_default();

    if !status.success() {
        let stderr = String::from_utf8_lossy(&stderr_bytes);
        let detail = stderr.trim();
        return Err(if detail.is_empty() {
            format!("exited with status {status}")
        } else {
            detail.to_string()
        });
    }

    let stdout = String::from_utf8_lossy(&stdout_bytes);
    parse_ytdlp_stream_json(video_id, &stdout)
}

pub(crate) fn parse_ytdlp_stream_json(
    video_id: &str,
    raw: &str,
) -> Result<ResolvedStream, String> {
    let json: Value = serde_json::from_str(raw.trim())
        .or_else(|_| {
            raw.lines()
                .rev()
                .find_map(|line| {
                    let trimmed = line.trim();
                    if trimmed.starts_with('{') {
                        serde_json::from_str::<Value>(trimmed).ok()
                    } else {
                        None
                    }
                })
                .ok_or_else(|| "no JSON object in yt-dlp output".to_string())
        })
        .map_err(|e| format!("failed to parse yt-dlp JSON: {e}"))?;

    parse_ytdlp_stream_value(video_id, &json)
}

fn parse_ytdlp_stream_value(video_id: &str, json: &Value) -> Result<ResolvedStream, String> {
    let selected = json
        .get("requested_formats")
        .and_then(Value::as_array)
        .and_then(|arr| arr.first())
        .filter(|fmt| fmt.get("url").and_then(Value::as_str).is_some())
        .unwrap_or(json);

    let url = selected
        .get("url")
        .and_then(Value::as_str)
        .or_else(|| json.get("url").and_then(Value::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "yt-dlp JSON missing audio stream url".to_string())?
        .to_string();

    let format_id = extract_format_id(selected).or_else(|| extract_format_id(json));

    let acodec = selected
        .get("acodec")
        .and_then(Value::as_str)
        .or_else(|| json.get("acodec").and_then(Value::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("none"))
        .unwrap_or("unknown")
        .to_string();

    let raw_ext = selected
        .get("ext")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty() && !s.eq_ignore_ascii_case("none"))
        .or_else(|| {
            selected
                .get("audio_ext")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty() && !s.eq_ignore_ascii_case("none"))
        })
        .or_else(|| {
            json.get("ext")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty() && !s.eq_ignore_ascii_case("none"))
        })
        .or_else(|| {
            json.get("audio_ext")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty() && !s.eq_ignore_ascii_case("none"))
        })
        .unwrap_or_else(|| {
            if acodec.to_ascii_lowercase().contains("opus") {
                "webm"
            } else {
                "m4a"
            }
        });
    let ext = sanitize_ext(raw_ext);

    let duration_secs = json
        .get("duration")
        .and_then(Value::as_f64)
        .or_else(|| selected.get("duration").and_then(Value::as_f64))
        .filter(|d| d.is_finite() && *d > 0.0);

    let http_headers = extract_http_headers(selected)
        .or_else(|| extract_http_headers(json))
        .unwrap_or_default();
    let user_agent = http_headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("user-agent"))
        .map(|(_, v)| v.clone())
        .or_else(|| {
            selected
                .get("user_agent")
                .and_then(Value::as_str)
                .or_else(|| json.get("user_agent").and_then(Value::as_str))
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string)
        });
    let filesize = selected
        .get("filesize")
        .and_then(Value::as_u64)
        .or_else(|| json.get("filesize").and_then(Value::as_u64))
        .filter(|&n| n > 0);
    let bitrate_kbps = selected
        .get("abr")
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite() && *v > 0.0)
        .or_else(|| {
            json.get("abr")
                .and_then(Value::as_f64)
                .filter(|v| v.is_finite() && *v > 0.0)
        })
        .or_else(|| {
            selected
                .get("tbr")
                .and_then(Value::as_f64)
                .filter(|v| v.is_finite() && *v > 0.0)
        })
        .or_else(|| {
            json.get("tbr")
                .and_then(Value::as_f64)
                .filter(|v| v.is_finite() && *v > 0.0)
        })
        .and_then(|kbps| {
            let rounded = kbps.round() as u32;
            (rounded > 0).then_some(rounded)
        })
        .or_else(|| {
            let bytes = filesize?;
            let dur = duration_secs?;
            if !dur.is_finite() || dur <= 0.0 {
                return None;
            }
            let kbps = ((bytes as f64 * 8.0) / (dur * 1000.0)).round() as u32;
            (kbps > 0).then_some(kbps)
        });
    let available_at = selected
        .get("available_at")
        .and_then(Value::as_u64)
        .or_else(|| json.get("available_at").and_then(Value::as_u64));

    Ok(ResolvedStream {
        video_id: video_id.to_string(),
        format_id,
        url,
        ext,
        acodec,
        duration_secs,
        user_agent,
        http_headers,
        filesize,
        bitrate_kbps,
        available_at,
    })
}

fn extract_format_id(value: &Value) -> Option<String> {
    let field = value.get("format_id")?;
    if let Some(s) = field.as_str() {
        let trimmed = s.trim();
        if !trimmed.is_empty() && !trimmed.eq_ignore_ascii_case("none") {
            return Some(trimmed.to_string());
        }
    }
    field.as_u64().map(|n| n.to_string())
}

fn extract_http_headers(value: &Value) -> Option<Vec<(String, String)>> {
    let headers = value.get("http_headers")?.as_object()?;
    let mut out = Vec::with_capacity(headers.len());
    for (k, v) in headers {
        if k.eq_ignore_ascii_case("cookie") || k.eq_ignore_ascii_case("authorization") {
            continue;
        }
        if let Some(val) = v.as_str() {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                out.push((k.clone(), trimmed.to_string()));
            }
        }
    }
    (!out.is_empty()).then_some(out)
}

fn kill_child_process_group(child: &mut Child) {
    #[cfg(unix)]
    {
        let pid = child.id();
        if pid > 0 {
            let _ = Command::new("/bin/kill")
                .args(["-KILL", &format!("-{pid}")])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

fn lock_unpoison<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}
