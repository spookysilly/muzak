use std::ffi::{CStr, CString, c_char};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::slice;

use crate::rpc::{
    call_global_json, get_global_runtime, init_global, serialize_error_envelope,
    serialize_ok_envelope, shutdown_global,
};
use crate::spotify_stream::{PCM_READ_ERROR, read_active_spotify_pcm};

#[allow(unsafe_code)]
fn catch_ffi_string<F>(panic_msg: &str, f: F) -> *mut c_char
where
    F: FnOnce() -> String,
{
    match catch_unwind(AssertUnwindSafe(|| into_c_string(f()))) {
        Ok(ptr) => ptr,
        Err(_) => catch_unwind(AssertUnwindSafe(|| {
            into_c_string(serialize_error_envelope(panic_msg))
        }))
        .unwrap_or(std::ptr::null_mut()),
    }
}

#[allow(unsafe_code)]
fn into_c_string(text: String) -> *mut c_char {
    let c_string = match CString::new(text) {
        Ok(cs) => cs,
        Err(err) => {
            let sanitized: Vec<u8> = err
                .into_vec()
                .into_iter()
                .filter(|&b| b != 0)
                .collect();
            CString::new(sanitized)
                .unwrap_or_else(|_| CString::new(r#"{"ok":false,"error":"FFI string error"}"#).expect("static JSON has no NUL"))
        }
    };
    c_string.into_raw()
}

#[allow(unsafe_code)]
fn c_ptr_to_str<'a>(ptr: *const c_char, name: &str) -> Result<&'a str, String> {
    if ptr.is_null() {
        return Err(format!("{name} pointer was null."));
    }
    // SAFETY: Caller passes a valid NUL-terminated C string pointer (null checked above).
    let c_str = unsafe { CStr::from_ptr(ptr) };
    c_str
        .to_str()
        .map_err(|err| format!("{name} is not valid UTF-8: {err}"))
}

#[allow(unsafe_code)]
fn optional_c_ptr_to_str<'a>(ptr: *const c_char, name: &str) -> Result<Option<&'a str>, String> {
    if ptr.is_null() {
        return Ok(None);
    }
    c_ptr_to_str(ptr, name).map(Some)
}

/// # Safety
/// `data_dir` must be null or point to a valid NUL-terminated UTF-8 C string.
#[allow(unsafe_code)]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn muzak_ios_init(data_dir: *const c_char) -> *mut c_char {
    catch_ffi_string("Panic during muzak_ios_init.", || {
        let dir = match c_ptr_to_str(data_dir, "data_dir") {
            Ok(dir) => dir,
            Err(err) => return serialize_error_envelope(&err),
        };
        match init_global(dir) {
            Ok(status) => serialize_ok_envelope(&status),
            Err(err) => serialize_error_envelope(&err),
        }
    })
}

/// # Safety
/// `req_json` must be null or point to a valid NUL-terminated UTF-8 C string.
#[allow(unsafe_code)]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn muzak_ios_call(req_json: *const c_char) -> *mut c_char {
    catch_ffi_string("Panic during muzak_ios_call.", || {
        let req = match c_ptr_to_str(req_json, "req_json") {
            Ok(req) => req,
            Err(err) => return serialize_error_envelope(&err),
        };
        call_global_json(req)
    })
}

/// # Safety
/// `ptr` must be null or a pointer previously returned by a `muzak_ios_*` function and not yet freed.
#[allow(unsafe_code)]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn muzak_ios_free_string(ptr: *mut c_char) {
    if ptr.is_null() {
        return;
    }
    let _ = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: Pointer must have been returned by one of the muzak_ios_* C string functions.
        let _ = unsafe { CString::from_raw(ptr) };
    }));
}

#[allow(unsafe_code)]
#[unsafe(no_mangle)]
pub extern "C" fn muzak_ios_shutdown() {
    let _ = catch_unwind(AssertUnwindSafe(shutdown_global));
}

/// # Safety
/// `track_id` and `quality` must be null or point to valid NUL-terminated UTF-8 C strings.
#[allow(unsafe_code)]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn muzak_ios_spotify_load(
    track_id: *const c_char,
    quality: *const c_char,
    start_position_ms: u32,
) -> *mut c_char {
    catch_ffi_string("Panic during muzak_ios_spotify_load.", || {
        let track_id_str = match c_ptr_to_str(track_id, "track_id") {
            Ok(s) => s,
            Err(err) => return serialize_error_envelope(&err),
        };
        let quality_str = match optional_c_ptr_to_str(quality, "quality") {
            Ok(s) => s,
            Err(err) => return serialize_error_envelope(&err),
        };
        let runtime = match get_global_runtime() {
            Ok(rt) => rt,
            Err(err) => return serialize_error_envelope(&err),
        };
        match runtime.spotify_load(track_id_str, quality_str, start_position_ms) {
            Ok(info) => serialize_ok_envelope(&info),
            Err(err) => serialize_error_envelope(&err),
        }
    })
}

/// # Safety
/// When `max_samples > 0`, `out_buf` must be null or point to writable, properly aligned memory
/// for at least `max_samples` `f32` values.
#[allow(unsafe_code)]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn muzak_ios_spotify_read_pcm(out_buf: *mut f32, max_samples: usize) -> i32 {
    let result = catch_unwind(AssertUnwindSafe(|| {
        if max_samples == 0 {
            return 0;
        }
        let max_slice_len = (isize::MAX as usize / std::mem::size_of::<f32>())
            .min(i32::MAX as usize);
        if out_buf.is_null() || !out_buf.is_aligned() || max_samples > max_slice_len {
            return PCM_READ_ERROR;
        }
        // SAFETY: out_buf is non-null, aligned for f32, and max_samples fits within isize::MAX
        // bytes (all checked above); caller guarantees writable capacity for `max_samples` floats.
        let out_slice = unsafe { slice::from_raw_parts_mut(out_buf, max_samples) };
        read_active_spotify_pcm(out_slice)
    }));

    result.unwrap_or(PCM_READ_ERROR)
}

#[allow(unsafe_code)]
#[unsafe(no_mangle)]
pub extern "C" fn muzak_ios_spotify_seek(position_ms: u32) -> bool {
    let result = catch_unwind(AssertUnwindSafe(|| match get_global_runtime() {
        Ok(rt) => rt.spotify_seek(position_ms),
        Err(_) => false,
    }));

    result.unwrap_or(false)
}

#[allow(unsafe_code)]
#[unsafe(no_mangle)]
pub extern "C" fn muzak_ios_spotify_set_paused(paused: bool) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if let Ok(rt) = get_global_runtime() {
            rt.spotify_set_paused(paused);
        }
    }));
}

#[allow(unsafe_code)]
#[unsafe(no_mangle)]
pub extern "C" fn muzak_ios_spotify_stop() {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if let Ok(rt) = get_global_runtime() {
            rt.spotify_stop();
        }
    }));
}

#[allow(unsafe_code)]
#[unsafe(no_mangle)]
pub extern "C" fn muzak_ios_spotify_duration_ms() -> u32 {
    let result = catch_unwind(AssertUnwindSafe(|| match get_global_runtime() {
        Ok(rt) => rt.spotify_duration_ms(),
        Err(_) => 0,
    }));

    result.unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spotify_stream::PCM_READ_EOF;
    use serde_json::Value;
    use std::fs;
    use std::ptr;
    use std::sync::{Mutex, PoisonError};
    use std::time::{SystemTime, UNIX_EPOCH};

    static FFI_TEST_GUARD: Mutex<()> = Mutex::new(());

    #[allow(unsafe_code)]
    fn take_c_string(ptr: *mut c_char) -> Value {
        assert!(!ptr.is_null(), "FFI returned null string pointer");
        let text = unsafe { CStr::from_ptr(ptr) }
            .to_str()
            .expect("FFI returned valid UTF-8")
            .to_string();
        unsafe { muzak_ios_free_string(ptr) };
        serde_json::from_str(&text).expect("FFI returned valid JSON envelope")
    }

    #[test]
    #[allow(unsafe_code)]
    fn ffi_null_pointers_and_uninitialized_calls_are_safe() {
        let _guard = FFI_TEST_GUARD
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        muzak_ios_shutdown();

        // Freeing null is a safe no-op.
        unsafe { muzak_ios_free_string(ptr::null_mut()) };

        // Null inputs return JSON error envelopes without crashing.
        let init_null = take_c_string(unsafe { muzak_ios_init(ptr::null()) });
        assert_eq!(init_null["ok"], false);
        assert!(init_null["error"].as_str().unwrap_or("").contains("null"));

        let call_null = take_c_string(unsafe { muzak_ios_call(ptr::null()) });
        assert_eq!(call_null["ok"], false);
        assert!(call_null["error"].as_str().unwrap_or("").contains("null"));

        let sp_load_null =
            take_c_string(unsafe { muzak_ios_spotify_load(ptr::null(), ptr::null(), 0) });
        assert_eq!(sp_load_null["ok"], false);

        // Uninitialized call returns error envelope.
        let req = CString::new(r#"{"method":"auth_status"}"#).expect("cstring");
        let uninit_resp = take_c_string(unsafe { muzak_ios_call(req.as_ptr()) });
        assert_eq!(uninit_resp["ok"], false);
        assert!(
            uninit_resp["error"]
                .as_str()
                .unwrap_or("")
                .contains("not initialized")
        );

        // Spotify PCM safety with null, misaligned, oversized, zero length, and uninitialized state.
        assert_eq!(
            unsafe { muzak_ios_spotify_read_pcm(ptr::null_mut(), 128) },
            PCM_READ_ERROR
        );
        let mut raw_bytes = [0u8; 16];
        let unaligned_ptr = unsafe { raw_bytes.as_mut_ptr().add(1).cast::<f32>() };
        assert_eq!(
            unsafe { muzak_ios_spotify_read_pcm(unaligned_ptr, 2) },
            PCM_READ_ERROR
        );
        let mut buf = [0.0f32; 8];
        assert_eq!(
            unsafe { muzak_ios_spotify_read_pcm(buf.as_mut_ptr(), (i32::MAX as usize) + 1) },
            PCM_READ_ERROR
        );
        assert_eq!(
            unsafe { muzak_ios_spotify_read_pcm(buf.as_mut_ptr(), 0) },
            0
        );
        assert_eq!(
            unsafe { muzak_ios_spotify_read_pcm(buf.as_mut_ptr(), buf.len()) },
            PCM_READ_EOF
        );
        assert!(!muzak_ios_spotify_seek(1000));
        assert_eq!(muzak_ios_spotify_duration_ms(), 0);
        muzak_ios_spotify_set_paused(true);
        muzak_ios_spotify_stop();
    }

    #[test]
    #[allow(unsafe_code)]
    fn ffi_full_lifecycle_init_call_free_shutdown() {
        let _guard = FFI_TEST_GUARD
            .lock()
            .unwrap_or_else(PoisonError::into_inner);

        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "muzak-ios-ffi-lifecycle-{}-{nanos}",
            std::process::id()
        ));
        let dir_c = CString::new(dir.to_string_lossy().as_ref()).expect("dir cstring");

        let init_resp = take_c_string(unsafe { muzak_ios_init(dir_c.as_ptr()) });
        assert_eq!(init_resp["ok"], true);
        assert_eq!(init_resp["result"]["ytm"]["authenticated"], false);
        assert_eq!(init_resp["result"]["spotify"]["authenticated"], false);

        let eq_req = CString::new(r#"{"method":"get_eq"}"#).expect("eq req");
        let eq_resp = take_c_string(unsafe { muzak_ios_call(eq_req.as_ptr()) });
        assert_eq!(eq_resp["ok"], true);
        assert_eq!(eq_resp["result"]["preset"], "flat");

        let bad_req = CString::new(r#"{"method":"unknown_rpc"}"#).expect("bad req");
        let bad_resp = take_c_string(unsafe { muzak_ios_call(bad_req.as_ptr()) });
        assert_eq!(bad_resp["ok"], false);

        let sp_id = CString::new("4cOdK2wGLETKBW3PvgPWqT").expect("sp id");
        let sp_load_resp =
            take_c_string(unsafe { muzak_ios_spotify_load(sp_id.as_ptr(), ptr::null(), 0) });
        assert_eq!(sp_load_resp["ok"], false);

        muzak_ios_shutdown();

        let after_shutdown = take_c_string(unsafe { muzak_ios_call(eq_req.as_ptr()) });
        assert_eq!(after_shutdown["ok"], false);

        let _ = fs::remove_dir_all(&dir);
    }
}
