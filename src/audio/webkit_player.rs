#![allow(dead_code, unsafe_code)]

use crate::audio::eq::EqSettings;
use serde::Serialize;
use serde_json::Value;

pub const HAS_WEBKIT_PLAYER: bool =
    cfg!(any(target_os = "macos", all(target_os = "linux", muzak_linux_webkit)));

#[cfg(target_os = "macos")]
use std::ffi::{CStr, CString, c_char, c_void};
#[cfg(target_os = "macos")]
use std::ptr::NonNull;
#[cfg(any(target_os = "macos", all(target_os = "linux", muzak_linux_webkit)))]
use std::sync::{
    Arc, Mutex, PoisonError,
    atomic::{AtomicBool, Ordering},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WebKitEventType {
    State,
    Ended,
    Error,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WebKitPlaybackStatus {
    Buffering,
    Playing,
    Paused,
    Ended,
    Error,
}

#[derive(Clone, Debug, PartialEq)]
pub struct WebKitPlayerEvent {
    pub event_type: WebKitEventType,
    pub generation: u64,
    pub video_id: String,
    pub status: WebKitPlaybackStatus,
    pub position_secs: f64,
    pub duration_secs: f64,
    pub codec: Option<String>,
    pub bitrate_kbps: Option<u32>,
    pub error: Option<String>,
}

#[derive(Clone, PartialEq, Eq)]
pub struct WebKitSyncedCookies {
    pub cookie_header: String,
    pub from_login: bool,
}

impl std::fmt::Debug for WebKitSyncedCookies {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WebKitSyncedCookies")
            .field("cookie_header", &"<redacted>")
            .field("from_login", &self.from_login)
            .finish()
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum WebKitBridgeEvent {
    Playback(WebKitPlayerEvent),
    Cookies(WebKitSyncedCookies),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedCookie {
    pub name: String,
    pub value: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct WebKitEqPayload {
    enabled: bool,
    preamp_db: f32,
    bands: [f32; 10],
}

fn sanitize_non_negative_secs(val: f64) -> f64 {
    if val.is_finite() && val >= 0.0 {
        val
    } else {
        0.0
    }
}

fn parse_webkit_event_json_value(value: &Value) -> Result<WebKitPlayerEvent, String> {
    let obj = value
        .as_object()
        .ok_or_else(|| "WebKit event JSON must be an object".to_string())?;

    let event_type_str = obj
        .get("type")
        .and_then(Value::as_str)
        .ok_or_else(|| "Missing or invalid WebKit event 'type'".to_string())?;
    let event_type = match event_type_str {
        "state" => WebKitEventType::State,
        "ended" => WebKitEventType::Ended,
        "error" => WebKitEventType::Error,
        other => return Err(format!("Unknown WebKit event type '{other}'")),
    };

    let generation = obj
        .get("generation")
        .and_then(Value::as_u64)
        .ok_or_else(|| "Missing or invalid WebKit event 'generation'".to_string())?;

    let video_id = match obj.get("videoId") {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(_) => return Err("Invalid WebKit event 'videoId' (expected string)".to_string()),
    };

    let status = match obj.get("status") {
        None | Some(Value::Null) => match event_type {
            WebKitEventType::State => WebKitPlaybackStatus::Buffering,
            WebKitEventType::Ended => WebKitPlaybackStatus::Ended,
            WebKitEventType::Error => WebKitPlaybackStatus::Error,
        },
        Some(Value::String(s)) => match s.as_str() {
            "buffering" => WebKitPlaybackStatus::Buffering,
            "playing" => WebKitPlaybackStatus::Playing,
            "paused" => WebKitPlaybackStatus::Paused,
            "ended" => WebKitPlaybackStatus::Ended,
            "error" => WebKitPlaybackStatus::Error,
            other => return Err(format!("Unknown WebKit playback status '{other}'")),
        },
        Some(_) => return Err("Invalid WebKit event 'status' (expected string)".to_string()),
    };

    let position_secs = obj
        .get("positionSecs")
        .and_then(Value::as_f64)
        .map(sanitize_non_negative_secs)
        .unwrap_or(0.0);

    let duration_secs = obj
        .get("durationSecs")
        .and_then(Value::as_f64)
        .map(sanitize_non_negative_secs)
        .unwrap_or(0.0);

    let codec = obj
        .get("codec")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);

    let bitrate_kbps = obj.get("bitrateKbps").and_then(|v| {
        if let Some(u) = v.as_u64() {
            if u > 0 { u32::try_from(u).ok() } else { None }
        } else if let Some(f) = v.as_f64() {
            if f.is_finite() && f > 0.0 && f <= f64::from(u32::MAX) {
                let rounded = f.round() as u32;
                if rounded > 0 { Some(rounded) } else { None }
            } else {
                None
            }
        } else {
            None
        }
    });

    let error = obj
        .get("error")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);

    Ok(WebKitPlayerEvent {
        event_type,
        generation,
        video_id,
        status,
        position_secs,
        duration_secs,
        codec,
        bitrate_kbps,
        error,
    })
}

#[cfg(test)]
pub fn parse_webkit_event_json(raw: &str) -> Result<WebKitPlayerEvent, String> {
    let value: Value =
        serde_json::from_str(raw).map_err(|err| format!("Invalid WebKit event JSON: {err}"))?;
    parse_webkit_event_json_value(&value)
}

pub fn parse_webkit_bridge_event_json(raw: &str) -> Result<WebKitBridgeEvent, String> {
    let value: Value =
        serde_json::from_str(raw).map_err(|err| format!("Invalid WebKit event JSON: {err}"))?;
    let obj = value
        .as_object()
        .ok_or_else(|| "WebKit event JSON must be an object".to_string())?;

    if obj.get("type").and_then(Value::as_str) == Some("cookies") {
        let cookie_header = obj
            .get("cookieHeader")
            .and_then(Value::as_str)
            .map(str::trim)
            .ok_or_else(|| "Missing or invalid WebKit cookies 'cookieHeader'".to_string())?;
        if cookie_header.is_empty() {
            return Err("Empty WebKit cookies 'cookieHeader'".to_string());
        }
        if has_invalid_cookie_chars(cookie_header) {
            return Err(
                "Invalid WebKit cookies 'cookieHeader' (contains control characters)".to_string(),
            );
        }

        let from_login = match obj.get("fromLogin") {
            None | Some(Value::Null) => false,
            Some(Value::Bool(b)) => *b,
            Some(_) => {
                return Err("Invalid WebKit cookies 'fromLogin' (expected boolean)".to_string());
            }
        };

        return Ok(WebKitBridgeEvent::Cookies(WebKitSyncedCookies {
            cookie_header: cookie_header.to_string(),
            from_login,
        }));
    }

    parse_webkit_event_json_value(&value).map(WebKitBridgeEvent::Playback)
}

fn has_invalid_cookie_chars(s: &str) -> bool {
    s.chars()
        .any(|ch| matches!(ch, '\r' | '\n' | '\0') || ch.is_control())
}

pub fn parse_cookie_header(cookie_header: &str) -> Vec<ParsedCookie> {
    let mut cookies = Vec::new();
    for segment in cookie_header.split(';') {
        let trimmed = segment.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Some((raw_name, raw_value)) = trimmed.split_once('=') else {
            continue;
        };
        let name = raw_name.trim();
        let value = raw_value.trim();
        if name.is_empty() || value.is_empty() {
            continue;
        }
        if has_invalid_cookie_chars(name) || has_invalid_cookie_chars(value) {
            continue;
        }
        cookies.push(ParsedCookie {
            name: name.to_string(),
            value: value.to_string(),
        });
    }
    cookies
}

pub fn is_valid_webkit_video_id(video_id: &str) -> bool {
    let trimmed = video_id.trim();
    !trimmed.is_empty()
        && trimmed.len() <= 64
        && trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

pub fn serialize_eq_for_webkit(eq: &EqSettings) -> String {
    let norm = eq.normalized();
    let payload = WebKitEqPayload {
        enabled: norm.enabled,
        preamp_db: norm.preamp_db,
        bands: norm.bands,
    };
    serde_json::to_string(&payload).unwrap_or_else(|_| {
        r#"{"enabled":false,"preampDb":0.0,"bands":[0.0,0.0,0.0,0.0,0.0,0.0,0.0,0.0,0.0,0.0]}"#
            .to_string()
    })
}

#[cfg(target_os = "macos")]
mod macos_ffi {
    use super::*;

    type EventCallbackFn = extern "C" fn(ctx: *mut c_void, json_utf8: *const c_char);
    type ContextReleaseFn = extern "C" fn(ctx: *mut c_void);

    unsafe extern "C" {
        pub(super) fn muzak_webkit_create(
            callback: EventCallbackFn,
            ctx: *mut c_void,
            ctx_release: Option<ContextReleaseFn>,
        ) -> *mut c_void;
        pub(super) fn muzak_webkit_destroy(handle: *mut c_void);
        pub(super) fn muzak_webkit_seed_cookies(
            handle: *mut c_void,
            cookie_header_utf8: *const c_char,
            force_overwrite: bool,
        );
        pub(super) fn muzak_webkit_clear_cookies(handle: *mut c_void);
        pub(super) fn muzak_webkit_load_and_play(
            handle: *mut c_void,
            generation: u64,
            video_id_utf8: *const c_char,
            volume: f32,
            muted: bool,
            eq_json_utf8: *const c_char,
        );
        pub(super) fn muzak_webkit_play(handle: *mut c_void);
        pub(super) fn muzak_webkit_pause(handle: *mut c_void);
        pub(super) fn muzak_webkit_stop(handle: *mut c_void);
        pub(super) fn muzak_webkit_seek(handle: *mut c_void, seconds: f64);
        pub(super) fn muzak_webkit_set_volume(handle: *mut c_void, volume: f32);
        pub(super) fn muzak_webkit_set_muted(handle: *mut c_void, muted: bool);
        pub(super) fn muzak_webkit_set_eq(handle: *mut c_void, eq_json_utf8: *const c_char);
        pub(super) fn muzak_webkit_open_login_window(handle: *mut c_void);
        pub(super) fn muzak_webkit_prewarm(handle: *mut c_void);
        pub(super) fn muzak_webkit_prebuffer(handle: *mut c_void, video_id_utf8: *const c_char);
    }

    pub(super) struct CallbackContext {
        pub(super) active: AtomicBool,
        pub(super) on_event: Box<dyn Fn(WebKitBridgeEvent) + Send + Sync + 'static>,
    }

    pub(super) struct MacHandle {
        pub(super) raw: NonNull<c_void>,
        pub(super) cb_ctx: Arc<CallbackContext>,
    }

    unsafe impl Send for MacHandle {}

    pub(super) extern "C" fn webkit_event_trampoline(ctx: *mut c_void, json_utf8: *const c_char) {
        if ctx.is_null() || json_utf8.is_null() {
            return;
        }
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let callback_ctx = unsafe { &*(ctx as *const CallbackContext) };
            if !callback_ctx.active.load(Ordering::Acquire) {
                return;
            }
            let c_str = unsafe { CStr::from_ptr(json_utf8) };
            if let Ok(raw) = c_str.to_str()
                && let Ok(event) = parse_webkit_bridge_event_json(raw)
                && callback_ctx.active.load(Ordering::Acquire)
            {
                (callback_ctx.on_event)(event);
            }
        }));
    }

    pub(super) extern "C" fn webkit_context_release_trampoline(ctx: *mut c_void) {
        if ctx.is_null() {
            return;
        }
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            drop(unsafe { Arc::from_raw(ctx as *const CallbackContext) });
        }));
    }
}

#[cfg(target_os = "macos")]
pub struct WebKitYtmPlayer {
    inner: Mutex<Option<macos_ffi::MacHandle>>,
}

#[cfg(all(target_os = "linux", muzak_linux_webkit))]
mod linux_helper {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::path::PathBuf;
    use std::process::{Child, ChildStdin};
    use std::thread;

    pub(super) const GUARD_SCRIPT: &str = include_str!("webkit_media_session_guard.js");
    pub(super) const CONTROLLER_SCRIPT: &str = include_str!("webkit_controller.js");

    pub(super) struct CallbackContext {
        pub(super) active: AtomicBool,
        pub(super) on_event: Box<dyn Fn(WebKitBridgeEvent) + Send + Sync + 'static>,
    }

    pub(super) struct LinuxHandle {
        pub(super) child: Child,
        pub(super) stdin: ChildStdin,
        pub(super) cb_ctx: Arc<CallbackContext>,
    }

    pub(super) fn resolve_helper_path() -> Option<PathBuf> {
        if let Ok(exe) = std::env::current_exe() {
            if let Some(dir) = exe.parent() {
                let candidate = dir.join("muzak-webkit-helper");
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
            if let Ok(canon) = std::fs::canonicalize(&exe)
                && let Some(dir) = canon.parent()
            {
                let candidate = dir.join("muzak-webkit-helper");
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
        if let Some(compiled) = option_env!("MUZAK_WEBKIT_HELPER_PATH") {
            let candidate = PathBuf::from(compiled);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
        None
    }

    pub(super) fn webkit_data_dir() -> PathBuf {
        let home = std::env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."));
        let dir_name = if crate::app_env::is_dev_mode() {
            "webkit-linux-dev"
        } else {
            "webkit-linux"
        };
        home.join(".config").join("youtube-rune").join(dir_name)
    }

    pub(super) fn send_json(stdin: &mut ChildStdin, payload: &Value) {
        if let Ok(line) = serde_json::to_string(payload) {
            let _ = stdin.write_all(line.as_bytes());
            let _ = stdin.write_all(b"\n");
            let _ = stdin.flush();
        }
    }

    pub(super) fn spawn_reader(stdout: std::process::ChildStdout, cb_ctx: Arc<CallbackContext>) {
        let _ = thread::Builder::new()
            .name("muzak-webkit-events".to_string())
            .spawn(move || {
                let reader = BufReader::new(stdout);
                for line in reader.lines() {
                    let Ok(raw) = line else {
                        break;
                    };
                    if !cb_ctx.active.load(Ordering::Acquire) {
                        break;
                    }
                    let trimmed = raw.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    if let Ok(event) = parse_webkit_bridge_event_json(trimmed)
                        && cb_ctx.active.load(Ordering::Acquire)
                    {
                        (cb_ctx.on_event)(event);
                    }
                }
            });
    }
}

#[cfg(all(target_os = "linux", muzak_linux_webkit))]
pub struct WebKitYtmPlayer {
    inner: Mutex<Option<linux_helper::LinuxHandle>>,
}

#[cfg(not(any(target_os = "macos", all(target_os = "linux", muzak_linux_webkit))))]
pub struct WebKitYtmPlayer;

#[cfg(target_os = "macos")]
impl WebKitYtmPlayer {
    pub fn new<F>(on_event: F) -> Result<Self, String>
    where
        F: Fn(WebKitBridgeEvent) + Send + Sync + 'static,
    {
        let cb_ctx = Arc::new(macos_ffi::CallbackContext {
            active: AtomicBool::new(true),
            on_event: Box::new(on_event),
        });
        let ctx_ptr = Arc::into_raw(Arc::clone(&cb_ctx)) as *mut c_void;
        let raw = unsafe {
            macos_ffi::muzak_webkit_create(
                macos_ffi::webkit_event_trampoline,
                ctx_ptr,
                Some(macos_ffi::webkit_context_release_trampoline),
            )
        };
        let Some(raw) = NonNull::new(raw) else {
            unsafe {
                drop(Arc::from_raw(ctx_ptr as *const macos_ffi::CallbackContext));
            }
            return Err("Failed to create macOS WebKit player".to_string());
        };
        Ok(Self {
            inner: Mutex::new(Some(macos_ffi::MacHandle { raw, cb_ctx })),
        })
    }

    /// Runs `f` with the native player pointer while holding the lock, if the
    /// player hasn't been shut down.
    fn with_raw(&self, f: impl FnOnce(*mut c_void)) {
        let guard = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(handle) = guard.as_ref() {
            f(handle.raw.as_ptr());
        }
    }

    pub fn seed_cookies(&self, cookie_header: &str, force_overwrite: bool) {
        if cookie_header.is_empty() {
            if force_overwrite {
                return;
            }
            self.with_raw(|raw| unsafe {
                macos_ffi::muzak_webkit_seed_cookies(raw, std::ptr::null(), false);
            });
            return;
        }
        let c_header = match CString::new(cookie_header) {
            Ok(s) => s,
            Err(_) => {
                let sanitized = parse_cookie_header(cookie_header)
                    .into_iter()
                    .map(|c| format!("{}={}", c.name, c.value))
                    .collect::<Vec<_>>()
                    .join("; ");
                if sanitized.is_empty() {
                    if force_overwrite {
                        return;
                    }
                    self.with_raw(|raw| unsafe {
                        macos_ffi::muzak_webkit_seed_cookies(raw, std::ptr::null(), false);
                    });
                    return;
                }
                match CString::new(sanitized) {
                    Ok(s) => s,
                    Err(_) => return,
                }
            }
        };
        self.with_raw(|raw| unsafe {
            macos_ffi::muzak_webkit_seed_cookies(raw, c_header.as_ptr(), force_overwrite);
        });
    }

    pub fn clear_cookies(&self) {
        self.with_raw(|raw| unsafe {
            macos_ffi::muzak_webkit_clear_cookies(raw);
        });
    }

    pub fn load_and_play(
        &self,
        generation: u64,
        video_id: &str,
        volume: f32,
        muted: bool,
        eq: &EqSettings,
    ) {
        let Ok(c_video_id) = CString::new(video_id) else {
            let cb_ctx = {
                let guard = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
                guard.as_ref().map(|handle| Arc::clone(&handle.cb_ctx))
            };
            if let Some(cb_ctx) = cb_ctx
                && cb_ctx.active.load(Ordering::Acquire)
            {
                (cb_ctx.on_event)(WebKitBridgeEvent::Playback(WebKitPlayerEvent {
                    event_type: WebKitEventType::Error,
                    generation,
                    video_id: video_id.trim().to_string(),
                    status: WebKitPlaybackStatus::Error,
                    position_secs: 0.0,
                    duration_secs: 0.0,
                    codec: None,
                    bitrate_kbps: None,
                    error: Some("Invalid video ID (contains NUL byte)".to_string()),
                }));
            }
            return;
        };
        let eq_json = serialize_eq_for_webkit(eq);
        let Ok(c_eq_json) = CString::new(eq_json) else {
            return;
        };
        let clamped_vol = if volume.is_finite() {
            volume.clamp(0.0, 1.0)
        } else {
            1.0
        };
        self.with_raw(|raw| unsafe {
            macos_ffi::muzak_webkit_load_and_play(
                raw,
                generation,
                c_video_id.as_ptr(),
                clamped_vol,
                muted,
                c_eq_json.as_ptr(),
            );
        });
    }

    pub fn play(&self) {
        self.with_raw(|raw| unsafe {
            macos_ffi::muzak_webkit_play(raw);
        });
    }

    pub fn pause(&self) {
        self.with_raw(|raw| unsafe {
            macos_ffi::muzak_webkit_pause(raw);
        });
    }

    pub fn stop(&self) {
        self.with_raw(|raw| unsafe {
            macos_ffi::muzak_webkit_stop(raw);
        });
    }

    pub fn seek(&self, secs: f64) {
        let clamped = sanitize_non_negative_secs(secs);
        self.with_raw(|raw| unsafe {
            macos_ffi::muzak_webkit_seek(raw, clamped);
        });
    }

    pub fn set_volume(&self, vol: f32) {
        let clamped = if vol.is_finite() {
            vol.clamp(0.0, 1.0)
        } else {
            1.0
        };
        self.with_raw(|raw| unsafe {
            macos_ffi::muzak_webkit_set_volume(raw, clamped);
        });
    }

    pub fn set_muted(&self, muted: bool) {
        self.with_raw(|raw| unsafe {
            macos_ffi::muzak_webkit_set_muted(raw, muted);
        });
    }

    pub fn set_eq(&self, eq: &EqSettings) {
        let eq_json = serialize_eq_for_webkit(eq);
        let Ok(c_eq_json) = CString::new(eq_json) else {
            return;
        };
        self.with_raw(|raw| unsafe {
            macos_ffi::muzak_webkit_set_eq(raw, c_eq_json.as_ptr());
        });
    }

    pub fn open_login_window(&self) {
        self.with_raw(|raw| unsafe {
            macos_ffi::muzak_webkit_open_login_window(raw);
        });
    }

    pub fn prewarm(&self) {
        self.with_raw(|raw| unsafe {
            macos_ffi::muzak_webkit_prewarm(raw);
        });
    }

    pub fn prebuffer(&self, video_id: &str) {
        let trimmed = video_id.trim();
        if !is_valid_webkit_video_id(trimmed) {
            return;
        }
        let Ok(c_video_id) = CString::new(trimmed) else {
            return;
        };
        self.with_raw(|raw| unsafe {
            macos_ffi::muzak_webkit_prebuffer(raw, c_video_id.as_ptr());
        });
    }

    pub fn shutdown(&self) {
        let handle = {
            let mut guard = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
            guard.take()
        };
        if let Some(handle) = handle {
            handle.cb_ctx.active.store(false, Ordering::Release);
            unsafe {
                macos_ffi::muzak_webkit_destroy(handle.raw.as_ptr());
            }
        }
    }
}

#[cfg(all(target_os = "linux", muzak_linux_webkit))]
impl WebKitYtmPlayer {
    pub fn new<F>(on_event: F) -> Result<Self, String>
    where
        F: Fn(WebKitBridgeEvent) + Send + Sync + 'static,
    {
        let helper_path = linux_helper::resolve_helper_path().ok_or_else(|| {
            "Linux WebKitGTK helper binary (muzak-webkit-helper) not found".to_string()
        })?;

        let debug_stderr = std::env::var("MUZAK_WEBKIT_DEBUG")
            .ok()
            .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));

        let mut cmd = std::process::Command::new(&helper_path);
        cmd.stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(if debug_stderr {
                std::process::Stdio::inherit()
            } else {
                std::process::Stdio::null()
            });

        let mut child = cmd
            .spawn()
            .map_err(|err| format!("Failed to spawn Linux WebKitGTK helper: {err}"))?;
        let mut stdin = child
            .stdin
            .take()
            .ok_or_else(|| "Failed to open Linux WebKitGTK helper stdin".to_string())?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| "Failed to open Linux WebKitGTK helper stdout".to_string())?;

        let cb_ctx = Arc::new(linux_helper::CallbackContext {
            active: AtomicBool::new(true),
            on_event: Box::new(on_event),
        });
        linux_helper::spawn_reader(stdout, Arc::clone(&cb_ctx));

        let data_dir = linux_helper::webkit_data_dir();
        let init_cmd = serde_json::json!({
            "cmd": "init",
            "userAgent": crate::innertube::WEB_CLIENT_USER_AGENT,
            "dataDir": data_dir.to_string_lossy(),
            "guardScript": linux_helper::GUARD_SCRIPT,
            "controllerScript": linux_helper::CONTROLLER_SCRIPT,
        });
        linux_helper::send_json(&mut stdin, &init_cmd);

        Ok(Self {
            inner: Mutex::new(Some(linux_helper::LinuxHandle {
                child,
                stdin,
                cb_ctx,
            })),
        })
    }

    fn send_cmd(&self, payload: &Value) {
        let mut guard = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(handle) = guard.as_mut() {
            linux_helper::send_json(&mut handle.stdin, payload);
        }
    }

    pub fn seed_cookies(&self, cookie_header: &str, force_overwrite: bool) {
        let sanitized = if cookie_header.is_empty() {
            if force_overwrite {
                return;
            }
            String::new()
        } else if has_invalid_cookie_chars(cookie_header) {
            let rebuilt = parse_cookie_header(cookie_header)
                .into_iter()
                .map(|c| format!("{}={}", c.name, c.value))
                .collect::<Vec<_>>()
                .join("; ");
            if rebuilt.is_empty() && force_overwrite {
                return;
            }
            rebuilt
        } else {
            cookie_header.to_string()
        };
        self.send_cmd(&serde_json::json!({
            "cmd": "seedCookies",
            "cookieHeader": sanitized,
            "forceOverwrite": force_overwrite,
        }));
    }

    pub fn clear_cookies(&self) {
        self.send_cmd(&serde_json::json!({ "cmd": "clearCookies" }));
    }

    pub fn load_and_play(
        &self,
        generation: u64,
        video_id: &str,
        volume: f32,
        muted: bool,
        eq: &EqSettings,
    ) {
        if video_id.as_bytes().contains(&0) {
            let cb_ctx = {
                let guard = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
                guard.as_ref().map(|h| Arc::clone(&h.cb_ctx))
            };
            if let Some(cb_ctx) = cb_ctx
                && cb_ctx.active.load(Ordering::Acquire)
            {
                (cb_ctx.on_event)(WebKitBridgeEvent::Playback(WebKitPlayerEvent {
                    event_type: WebKitEventType::Error,
                    generation,
                    video_id: video_id.trim().to_string(),
                    status: WebKitPlaybackStatus::Error,
                    position_secs: 0.0,
                    duration_secs: 0.0,
                    codec: None,
                    bitrate_kbps: None,
                    error: Some("Invalid video ID (contains NUL byte)".to_string()),
                }));
            }
            return;
        }
        let eq_json = serialize_eq_for_webkit(eq);
        let clamped_vol = if volume.is_finite() {
            volume.clamp(0.0, 1.0)
        } else {
            1.0
        };
        self.send_cmd(&serde_json::json!({
            "cmd": "loadAndPlay",
            "generation": generation,
            "videoId": video_id,
            "volume": clamped_vol,
            "muted": muted,
            "eqJson": eq_json,
        }));
    }

    pub fn play(&self) {
        self.send_cmd(&serde_json::json!({ "cmd": "play" }));
    }

    pub fn pause(&self) {
        self.send_cmd(&serde_json::json!({ "cmd": "pause" }));
    }

    pub fn stop(&self) {
        self.send_cmd(&serde_json::json!({ "cmd": "stop" }));
    }

    pub fn seek(&self, secs: f64) {
        let clamped = sanitize_non_negative_secs(secs);
        self.send_cmd(&serde_json::json!({
            "cmd": "seek",
            "seconds": clamped,
        }));
    }

    pub fn set_volume(&self, vol: f32) {
        let clamped = if vol.is_finite() {
            vol.clamp(0.0, 1.0)
        } else {
            1.0
        };
        self.send_cmd(&serde_json::json!({
            "cmd": "setVolume",
            "volume": clamped,
        }));
    }

    pub fn set_muted(&self, muted: bool) {
        self.send_cmd(&serde_json::json!({
            "cmd": "setMuted",
            "muted": muted,
        }));
    }

    pub fn set_eq(&self, eq: &EqSettings) {
        let eq_json = serialize_eq_for_webkit(eq);
        self.send_cmd(&serde_json::json!({
            "cmd": "setEq",
            "eqJson": eq_json,
        }));
    }

    pub fn open_login_window(&self) {
        self.send_cmd(&serde_json::json!({ "cmd": "openLoginWindow" }));
    }

    pub fn prewarm(&self) {
        self.send_cmd(&serde_json::json!({ "cmd": "prewarm" }));
    }

    pub fn prebuffer(&self, video_id: &str) {
        let trimmed = video_id.trim();
        if !is_valid_webkit_video_id(trimmed) {
            return;
        }
        self.send_cmd(&serde_json::json!({
            "cmd": "prebuffer",
            "videoId": trimmed,
        }));
    }

    pub fn shutdown(&self) {
        let handle = {
            let mut guard = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
            guard.take()
        };
        if let Some(mut handle) = handle {
            handle.cb_ctx.active.store(false, Ordering::Release);
            linux_helper::send_json(&mut handle.stdin, &serde_json::json!({ "cmd": "shutdown" }));
            drop(handle.stdin);
            let _ = std::thread::Builder::new()
                .name("muzak-webkit-reap".to_string())
                .spawn(move || {
                    for _ in 0..20 {
                        if matches!(handle.child.try_wait(), Ok(Some(_))) {
                            return;
                        }
                        std::thread::sleep(std::time::Duration::from_millis(25));
                    }
                    let _ = handle.child.kill();
                    let _ = handle.child.wait();
                });
        }
    }
}

#[cfg(not(any(target_os = "macos", all(target_os = "linux", muzak_linux_webkit))))]
impl WebKitYtmPlayer {
    pub fn new<F>(_on_event: F) -> Result<Self, String>
    where
        F: Fn(WebKitBridgeEvent) + Send + Sync + 'static,
    {
        Err("WebKit player is only supported on macOS".to_string())
    }

    pub fn seed_cookies(&self, _cookie_header: &str, _force_overwrite: bool) {}

    pub fn clear_cookies(&self) {}

    pub fn load_and_play(
        &self,
        _generation: u64,
        _video_id: &str,
        _volume: f32,
        _muted: bool,
        _eq: &EqSettings,
    ) {
    }

    pub fn play(&self) {}

    pub fn pause(&self) {}

    pub fn stop(&self) {}

    pub fn seek(&self, _secs: f64) {}

    pub fn set_volume(&self, _vol: f32) {}

    pub fn set_muted(&self, _muted: bool) {}

    pub fn set_eq(&self, _eq: &EqSettings) {}

    pub fn open_login_window(&self) {}

    pub fn prewarm(&self) {}

    pub fn prebuffer(&self, _video_id: &str) {}

    pub fn shutdown(&self) {}
}

impl Drop for WebKitYtmPlayer {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::eq::{EQ_MAX_DB, EQ_MIN_DB, EqPreset};

    #[test]
    fn parse_state_event_with_codec_and_bitrate() {
        let raw = r#"{
            "type": "state",
            "generation": 42,
            "videoId": "dQw4w9WgXcQ",
            "status": "playing",
            "positionSecs": 12.5,
            "durationSecs": 213.25,
            "codec": "WebKit · Opus",
            "bitrateKbps": 160,
            "error": null
        }"#;
        let event = parse_webkit_event_json(raw).expect("valid state event");
        assert_eq!(event.event_type, WebKitEventType::State);
        assert_eq!(event.generation, 42);
        assert_eq!(event.video_id, "dQw4w9WgXcQ");
        assert_eq!(event.status, WebKitPlaybackStatus::Playing);
        assert!((event.position_secs - 12.5).abs() < 1e-9);
        assert!((event.duration_secs - 213.25).abs() < 1e-9);
        assert_eq!(event.codec.as_deref(), Some("WebKit · Opus"));
        assert_eq!(event.bitrate_kbps, Some(160));
        assert_eq!(event.error, None);
    }

    #[test]
    fn parse_ended_and_error_events() {
        let ended_raw = r#"{
            "type": "ended",
            "generation": 7,
            "videoId": "abc12345678",
            "status": "ended",
            "positionSecs": 180.0,
            "durationSecs": 180.0,
            "codec": "WebKit · AAC",
            "bitrateKbps": 128,
            "error": null
        }"#;
        let ended = parse_webkit_event_json(ended_raw).expect("valid ended event");
        assert_eq!(ended.event_type, WebKitEventType::Ended);
        assert_eq!(ended.status, WebKitPlaybackStatus::Ended);
        assert_eq!(ended.codec.as_deref(), Some("WebKit · AAC"));
        assert_eq!(ended.bitrate_kbps, Some(128));

        let err_raw = r#"{
            "type": "error",
            "generation": 8,
            "videoId": "badVideo123",
            "status": "error",
            "positionSecs": 0,
            "durationSecs": 0,
            "codec": "",
            "bitrateKbps": null,
            "error": "YouTube player error code 150"
        }"#;
        let err = parse_webkit_event_json(err_raw).expect("valid error event");
        assert_eq!(err.event_type, WebKitEventType::Error);
        assert_eq!(err.status, WebKitPlaybackStatus::Error);
        assert_eq!(err.codec, None);
        assert_eq!(err.bitrate_kbps, None);
        assert_eq!(err.error.as_deref(), Some("YouTube player error code 150"));
    }

    #[test]
    fn parse_clamps_negative_and_non_finite_times() {
        let raw = r#"{
            "type": "state",
            "generation": 1,
            "videoId": "v1",
            "status": "buffering",
            "positionSecs": -15.5,
            "durationSecs": -0.001,
            "bitrateKbps": 0
        }"#;
        let event = parse_webkit_event_json(raw).expect("valid event with negative times");
        assert_eq!(event.position_secs, 0.0);
        assert_eq!(event.duration_secs, 0.0);
        assert_eq!(event.bitrate_kbps, None);

        assert_eq!(sanitize_non_negative_secs(f64::NAN), 0.0);
        assert_eq!(sanitize_non_negative_secs(f64::INFINITY), 0.0);
        assert_eq!(sanitize_non_negative_secs(f64::NEG_INFINITY), 0.0);
        assert_eq!(sanitize_non_negative_secs(-4.2), 0.0);
        assert_eq!(sanitize_non_negative_secs(9.5), 9.5);
    }

    #[test]
    fn parse_rejects_invalid_or_incomplete_json() {
        assert!(parse_webkit_event_json("not json").is_err());
        assert!(parse_webkit_event_json("[]").is_err());
        assert!(parse_webkit_event_json(r#"{"generation":1}"#).is_err());
        assert!(parse_webkit_event_json(r#"{"type":"state"}"#).is_err());
        assert!(parse_webkit_event_json(r#"{"type":"unknown","generation":1}"#).is_err());
        assert!(
            parse_webkit_event_json(r#"{"type":"state","generation":1,"status":"bogus"}"#).is_err()
        );
    }

    #[test]
    fn parse_cookie_header_domains_and_edge_cases() {
        let header = concat!(
            "  SAPISID=abc123 ; ",
            "__Secure-3PAPISID=tok==end; ",
            "__Host-GAPS=host_val=123; ",
            "emptyval=; ",
            "=emptyname; ",
            "noequals; ",
            "BAD\rNAME=val; ",
            "BADVAL=foo\nbar; ",
            "NULVAL=foo\0bar; ",
            "SID=xyz789  "
        );
        let cookies = parse_cookie_header(header);
        assert_eq!(cookies.len(), 4);

        assert_eq!(
            cookies[0],
            ParsedCookie {
                name: "SAPISID".to_string(),
                value: "abc123".to_string(),
            }
        );
        assert_eq!(
            cookies[1],
            ParsedCookie {
                name: "__Secure-3PAPISID".to_string(),
                value: "tok==end".to_string(),
            }
        );
        assert_eq!(
            cookies[2],
            ParsedCookie {
                name: "__Host-GAPS".to_string(),
                value: "host_val=123".to_string(),
            }
        );
        assert_eq!(
            cookies[3],
            ParsedCookie {
                name: "SID".to_string(),
                value: "xyz789".to_string(),
            }
        );
    }

    #[test]
    fn serialize_eq_for_webkit_handles_disabled_presets_and_clamping() {
        let disabled = EqSettings::default();
        let disabled_val: Value =
            serde_json::from_str(&serialize_eq_for_webkit(&disabled)).expect("valid json");
        assert_eq!(disabled_val["enabled"], Value::Bool(false));
        assert_eq!(disabled_val["preampDb"].as_f64(), Some(0.0));
        assert_eq!(disabled_val["bands"].as_array().map(Vec::len), Some(10));

        let mut bass = EqSettings::default();
        bass.apply_preset(EqPreset::BassBoost);
        let bass_val: Value =
            serde_json::from_str(&serialize_eq_for_webkit(&bass)).expect("valid json");
        assert_eq!(bass_val["enabled"], Value::Bool(true));
        let bands = bass_val["bands"].as_array().expect("bands array");
        assert_eq!(bands.len(), 10);
        assert!((bands[0].as_f64().unwrap() - 5.5).abs() < 1e-5);
        assert!((bands[1].as_f64().unwrap() - 6.0).abs() < 1e-5);

        let extreme = EqSettings {
            enabled: true,
            preset: EqPreset::Custom,
            bands: [
                50.0,
                -50.0,
                f32::NAN,
                f32::INFINITY,
                f32::NEG_INFINITY,
                3.5,
                -3.5,
                0.0,
                12.0,
                -12.0,
            ],
            preamp_db: 99.0,
        };
        let extreme_val: Value =
            serde_json::from_str(&serialize_eq_for_webkit(&extreme)).expect("valid json");
        assert_eq!(extreme_val["enabled"], Value::Bool(true));
        assert!((extreme_val["preampDb"].as_f64().unwrap() - f64::from(EQ_MAX_DB)).abs() < 1e-5);
        let ext_bands = extreme_val["bands"].as_array().expect("bands array");
        assert!((ext_bands[0].as_f64().unwrap() - f64::from(EQ_MAX_DB)).abs() < 1e-5);
        assert!((ext_bands[1].as_f64().unwrap() - f64::from(EQ_MIN_DB)).abs() < 1e-5);
        assert_eq!(ext_bands[2].as_f64(), Some(0.0));
        assert_eq!(ext_bands[3].as_f64(), Some(0.0));
        assert_eq!(ext_bands[4].as_f64(), Some(0.0));
    }

    #[test]
    fn parse_bridge_event_cookies_variants() {
        let login_raw = r#"{
            "type": "cookies",
            "cookieHeader": "  SAPISID=tok1; SID=tok2  ",
            "fromLogin": true
        }"#;
        let login_event = parse_webkit_bridge_event_json(login_raw).expect("valid login cookies");
        assert_eq!(
            login_event,
            WebKitBridgeEvent::Cookies(WebKitSyncedCookies {
                cookie_header: "SAPISID=tok1; SID=tok2".to_string(),
                from_login: true,
            })
        );

        let background_raw = r#"{
            "type": "cookies",
            "cookieHeader": "SAPISID=tok3; SID=tok4",
            "fromLogin": false
        }"#;
        let background_event =
            parse_webkit_bridge_event_json(background_raw).expect("valid background cookies");
        assert_eq!(
            background_event,
            WebKitBridgeEvent::Cookies(WebKitSyncedCookies {
                cookie_header: "SAPISID=tok3; SID=tok4".to_string(),
                from_login: false,
            })
        );

        let omitted_raw = r#"{
            "type": "cookies",
            "cookieHeader": "SAPISID=tok5; SID=tok6"
        }"#;
        let omitted_event =
            parse_webkit_bridge_event_json(omitted_raw).expect("valid cookies without fromLogin");
        assert_eq!(
            omitted_event,
            WebKitBridgeEvent::Cookies(WebKitSyncedCookies {
                cookie_header: "SAPISID=tok5; SID=tok6".to_string(),
                from_login: false,
            })
        );

        let null_from_login_raw = r#"{
            "type": "cookies",
            "cookieHeader": "SAPISID=tok7; SID=tok8",
            "fromLogin": null
        }"#;
        let null_event = parse_webkit_bridge_event_json(null_from_login_raw)
            .expect("valid cookies with null fromLogin");
        assert_eq!(
            null_event,
            WebKitBridgeEvent::Cookies(WebKitSyncedCookies {
                cookie_header: "SAPISID=tok7; SID=tok8".to_string(),
                from_login: false,
            })
        );
    }

    #[test]
    fn parse_bridge_event_delegates_playback_events() {
        let raw = r#"{
            "type": "state",
            "generation": 11,
            "videoId": "dQw4w9WgXcQ",
            "status": "playing",
            "positionSecs": 4.5,
            "durationSecs": 120.0,
            "codec": "WebKit · Opus",
            "bitrateKbps": 160,
            "error": null
        }"#;
        let bridge_event =
            parse_webkit_bridge_event_json(raw).expect("valid playback bridge event");
        let direct_event = parse_webkit_event_json(raw).expect("valid direct playback event");
        assert_eq!(bridge_event, WebKitBridgeEvent::Playback(direct_event));
    }

    #[test]
    fn parse_bridge_event_rejects_invalid_cookies_without_leaking_values() {
        let secret = "SUPER_SECRET_COOKIE_TOKEN_98765";

        let missing = parse_webkit_bridge_event_json(r#"{"type":"cookies"}"#);
        assert!(missing.is_err());

        let empty = parse_webkit_bridge_event_json(r#"{"type":"cookies","cookieHeader":""}"#);
        assert!(empty.is_err());

        let whitespace =
            parse_webkit_bridge_event_json(r#"{"type":"cookies","cookieHeader":"   "}"#);
        assert!(whitespace.is_err());

        let non_string = parse_webkit_bridge_event_json(r#"{"type":"cookies","cookieHeader":123}"#);
        assert!(non_string.is_err());

        let ctrl_json =
            format!(r#"{{"type":"cookies","cookieHeader":"SAPISID={secret}\r\nSID=abc"}}"#);
        let ctrl_err = parse_webkit_bridge_event_json(&ctrl_json).expect_err("reject CRLF");
        assert!(
            !ctrl_err.contains(secret),
            "error leaked cookie value: {ctrl_err}"
        );

        let nul_json = format!(r#"{{"type":"cookies","cookieHeader":"SAPISID={secret}\u0000"}}"#);
        let nul_err = parse_webkit_bridge_event_json(&nul_json).expect_err("reject NUL");
        assert!(
            !nul_err.contains(secret),
            "error leaked cookie value: {nul_err}"
        );

        let bad_from_login_json =
            format!(r#"{{"type":"cookies","cookieHeader":"SAPISID={secret}","fromLogin":"yes"}}"#);
        let bad_from_login_err = parse_webkit_bridge_event_json(&bad_from_login_json)
            .expect_err("reject non-bool fromLogin");
        assert!(
            !bad_from_login_err.contains(secret),
            "error leaked cookie value: {bad_from_login_err}"
        );
    }

    #[test]
    fn synced_cookies_debug_redacts_cookie_header() {
        let secret = "SENSITIVE_SAPISID_VALUE_XYZ";
        let synced = WebKitSyncedCookies {
            cookie_header: format!("SAPISID={secret}; SID=another_secret"),
            from_login: true,
        };
        let direct_debug = format!("{synced:?}");
        assert!(direct_debug.contains("<redacted>"));
        assert!(!direct_debug.contains(secret));
        assert!(!direct_debug.contains("another_secret"));

        let enum_debug = format!("{:?}", WebKitBridgeEvent::Cookies(synced));
        assert!(enum_debug.contains("<redacted>"));
        assert!(!enum_debug.contains(secret));
        assert!(!enum_debug.contains("another_secret"));
    }

    #[test]
    fn valid_webkit_video_id_checks_length_chars_and_trimming() {
        assert!(is_valid_webkit_video_id("dQw4w9WgXcQ"));
        assert!(is_valid_webkit_video_id("  a_b-C_9  "));
        assert!(is_valid_webkit_video_id("a"));
        assert!(is_valid_webkit_video_id(&"A".repeat(64)));

        assert!(!is_valid_webkit_video_id(""));
        assert!(!is_valid_webkit_video_id("   \t\n  "));
        assert!(!is_valid_webkit_video_id(&"a".repeat(65)));
        assert!(!is_valid_webkit_video_id("abc def"));
        assert!(!is_valid_webkit_video_id("abc/def"));
        assert!(!is_valid_webkit_video_id("abc?v=1"));
        assert!(!is_valid_webkit_video_id("abc&x=1"));
        assert!(!is_valid_webkit_video_id("abc\0def"));
        assert!(!is_valid_webkit_video_id("héllo"));
    }

    #[test]
    fn parsers_reject_internal_standby_prebuffer_events() {
        let ready_raw = r#"{
            "type": "prebufferReady",
            "videoId": "dQw4w9WgXcQ",
            "seq": 3,
            "generation": 1
        }"#;
        assert!(parse_webkit_event_json(ready_raw).is_err());
        assert!(parse_webkit_bridge_event_json(ready_raw).is_err());

        let error_raw = r#"{
            "type": "prebufferError",
            "videoId": "dQw4w9WgXcQ",
            "seq": 4,
            "reason": "timeout",
            "generation": 1
        }"#;
        assert!(parse_webkit_event_json(error_raw).is_err());
        assert!(parse_webkit_bridge_event_json(error_raw).is_err());
    }
}
