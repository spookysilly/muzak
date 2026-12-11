use std::fmt::Write as _;
use std::fs;
use std::io::{ErrorKind, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use sha1::{Digest, Sha1};

use crate::models::AuthCredentials;

/// `$HOME/.config/youtube-rune` (or `./.config/youtube-rune` without HOME).
pub fn config_dir() -> PathBuf {
    let home = std::env::var_os("HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    home.join(".config").join("youtube-rune")
}

pub fn config_path() -> PathBuf {
    config_path_in(&config_dir())
}

pub fn config_path_in(dir: &Path) -> PathBuf {
    dir.join("auth.json")
}

pub fn normalize_auth_user(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    if !trimmed.is_empty() && trimmed.bytes().all(|b| b.is_ascii_digit()) {
        Some(trimmed)
    } else {
        None
    }
}

pub fn load_credentials() -> Option<AuthCredentials> {
    load_credentials_from(&config_path())
}

pub fn load_auth_from(dir: &Path) -> Option<AuthCredentials> {
    load_credentials_from(&config_path_in(dir))
}

pub fn load_credentials_from(path: &Path) -> Option<AuthCredentials> {
    let raw = fs::read_to_string(path).ok()?;
    let mut creds: AuthCredentials = serde_json::from_str(&raw).ok()?;
    creds.cookie = validate_cookie(&creds.cookie).ok()?;
    creds.auth_user = creds
        .auth_user
        .as_deref()
        .and_then(normalize_auth_user)
        .map(ToOwned::to_owned);
    Some(creds)
}

pub fn save_credentials(creds: &AuthCredentials) -> Result<(), String> {
    save_credentials_to(&config_path(), creds)
}

pub fn save_auth_to(dir: &Path, creds: &AuthCredentials) -> Result<(), String> {
    save_credentials_to(&config_path_in(dir), creds)
}

pub fn save_credentials_to(path: &Path, creds: &AuthCredentials) -> Result<(), String> {
    let json = serde_json::to_string_pretty(creds)
        .map_err(|err| format!("Failed to serialize credentials: {err}"))?;
    write_private_file_atomic(path, json.as_bytes())
}

/// Creates the parent directory (0700), then writes `bytes` to a fresh 0600
/// temp file, syncs it and renames it over `path`.
pub(crate) fn write_private_file_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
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

    static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);
    let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp_path = path.with_extension(format!("tmp.{}.{seq}", std::process::id()));

    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(&tmp_path)
        .map_err(|err| format!("Failed to open {}: {err}", tmp_path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(0o600))
            .map_err(|err| {
                let _ = fs::remove_file(&tmp_path);
                format!("Failed to set permissions on {}: {err}", tmp_path.display())
            })?;
    }
    if let Err(err) = file.write_all(bytes).and_then(|()| file.sync_all()) {
        drop(file);
        let _ = fs::remove_file(&tmp_path);
        return Err(format!("Failed to write {}: {err}", tmp_path.display()));
    }
    drop(file);

    if let Err(err) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!("Failed to commit {}: {err}", path.display()));
    }

    Ok(())
}

/// Removes `path`, treating a missing file as success.
pub(crate) fn remove_file_if_exists(path: &Path) -> Result<(), String> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
        Err(err) => Err(format!("Failed to remove {}: {err}", path.display())),
    }
}

pub fn clear_credentials() -> Result<(), String> {
    clear_credentials_at(&config_path())
}

pub fn clear_auth_in(dir: &Path) -> Result<(), String> {
    clear_credentials_at(&config_path_in(dir))
}

pub fn clear_credentials_at(path: &Path) -> Result<(), String> {
    remove_file_if_exists(path)
}

struct ApiSidCookies {
    sapisid: Option<String>,
    secure_1p: Option<String>,
    secure_3p: Option<String>,
}

fn parse_apisid_cookies(cookie: &str) -> ApiSidCookies {
    let cleaned = strip_cookie_header_prefix(cookie);
    let mut sapisid: Option<String> = None;
    let mut secure_1p: Option<String> = None;
    let mut secure_3p: Option<String> = None;

    for segment in cleaned.split(';') {
        let Some((name, raw_value)) = segment.split_once('=') else {
            continue;
        };
        let key = name.trim();
        let value = raw_value
            .trim()
            .trim_matches(|c| c == '"' || c == '\'')
            .trim();
        if value.is_empty() {
            continue;
        }
        match key {
            "SAPISID" if sapisid.is_none() => sapisid = Some(value.to_string()),
            "__Secure-1PAPISID" if secure_1p.is_none() => secure_1p = Some(value.to_string()),
            "__Secure-3PAPISID" if secure_3p.is_none() => secure_3p = Some(value.to_string()),
            _ => {}
        }
    }

    ApiSidCookies {
        sapisid,
        secure_1p,
        secure_3p,
    }
}

pub fn extract_sapisid(cookie: &str) -> Option<String> {
    let parsed = parse_apisid_cookies(cookie);
    parsed.sapisid.or(parsed.secure_3p).or(parsed.secure_1p)
}

pub fn build_authorization_header(cookie: &str, origin: &str) -> Option<String> {
    let parsed = parse_apisid_cookies(cookie);
    let primary = parsed
        .sapisid
        .as_deref()
        .or(parsed.secure_3p.as_deref())
        .or(parsed.secure_1p.as_deref())?;

    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0);

    let mut parts = Vec::with_capacity(3);
    parts.push(format!(
        "SAPISIDHASH {ts}_{}",
        sapisid_sha1_hex(ts, primary, origin)
    ));
    if let Some(ref val) = parsed.secure_1p {
        parts.push(format!(
            "SAPISID1PHASH {ts}_{}",
            sapisid_sha1_hex(ts, val, origin)
        ));
    }
    if let Some(ref val) = parsed.secure_3p {
        parts.push(format!(
            "SAPISID3PHASH {ts}_{}",
            sapisid_sha1_hex(ts, val, origin)
        ));
    }

    Some(parts.join(" "))
}

fn sapisid_sha1_hex(ts: u64, value: &str, origin: &str) -> String {
    let mut hasher = Sha1::new();
    hasher.update(format!("{ts} {value} {origin}").as_bytes());
    let digest = hasher.finalize();

    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

pub fn validate_cookie(raw: &str) -> Result<String, String> {
    let stripped = strip_cookie_header_prefix(raw);
    let cleaned: String = stripped
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    let cleaned = cleaned.trim().to_string();

    if cleaned.is_empty() {
        return Err(cookie_help_message("Cookie input is empty."));
    }

    if cleaned.bytes().any(|b| !(0x20..=0x7e).contains(&b)) {
        return Err(cookie_help_message(
            "Cookie contains invalid or non-ASCII characters.",
        ));
    }

    if extract_sapisid(&cleaned).is_none() {
        return Err(cookie_help_message(
            "Missing required SAPISID / __Secure-3PAPISID / __Secure-1PAPISID cookie.",
        ));
    }

    Ok(cleaned)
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

fn cookie_help_message(reason: &str) -> String {
    format!(
        "{reason} To sign in, open https://music.youtube.com in your browser while signed in, \
         open DevTools -> Network, click any request to music.youtube.com, and copy the full \
         `Cookie` request header value."
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unique_test_dir(tag: &str) -> PathBuf {
        static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);
        let seq = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        std::env::temp_dir().join(format!(
            "muzak-core-auth-{tag}-{}-{nanos}-{seq}",
            std::process::id()
        ))
    }

    #[test]
    fn save_load_and_clear_auth_in_dir_round_trip() {
        let dir = unique_test_dir("roundtrip");
        let creds = AuthCredentials {
            cookie: "SAPISID=abc123/xyz; __Secure-3PAPISID=def456/uvw".to_string(),
            account_label: Some("listener@example.com".to_string()),
            auth_user: Some(" 1 ".to_string()),
        };

        save_auth_to(&dir, &creds).expect("save_auth_to should succeed");
        assert!(config_path_in(&dir).exists());

        let loaded = load_auth_from(&dir).expect("load_auth_from should return saved credentials");
        assert_eq!(loaded.cookie, creds.cookie);
        assert_eq!(loaded.account_label, creds.account_label);
        assert_eq!(loaded.auth_user.as_deref(), Some("1"));

        clear_auth_in(&dir).expect("clear_auth_in should remove auth file");
        clear_auth_in(&dir).expect("clear_auth_in should ignore missing file");
        assert!(load_auth_from(&dir).is_none());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_credentials_from_rejects_invalid_cookie_and_drops_non_numeric_auth_user() {
        let dir = unique_test_dir("validation");
        let path = config_path_in(&dir);

        let creds_bad_user = AuthCredentials {
            cookie: "Cookie: SAPISID=valid_token".to_string(),
            account_label: None,
            auth_user: Some("abc".to_string()),
        };
        save_credentials_to(&path, &creds_bad_user).expect("save_credentials_to should succeed");
        let loaded = load_credentials_from(&path).expect("valid SAPISID cookie should load");
        assert_eq!(loaded.cookie, "SAPISID=valid_token");
        assert_eq!(loaded.auth_user, None);

        let invalid_creds = AuthCredentials {
            cookie: "SID=missing_sapisid".to_string(),
            account_label: None,
            auth_user: Some("0".to_string()),
        };
        save_credentials_to(&path, &invalid_creds).expect("save_credentials_to should succeed");
        assert!(load_credentials_from(&path).is_none());

        let _ = fs::remove_dir_all(&dir);
    }
}
