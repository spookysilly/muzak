#![forbid(unsafe_code)]

use std::io::{ErrorKind, Read as _, Write as _};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use muzak_core::spotify::{default_spotify_client_id, spotify_oauth_scopes};
use serde::Serialize;
use sha2::{Digest as _, Sha256};
use url::Url;

pub const DEFAULT_SPOTIFY_REDIRECT_URI: &str = "http://127.0.0.1:8898/login";
pub const SPOTIFY_CALLBACK_SCHEME: &str = "muzak";
const SPOTIFY_CALLBACK_REDIRECT_BASE: &str = "muzak://spotify-callback";
const SPOTIFY_AUTHORIZE_URL: &str = "https://accounts.spotify.com/authorize";

const LISTENER_POLL_INTERVAL: Duration = Duration::from_millis(20);
const LISTENER_MAX_LIFETIME: Duration = Duration::from_secs(600);
const CONNECTION_IO_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_HTTP_REQUEST_BYTES: usize = 8192;

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SpotifyOAuthStartResult {
    pub auth_url: String,
    pub state: String,
    pub redirect_uri: String,
    pub callback_scheme: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedOAuthCallback {
    pub code: String,
    pub state: Option<String>,
}

struct LoopbackRedirector {
    stop: Arc<AtomicBool>,
    handle: JoinHandle<()>,
}

pub struct PendingSpotifyOAuth {
    pub client_id: String,
    pub redirect_uri: String,
    pub code_verifier: String,
    pub state: String,
    redirector: Option<LoopbackRedirector>,
}

impl PendingSpotifyOAuth {
    pub fn start(redirect_uri: Option<&str>) -> Result<(Self, SpotifyOAuthStartResult), String> {
        let resolved_redirect = redirect_uri
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(DEFAULT_SPOTIFY_REDIRECT_URI)
            .to_string();

        let parsed_redirect = Url::parse(&resolved_redirect).map_err(|err| {
            format!("Invalid Spotify redirect_uri '{resolved_redirect}': {err}")
        })?;

        let client_id = default_spotify_client_id().to_string();
        let scopes = spotify_oauth_scopes();
        let code_verifier = generate_pkce_verifier()?;
        let code_challenge = pkce_s256_challenge(&code_verifier);
        let state = generate_random_url_safe_token(24)?;

        let auth_url = build_spotify_authorize_url(
            &client_id,
            &resolved_redirect,
            scopes,
            &state,
            &code_challenge,
        )?;

        let redirector = spawn_loopback_redirector_if_applicable(&parsed_redirect)?;

        let result = SpotifyOAuthStartResult {
            auth_url,
            state: state.clone(),
            redirect_uri: resolved_redirect.clone(),
            callback_scheme: SPOTIFY_CALLBACK_SCHEME.to_string(),
        };

        let pending = Self {
            client_id,
            redirect_uri: resolved_redirect,
            code_verifier,
            state,
            redirector,
        };

        Ok((pending, result))
    }

    pub fn stop_listener(&mut self) {
        if let Some(redirector) = self.redirector.take() {
            redirector.stop.store(true, Ordering::SeqCst);
            let _ = redirector.handle.join();
        }
    }
}

impl Drop for PendingSpotifyOAuth {
    fn drop(&mut self) {
        self.stop_listener();
    }
}

pub fn generate_pkce_verifier() -> Result<String, String> {
    generate_random_url_safe_token(48)
}

pub fn generate_random_url_safe_token(num_bytes: usize) -> Result<String, String> {
    let mut bytes = vec![0u8; num_bytes];
    getrandom::fill(&mut bytes)
        .map_err(|err| format!("Failed to generate cryptographic random bytes: {err}"))?;
    Ok(URL_SAFE_NO_PAD.encode(&bytes))
}

pub fn pkce_s256_challenge(code_verifier: &str) -> String {
    let digest = Sha256::digest(code_verifier.as_bytes());
    URL_SAFE_NO_PAD.encode(digest)
}

pub fn build_spotify_authorize_url(
    client_id: &str,
    redirect_uri: &str,
    scopes: &[&str],
    state: &str,
    code_challenge: &str,
) -> Result<String, String> {
    let mut url = Url::parse(SPOTIFY_AUTHORIZE_URL)
        .map_err(|err| format!("Failed to parse Spotify authorize URL: {err}"))?;
    let scope_str = scopes.join(" ");
    url.query_pairs_mut()
        .append_pair("response_type", "code")
        .append_pair("client_id", client_id)
        .append_pair("redirect_uri", redirect_uri)
        .append_pair("scope", &scope_str)
        .append_pair("state", state)
        .append_pair("code_challenge_method", "S256")
        .append_pair("code_challenge", code_challenge);
    Ok(url.into())
}

pub fn parse_oauth_callback(
    callback_url: Option<&str>,
    raw_code: Option<&str>,
    raw_state: Option<&str>,
) -> Result<ParsedOAuthCallback, String> {
    let mut extracted_code: Option<String> = None;
    let mut extracted_state: Option<String> = None;

    if let Some(raw_url) = callback_url.map(str::trim).filter(|s| !s.is_empty()) {
        let parsed = Url::parse(raw_url)
            .map_err(|err| format!("Invalid Spotify OAuth callback_url '{raw_url}': {err}"))?;

        let mut oauth_error: Option<String> = None;
        let mut oauth_error_desc: Option<String> = None;

        for (key, value) in parsed.query_pairs() {
            let trimmed = value.trim();
            if trimmed.is_empty() {
                continue;
            }
            match key.as_ref() {
                "code" if extracted_code.is_none() => extracted_code = Some(trimmed.to_string()),
                "state" if extracted_state.is_none() => extracted_state = Some(trimmed.to_string()),
                "error" if oauth_error.is_none() => oauth_error = Some(trimmed.to_string()),
                "error_description" if oauth_error_desc.is_none() => {
                    oauth_error_desc = Some(trimmed.to_string());
                }
                _ => {}
            }
        }

        if let Some(err_code) = oauth_error {
            let msg = match oauth_error_desc {
                Some(desc) => format!("Spotify OAuth failed ({err_code}): {desc}"),
                None => format!("Spotify OAuth failed: {err_code}"),
            };
            return Err(msg);
        }
    }

    let code = extracted_code
        .or_else(|| {
            raw_code
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
        })
        .ok_or_else(|| {
            "Spotify OAuth callback is missing the authorization 'code' parameter.".to_string()
        })?;

    let state = extracted_state.or_else(|| {
        raw_state
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
    });

    Ok(ParsedOAuthCallback { code, state })
}

fn loopback_addr_for_redirect(url: &Url) -> Option<(SocketAddr, String)> {
    if !url.scheme().eq_ignore_ascii_case("http") {
        return None;
    }
    let ip = match url.host_str()? {
        "127.0.0.1" | "localhost" => IpAddr::V4(Ipv4Addr::LOCALHOST),
        host => {
            let parsed_ip: IpAddr = host.parse().ok()?;
            if !parsed_ip.is_loopback() {
                return None;
            }
            parsed_ip
        }
    };
    let port = url.port_or_known_default()?;
    let path = if url.path().is_empty() {
        "/".to_string()
    } else {
        url.path().to_string()
    };
    Some((SocketAddr::new(ip, port), path))
}

fn spawn_loopback_redirector_if_applicable(
    redirect_url: &Url,
) -> Result<Option<LoopbackRedirector>, String> {
    let Some((addr, expected_path)) = loopback_addr_for_redirect(redirect_url) else {
        return Ok(None);
    };

    let listener = TcpListener::bind(addr).map_err(|err| {
        format!("Failed to bind Spotify OAuth loopback listener on {addr}: {err}")
    })?;
    listener.set_nonblocking(true).map_err(|err| {
        format!("Failed to configure Spotify OAuth loopback listener on {addr}: {err}")
    })?;

    let stop = Arc::new(AtomicBool::new(false));
    let thread_stop = Arc::clone(&stop);
    let handle = thread::Builder::new()
        .name("muzak-spotify-oauth-redirector".to_string())
        .spawn(move || run_loopback_redirector(listener, &expected_path, &thread_stop))
        .map_err(|err| format!("Failed to spawn Spotify OAuth loopback listener thread: {err}"))?;

    Ok(Some(LoopbackRedirector { stop, handle }))
}

fn run_loopback_redirector(listener: TcpListener, expected_path: &str, stop_flag: &AtomicBool) {
    let deadline = Instant::now() + LISTENER_MAX_LIFETIME;
    while !stop_flag.load(Ordering::Acquire) && Instant::now() < deadline {
        match listener.accept() {
            Ok((stream, _)) => {
                if handle_loopback_connection(stream, expected_path) {
                    break;
                }
            }
            Err(err) if err.kind() == ErrorKind::WouldBlock => {
                thread::sleep(LISTENER_POLL_INTERVAL);
            }
            Err(_) => break,
        }
    }
}

fn build_callback_redirect_location(query: Option<&str>) -> String {
    let mut redirect =
        Url::parse(SPOTIFY_CALLBACK_REDIRECT_BASE).expect("static callback redirect base is valid");
    if let Some(raw_query) = query.filter(|q| !q.is_empty()) {
        let allowed_pairs: Vec<(String, String)> = url::form_urlencoded::parse(raw_query.as_bytes())
            .filter(|(key, _)| {
                matches!(
                    key.as_ref(),
                    "code" | "state" | "error" | "error_description"
                )
            })
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        if !allowed_pairs.is_empty() {
            let mut pairs = redirect.query_pairs_mut();
            for (key, value) in allowed_pairs {
                pairs.append_pair(&key, &value);
            }
        }
    }
    redirect.into()
}

fn handle_loopback_connection(mut stream: TcpStream, expected_path: &str) -> bool {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(CONNECTION_IO_TIMEOUT));
    let _ = stream.set_write_timeout(Some(CONNECTION_IO_TIMEOUT));

    let mut buf = [0u8; MAX_HTTP_REQUEST_BYTES];
    let mut total = 0usize;
    while total < buf.len() {
        match stream.read(&mut buf[total..]) {
            Ok(0) => break,
            Ok(n) => {
                total += n;
                if buf[..total].windows(4).any(|w| w == b"\r\n\r\n")
                    || buf[..total].windows(2).any(|w| w == b"\n\n")
                {
                    break;
                }
            }
            Err(_) => break,
        }
    }

    if total == 0 {
        return false;
    }

    let request = String::from_utf8_lossy(&buf[..total]);
    let request_line = request.lines().next().unwrap_or("");
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let target = parts.next().unwrap_or("");

    if !method.eq_ignore_ascii_case("GET") {
        let _ = stream.write_all(
            b"HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        );
        let _ = stream.flush();
        let _ = stream.shutdown(std::net::Shutdown::Write);
        return false;
    }

    let (path, query) = match target.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (target, None),
    };

    if path != expected_path {
        let _ = stream.write_all(
            b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        );
        let _ = stream.flush();
        let _ = stream.shutdown(std::net::Shutdown::Write);
        return false;
    }

    let location = build_callback_redirect_location(query);

    let response = format!(
        "HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    );
    let _ = stream.write_all(response.as_bytes());
    let _ = stream.flush();
    let _ = stream.shutdown(std::net::Shutdown::Write);
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pkce_verifier_is_64_url_safe_chars_and_random() {
        let v1 = generate_pkce_verifier().expect("verifier 1");
        let v2 = generate_pkce_verifier().expect("verifier 2");
        assert_eq!(v1.len(), 64);
        assert_eq!(v2.len(), 64);
        assert_ne!(v1, v2);
        assert!(
            v1.chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        );
    }

    #[test]
    fn pkce_s256_matches_rfc7636_test_vector() {
        // RFC 7636 Appendix B test vector.
        let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        let expected = "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM";
        assert_eq!(pkce_s256_challenge(verifier), expected);
    }

    #[test]
    fn build_authorize_url_contains_required_pkce_params() {
        let url_str = build_spotify_authorize_url(
            "client123",
            DEFAULT_SPOTIFY_REDIRECT_URI,
            &["streaming", "user-read-private"],
            "state_xyz",
            "challenge_abc",
        )
        .expect("authorize url");

        let parsed = Url::parse(&url_str).expect("valid url");
        assert_eq!(parsed.scheme(), "https");
        assert_eq!(parsed.host_str(), Some("accounts.spotify.com"));
        assert_eq!(parsed.path(), "/authorize");

        let pairs: std::collections::HashMap<String, String> = parsed
            .query_pairs()
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        assert_eq!(pairs.get("response_type").map(String::as_str), Some("code"));
        assert_eq!(pairs.get("client_id").map(String::as_str), Some("client123"));
        assert_eq!(
            pairs.get("redirect_uri").map(String::as_str),
            Some(DEFAULT_SPOTIFY_REDIRECT_URI)
        );
        assert_eq!(
            pairs.get("scope").map(String::as_str),
            Some("streaming user-read-private")
        );
        assert_eq!(pairs.get("state").map(String::as_str), Some("state_xyz"));
        assert_eq!(
            pairs.get("code_challenge_method").map(String::as_str),
            Some("S256")
        );
        assert_eq!(
            pairs.get("code_challenge").map(String::as_str),
            Some("challenge_abc")
        );
    }

    #[test]
    fn parse_callback_supports_custom_scheme_loopback_and_raw_code() {
        let custom = parse_oauth_callback(
            Some("muzak://spotify-callback?code=abc123&state=st456"),
            None,
            None,
        )
        .expect("custom scheme callback");
        assert_eq!(custom.code, "abc123");
        assert_eq!(custom.state.as_deref(), Some("st456"));

        let loopback = parse_oauth_callback(
            Some("http://127.0.0.1:8898/login?code=loop789&state=st999"),
            None,
            None,
        )
        .expect("loopback callback");
        assert_eq!(loopback.code, "loop789");
        assert_eq!(loopback.state.as_deref(), Some("st999"));

        let raw = parse_oauth_callback(None, Some("raw_code_only"), None).expect("raw code");
        assert_eq!(raw.code, "raw_code_only");
        assert_eq!(raw.state, None);

        let denied = parse_oauth_callback(
            Some("muzak://spotify-callback?error=access_denied&error_description=User%20cancelled"),
            None,
            None,
        );
        assert!(denied.is_err());
        assert!(denied.unwrap_err().contains("access_denied"));

        let missing = parse_oauth_callback(Some("muzak://spotify-callback?state=only_state"), None, None);
        assert!(missing.is_err());
    }

    #[test]
    fn loopback_redirector_filters_query_and_exits_after_valid_redirect() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("ephemeral bind");
        let addr = listener.local_addr().expect("local addr");
        listener.set_nonblocking(true).expect("nonblocking");

        let stop = Arc::new(AtomicBool::new(false));
        let stop_clone = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            run_loopback_redirector(listener, "/login", &stop_clone);
        });

        // Unrelated path gets 404 and does not terminate the listener.
        {
            let mut client_404 = TcpStream::connect(addr).expect("connect 404");
            client_404
                .write_all(b"GET /favicon.ico HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
                .expect("write 404 request");
            let mut resp_404 = String::new();
            client_404.read_to_string(&mut resp_404).expect("read 404");
            assert!(resp_404.starts_with("HTTP/1.1 404 Not Found\r\n"));
        }

        // Valid /login request strips unexpected params and exits the listener thread on its own.
        let mut client = TcpStream::connect(addr).expect("connect to redirector");
        client
            .write_all(
                b"GET /login?code=test_code&evil=drop_me&state=test_state&extra=1 HTTP/1.1\r\nHost: 127.0.0.1\r\nUser-Agent: Test\r\n\r\n",
            )
            .expect("write request");
        let mut resp = String::new();
        client.read_to_string(&mut resp).expect("read response");

        // Do NOT set `stop` — thread must exit right after serving `/login`.
        handle.join().expect("join redirector without stop flag");

        assert!(resp.starts_with("HTTP/1.1 302 Found\r\n"));
        assert!(
            resp.contains("Location: muzak://spotify-callback?code=test_code&state=test_state\r\n")
        );
        assert!(!resp.contains("evil="));
        assert!(!resp.contains("extra="));
    }

    #[test]
    fn build_callback_redirect_location_filters_and_encodes_query_params() {
        assert_eq!(
            build_callback_redirect_location(Some(
                "code=abc&state=xyz&ignored=1&error=access_denied&error_description=User%20cancelled"
            )),
            "muzak://spotify-callback?code=abc&state=xyz&error=access_denied&error_description=User+cancelled"
        );
        assert_eq!(
            build_callback_redirect_location(Some("only_unknown=123")),
            "muzak://spotify-callback"
        );
        assert_eq!(
            build_callback_redirect_location(None),
            "muzak://spotify-callback"
        );
    }

    #[test]
    fn spawn_loopback_redirector_propagates_bind_error() {
        let occupied = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
        let port = occupied.local_addr().expect("local addr").port();
        let redirect_uri = format!("http://127.0.0.1:{port}/login");
        let err = PendingSpotifyOAuth::start(Some(&redirect_uri))
            .err()
            .expect("binding an already-occupied loopback port must fail");
        assert!(err.contains("Failed to bind Spotify OAuth loopback listener"));
    }
}
