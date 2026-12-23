use std::cmp::Reverse;
use std::collections::HashSet;
use std::sync::OnceLock;
use std::time::Duration;

use reqwest::header::{AUTHORIZATION, CONTENT_TYPE, COOKIE, HeaderMap, HeaderValue, ORIGIN, REFERER, USER_AGENT};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::auth::{build_authorization_header, extract_sapisid, normalize_auth_user};
use crate::models::{
    AudioQuality, AuthCredentials, BrowseKind, BrowseSummary, CollectionDetail, HistorySection,
    HomeShelf, LibraryData, MusicProvider, PlaylistPrivacy, SearchFilter, SearchResults, ShelfItem,
    ShelfLayout, Track, parse_duration_secs,
};

const YTM_ORIGIN: &str = "https://music.youtube.com";
const YTM_REFERER: &str = "https://music.youtube.com/";
const YTM_CLIENT_NAME: &str = "WEB_REMIX";

/// Safari version token shared by every request that carries the user's
/// YouTube account cookies. Keep in sync with `kMuzakSafariUserAgentSuffix`
/// in `src/audio/webkit_player_macos.m` and `WebIdentity.safariUserAgent` in
/// `ios/Muzak/Sources/Playback/WebIdentity.swift` (checked by
/// `web_identity_matches_webkit_and_ios_sources`).
pub const WEB_SAFARI_UA_SUFFIX: &str = "Version/27.2 Safari/605.1.15";

/// Canonical desktop Safari identity. The OS token is frozen at 10_15_7, as
/// in real Safari; WKWebView on macOS produces this exact string when its
/// `applicationNameForUserAgent` is `WEB_SAFARI_UA_SUFFIX`.
pub const WEB_SAFARI_USER_AGENT: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/27.2 Safari/605.1.15";

/// Canonical Linux WebKitGTK (GNOME Web / Epiphany) desktop identity.
/// Matches WebKitGTK's authentic native User-Agent and `navigator.platform`
/// (`Linux aarch64` / `Linux x86_64`) so HTTP headers, JS navigator properties,
/// and Rust's cookie-bearing InnerTube requests present one consistent Linux
/// WebKit identity.
#[cfg(target_arch = "aarch64")]
pub const WEB_LINUX_USER_AGENT: &str = "Mozilla/5.0 (X11; Linux aarch64) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/60.5 Safari/605.1.15";
#[cfg(not(target_arch = "aarch64"))]
pub const WEB_LINUX_USER_AGENT: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/60.5 Safari/605.1.15";

/// Active desktop WebKit User-Agent for the current target OS.
#[cfg(target_os = "linux")]
pub const WEB_CLIENT_USER_AGENT: &str = WEB_LINUX_USER_AGENT;
#[cfg(not(target_os = "linux"))]
pub const WEB_CLIENT_USER_AGENT: &str = WEB_SAFARI_USER_AGENT;

/// WEB_REMIX client version used for browse/search and player requests.
pub const WEB_REMIX_CLIENT_VERSION: &str = "1.20261208.11.00";
const WEB_REMIX_CLIENT_NAME_ID: &str = "67";

const MAX_LIKED_PAGES: usize = 50;
const MAX_LIBRARY_SHELF_PAGES: usize = 20;
const MAX_COLLECTION_PAGES: usize = 25;
/// InnerTube `params` for the YouTube Music "Videos" search chip.
const VIDEOS_SEARCH_PARAMS: &str = "EgWKAQIQAWoKEAMQBBAJEAoQBQ%3D%3D";

pub const YTM_SESSION_EXPIRED_ERROR: &str =
    "Your YouTube Music session has expired. Sign in again to restore your library.";

pub fn is_session_expired_error(err: &str) -> bool {
    err == YTM_SESSION_EXPIRED_ERROR
        || err.contains("session has expired")
        || err.contains("YouTube Music rejected authentication")
}

pub fn is_response_logged_out(resp: &Value) -> bool {
    if resp
        .pointer("/responseContext/mainAppWebResponseContext/loggedOut")
        .and_then(Value::as_bool)
        == Some(true)
    {
        return true;
    }

    resp.pointer("/responseContext/serviceTrackingParams")
        .and_then(Value::as_array)
        .is_some_and(|services| {
            services.iter().any(|service| {
                service
                    .get("params")
                    .and_then(Value::as_array)
                    .is_some_and(|params| {
                        params.iter().any(|param| {
                            param.get("key").and_then(Value::as_str) == Some("logged_in")
                                && param.get("value").and_then(Value::as_str) == Some("0")
                        })
                    })
            })
        })
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WebRemixAudioFormat {
    pub video_id: String,
    pub itag: u32,
    pub url: String,
    pub cipher_s: Option<String>,
    pub cipher_sp: Option<String>,
    pub mime_type: String,
    pub codec: String,
    pub bitrate_kbps: Option<u32>,
    pub content_length: Option<u64>,
    pub duration_secs: Option<f64>,
    pub init_range: Option<(u64, u64)>,
    pub index_range: Option<(u64, u64)>,
    pub user_agent: String,
}

fn shared_http_client() -> reqwest::blocking::Client {
    static CLIENT: OnceLock<reqwest::blocking::Client> = OnceLock::new();
    CLIENT
        .get_or_init(|| {
            reqwest::blocking::Client::builder()
                .timeout(Duration::from_secs(20))
                .build()
                .unwrap_or_else(|_| reqwest::blocking::Client::new())
        })
        .clone()
}

pub fn normalize_playlist_id(playlist_id: &str) -> String {
    let trimmed = playlist_id.trim();
    if let Some(rest) = trimmed.strip_prefix("VL")
        && !rest.is_empty()
    {
        return rest.to_string();
    }
    trimmed.to_string()
}

pub fn normalize_artist_browse_id(browse_id: &str) -> &str {
    let trimmed = browse_id.trim();
    if let Some(rest) = trimmed.strip_prefix("MPLA")
        && rest.starts_with("UC")
        && rest.len() > 2
    {
        rest
    } else {
        trimmed
    }
}

pub fn playlist_browse_id(playlist_id: &str) -> String {
    let trimmed = playlist_id.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if trimmed.starts_with("VL") {
        trimmed.to_string()
    } else {
        format!("VL{trimmed}")
    }
}

#[derive(Clone)]
pub struct InnerTubeClient {
    http: reqwest::blocking::Client,
    creds: Option<AuthCredentials>,
}

impl InnerTubeClient {
    pub fn new(creds: Option<AuthCredentials>) -> Self {
        Self {
            http: shared_http_client(),
            creds,
        }
    }

    pub fn is_authenticated(&self) -> bool {
        self.creds
            .as_ref()
            .and_then(|creds| extract_sapisid(&creds.cookie))
            .is_some()
    }

    fn ensure_authenticated_response(&self, resp: &Value) -> Result<(), String> {
        if self.is_authenticated() && is_response_logged_out(resp) {
            return Err(YTM_SESSION_EXPIRED_ERROR.to_string());
        }
        Ok(())
    }

    pub fn fetch_home(&self) -> Result<Vec<HomeShelf>, String> {
        let home_resp = self.post_endpoint("browse", json!({ "browseId": "FEmusic_home" }))?;
        self.ensure_authenticated_response(&home_resp)?;
        let mut shelves = parse_home_shelves(&home_resp);

        let needs_explore = !self.is_authenticated()
            || shelves.len() < 3
            || !shelves
                .iter()
                .any(|shelf| shelf.layout == ShelfLayout::TrackList);

        if needs_explore {
            match self.post_endpoint("browse", json!({ "browseId": "FEmusic_explore" })) {
                Ok(explore_resp) => {
                    let explore_shelves = parse_home_shelves(&explore_resp);
                    merge_explore_shelves(&mut shelves, explore_shelves);
                }
                Err(err) => {
                    if shelves.is_empty() {
                        return Err(err);
                    }
                }
            }
        }

        Ok(shelves)
    }

    pub fn search(&self, query: &str, filter: SearchFilter) -> Result<SearchResults, String> {
        let trimmed = query.trim();
        if trimmed.is_empty() {
            return Ok(SearchResults {
                query: String::new(),
                filter,
                ..Default::default()
            });
        }

        let mut payload = Map::new();
        payload.insert("query".to_string(), Value::String(trimmed.to_string()));
        if let Some(params) = filter.innertube_params() {
            payload.insert("params".to_string(), Value::String(params.to_string()));
        }

        let resp = self.post_endpoint("search", Value::Object(payload))?;
        Ok(parse_search_response(trimmed, filter, &resp))
    }

    /// Video-only search (the "Videos" chip). Results are parsed as tracks;
    /// video titles often carry "Artist - Title (Official Video)" and the
    /// artist field may be an uploader channel.
    pub fn search_videos(&self, query: &str) -> Result<Vec<Track>, String> {
        let trimmed = query.trim();
        if trimmed.is_empty() {
            return Ok(Vec::new());
        }
        let resp = self.post_endpoint(
            "search",
            json!({ "query": trimmed, "params": VIDEOS_SEARCH_PARAMS }),
        )?;
        Ok(parse_search_response(trimmed, SearchFilter::Songs, &resp).songs)
    }

    /// Browse a collection without following continuations (one request).
    /// Used for an artist's "all songs" playlist when only the first page
    /// is needed.
    pub fn browse_collection_first_page(&self, browse_id: &str) -> Result<CollectionDetail, String> {
        let browse_id = normalize_artist_browse_id(browse_id);
        let resp = self.post_endpoint("browse", json!({ "browseId": browse_id }))?;
        Ok(parse_collection_response(browse_id, &resp))
    }

    pub fn browse_collection(&self, browse_id: &str) -> Result<CollectionDetail, String> {
        let browse_id = normalize_artist_browse_id(browse_id);
        let resp = self.post_endpoint("browse", json!({ "browseId": browse_id }))?;
        let mut detail = parse_collection_response(browse_id, &resp);
        let should_paginate = detail.kind == BrowseKind::Playlist
            || browse_id.starts_with("VL")
            || browse_id.starts_with("PL")
            || browse_id == "LM";
        if should_paginate {
            let mut seen_videos: HashSet<String> = detail
                .tracks
                .iter()
                .map(|track| track.video_id.clone())
                .collect();
            paginate_innertube_continuations(
                extract_continuation_token(&resp),
                MAX_COLLECTION_PAGES,
                |token| self.post_endpoint("browse", json!({ "continuation": token })),
                |page| {
                    let start = detail.tracks.len();
                    collect_browse_tracks(page, &mut detail.tracks, &mut seen_videos);
                    for track in &mut detail.tracks[start..] {
                        if track.thumbnail_url.is_none() {
                            track.thumbnail_url = detail.thumbnail_url.clone();
                        }
                    }
                },
            );
        }
        Ok(detail)
    }

    pub fn fetch_up_next(
        &self,
        video_id: &str,
        playlist_id: Option<&str>,
    ) -> Result<Vec<Track>, String> {
        let resolved_playlist_id = playlist_id
            .filter(|id| !id.trim().is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| format!("RDAMVM{video_id}"));

        let resp = self.post_endpoint(
            "next",
            json!({
                "videoId": video_id,
                "playlistId": resolved_playlist_id,
                "enablePersistentPlaylistPanel": true,
                "isAudioOnly": true,
            }),
        )?;

        let queue_items = resp
            .pointer(
                "/contents/singleColumnMusicWatchNextResultsRenderer/tabbedRenderer/watchNextTabbedResultsRenderer/tabs/0/tabRenderer/content/musicQueueRenderer/content/playlistPanelRenderer/contents",
            )
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]);

        let mut tracks = Vec::new();
        let mut seen = HashSet::new();

        for entry in queue_items {
            if tracks.len() >= 30 {
                break;
            }
            let renderer = entry.get("playlistPanelVideoRenderer").or_else(|| {
                entry.pointer(
                    "/playlistPanelVideoWrapperRenderer/primaryRenderer/playlistPanelVideoRenderer",
                )
            });
            let Some(renderer) = renderer else {
                continue;
            };
            if let Some(track) = parse_playlist_panel_video(renderer, &resolved_playlist_id)
                && seen.insert(track.video_id.clone())
            {
                tracks.push(track);
            }
        }

        Ok(tracks)
    }

    pub fn resolve_auth_user(&self) -> Option<String> {
        if !self.is_authenticated() {
            return None;
        }

        let playlists_0_resp = self
            .post_endpoint_with_auth_user(
                "browse",
                json!({ "browseId": "FEmusic_liked_playlists" }),
                Some("0"),
            )
            .ok()?;
        if is_response_logged_out(&playlists_0_resp) {
            return None;
        }
        let playlists_0 = parse_library_playlists(&playlists_0_resp).len();

        if playlists_0 > 0 {
            return Some("0".to_string());
        }
        if self.probe_slot_liked_count("0") > 0 {
            return Some("0".to_string());
        }

        let mut best: Option<(&'static str, (bool, usize, usize))> = None;
        for slot in ["1", "2", "3", "4"] {
            let Ok(playlists_resp) = self.post_endpoint_with_auth_user(
                "browse",
                json!({ "browseId": "FEmusic_liked_playlists" }),
                Some(slot),
            ) else {
                continue;
            };
            let playlist_count = parse_library_playlists(&playlists_resp).len();
            let liked_count = self.probe_slot_liked_count(slot);
            if playlist_count == 0 && liked_count == 0 {
                continue;
            }
            let score = (liked_count > 0, playlist_count, liked_count);
            if best.is_none_or(|(_, best_score)| score > best_score) {
                best = Some((slot, score));
            }
        }

        best.map(|(slot, _)| slot.to_string())
    }

    fn probe_slot_liked_count(&self, slot: &str) -> usize {
        if let Ok(resp) =
            self.post_endpoint_with_auth_user("browse", json!({ "browseId": "VLLM" }), Some(slot))
        {
            let mut tracks = Vec::new();
            let mut seen = HashSet::new();
            collect_browse_tracks(&resp, &mut tracks, &mut seen);
            if !tracks.is_empty() {
                return tracks.len();
            }
        }
        if let Ok(resp) = self.post_endpoint_with_auth_user(
            "browse",
            json!({ "browseId": "FEmusic_liked_videos" }),
            Some(slot),
        ) {
            let mut tracks = Vec::new();
            let mut seen = HashSet::new();
            collect_browse_tracks(&resp, &mut tracks, &mut seen);
            return tracks.len();
        }
        0
    }

    pub fn fetch_library(&self) -> Result<LibraryData, String> {
        if !self.is_authenticated() {
            return Err("Sign in with your YouTube Music cookies to view your Library.".to_string());
        }

        let (
            liked_result,
            playlists_result,
            albums_result,
            subscribed_artists_result,
            track_artists_result,
        ) = std::thread::scope(|scope| {
            let playlists_handle = scope.spawn(|| self.fetch_library_playlists());
            let albums_handle = scope.spawn(|| self.fetch_library_albums());
            let subscribed_artists_handle = scope.spawn(|| {
                self.fetch_library_artists_endpoint("FEmusic_library_corpus_artists")
            });
            let track_artists_handle = scope.spawn(|| {
                self.fetch_library_artists_endpoint("FEmusic_library_corpus_track_artists")
            });

            let liked_result = self.fetch_library_liked_songs();

            let playlists_result = playlists_handle
                .join()
                .unwrap_or_else(|_| Err("YouTube Music playlists fetch thread panicked.".to_string()));
            let albums_result = albums_handle
                .join()
                .unwrap_or_else(|_| Err("YouTube Music albums fetch thread panicked.".to_string()));
            let subscribed_artists_result = subscribed_artists_handle.join().unwrap_or_else(|_| {
                Err("YouTube Music subscribed artists fetch thread panicked.".to_string())
            });
            let track_artists_result = track_artists_handle.join().unwrap_or_else(|_| {
                Err("YouTube Music library artists fetch thread panicked.".to_string())
            });

            (
                liked_result,
                playlists_result,
                albums_result,
                subscribed_artists_result,
                track_artists_result,
            )
        });

        combine_library_results(
            liked_result,
            playlists_result,
            albums_result,
            subscribed_artists_result,
            track_artists_result,
        )
    }

    fn fetch_library_liked_songs(&self) -> Result<Vec<Track>, String> {
        let mut liked_songs = Vec::new();
        let mut seen_videos = HashSet::new();

        let (vllm_page, vllm_failed) =
            match self.post_endpoint("browse", json!({ "browseId": "VLLM" })) {
                Ok(resp) => {
                    self.ensure_authenticated_response(&resp)?;
                    collect_browse_tracks(&resp, &mut liked_songs, &mut seen_videos);
                    (Some(resp), false)
                }
                Err(err) => {
                    if is_session_expired_error(&err) {
                        return Err(err);
                    }
                    (None, true)
                }
            };

        let active_first_page = if liked_songs.is_empty() {
            match self.post_endpoint("browse", json!({ "browseId": "FEmusic_liked_videos" })) {
                Ok(resp) => {
                    self.ensure_authenticated_response(&resp)?;
                    collect_browse_tracks(&resp, &mut liked_songs, &mut seen_videos);
                    Some(resp)
                }
                Err(fallback_err) => {
                    if vllm_failed || is_session_expired_error(&fallback_err) {
                        return Err(fallback_err);
                    }
                    vllm_page
                }
            }
        } else {
            vllm_page
        };

        if let Some(ref page) = active_first_page {
            paginate_innertube_continuations(
                extract_continuation_token(page),
                MAX_LIKED_PAGES,
                |token| self.post_endpoint("browse", json!({ "continuation": token })),
                |cont_page| collect_browse_tracks(cont_page, &mut liked_songs, &mut seen_videos),
            );
        }

        for track in &mut liked_songs {
            track.is_liked = true;
        }

        Ok(liked_songs)
    }

    fn fetch_library_playlists(&self) -> Result<Vec<BrowseSummary>, String> {
        let first_page =
            self.post_endpoint("browse", json!({ "browseId": "FEmusic_liked_playlists" }))?;
        self.ensure_authenticated_response(&first_page)?;
        let mut playlists = Vec::new();
        let mut seen = HashSet::new();
        paginate_innertube_responses(
            &first_page,
            MAX_LIBRARY_SHELF_PAGES,
            |token| self.post_endpoint("browse", json!({ "continuation": token })),
            |page| collect_library_playlists(page, &mut playlists, &mut seen),
        );
        Ok(playlists)
    }

    fn fetch_library_albums(&self) -> Result<Vec<BrowseSummary>, String> {
        let first_page =
            self.post_endpoint("browse", json!({ "browseId": "FEmusic_liked_albums" }))?;
        self.ensure_authenticated_response(&first_page)?;
        let mut albums = Vec::new();
        let mut seen = HashSet::new();
        paginate_innertube_responses(
            &first_page,
            MAX_LIBRARY_SHELF_PAGES,
            |token| self.post_endpoint("browse", json!({ "continuation": token })),
            |page| collect_library_albums(page, &mut albums, &mut seen),
        );
        Ok(albums)
    }

    fn fetch_library_artists_endpoint(&self, browse_id: &str) -> Result<Vec<BrowseSummary>, String> {
        let first_page = self.post_endpoint("browse", json!({ "browseId": browse_id }))?;
        self.ensure_authenticated_response(&first_page)?;
        let mut artists = Vec::new();
        let mut seen = HashSet::new();
        paginate_innertube_responses(
            &first_page,
            MAX_LIBRARY_SHELF_PAGES,
            |token| self.post_endpoint("browse", json!({ "continuation": token })),
            |page| collect_library_artists(page, &mut artists, &mut seen),
        );
        Ok(artists)
    }

    pub fn fetch_history(&self) -> Result<Vec<HistorySection>, String> {
        if !self.is_authenticated() {
            return Err(
                "Sign in with your YouTube Music cookies to view your Listening History."
                    .to_string(),
            );
        }

        let resp = self.post_endpoint("browse", json!({ "browseId": "FEmusic_history" }))?;
        self.ensure_authenticated_response(&resp)?;
        Ok(parse_history_sections(&resp))
    }

    pub fn set_like(&self, video_id: &str, liked: bool) -> Result<(), String> {
        if !self.is_authenticated() {
            return Err("Sign in with your YouTube Music cookies to like songs.".to_string());
        }
        let endpoint = if liked {
            "like/like"
        } else {
            "like/removelike"
        };
        let resp = self.post_endpoint(endpoint, json!({ "target": { "videoId": video_id } }))?;
        self.ensure_authenticated_response(&resp)?;
        Ok(())
    }

    pub fn create_playlist(
        &self,
        title: &str,
        description: &str,
        privacy: PlaylistPrivacy,
        video_ids: &[String],
    ) -> Result<BrowseSummary, String> {
        if !self.is_authenticated() {
            return Err("Sign in with your YouTube Music cookies to create playlists.".to_string());
        }
        let trimmed_title = title.trim();
        if trimmed_title.is_empty() {
            return Err("Playlist title cannot be empty.".to_string());
        }
        let cleaned_ids: Vec<String> = video_ids
            .iter()
            .map(|id| id.trim().to_string())
            .filter(|id| !id.is_empty())
            .collect();

        let body = build_create_playlist_body(
            trimmed_title,
            description.trim(),
            privacy,
            &cleaned_ids,
        );
        let resp = self.post_endpoint("playlist/create", body)?;
        self.ensure_authenticated_response(&resp)?;
        validate_edit_playlist_response(&resp, "create playlist")?;
        let created_id = extract_created_playlist_id(&resp)
            .ok_or_else(|| "YouTube Music did not return a playlist ID.".to_string())?;
        let raw_id = normalize_playlist_id(&created_id);
        if raw_id.is_empty() {
            return Err("YouTube Music returned an empty playlist ID.".to_string());
        }

        Ok(BrowseSummary {
            provider: MusicProvider::YouTubeMusic,
            browse_id: playlist_browse_id(&raw_id),
            title: trimmed_title.to_string(),
            subtitle: format_playlist_count_subtitle(cleaned_ids.len()),
            kind: BrowseKind::Playlist,
            thumbnail_url: None,
            playlist_id: Some(raw_id),
            artist_browse_id: None,
            artist_name: None,
        })
    }

    pub fn add_to_playlist(
        &self,
        playlist_id: &str,
        video_ids: &[String],
    ) -> Result<usize, String> {
        if !self.is_authenticated() {
            return Err("Sign in with your YouTube Music cookies to edit playlists.".to_string());
        }
        let raw_id = normalize_playlist_id(playlist_id);
        if raw_id.is_empty() {
            return Err("Playlist ID cannot be empty.".to_string());
        }
        let cleaned_ids: Vec<String> = video_ids
            .iter()
            .map(|id| id.trim().to_string())
            .filter(|id| !id.is_empty())
            .collect();
        if cleaned_ids.is_empty() {
            return Err("Provide at least one track to add to the playlist.".to_string());
        }

        let body = build_add_to_playlist_body(&raw_id, &cleaned_ids);
        let resp = self.post_endpoint("browse/edit_playlist", body)?;
        self.ensure_authenticated_response(&resp)?;
        validate_edit_playlist_response(&resp, "add tracks to playlist")?;
        Ok(cleaned_ids.len())
    }

    pub fn remove_from_playlist(
        &self,
        playlist_id: &str,
        items: &[(String, String)],
    ) -> Result<usize, String> {
        if !self.is_authenticated() {
            return Err("Sign in with your YouTube Music cookies to edit playlists.".to_string());
        }
        let raw_id = normalize_playlist_id(playlist_id);
        if raw_id.is_empty() {
            return Err("Playlist ID cannot be empty.".to_string());
        }
        let cleaned: Vec<(String, String)> = items
            .iter()
            .filter_map(|(video_id, set_video_id)| {
                let vid = video_id.trim();
                let set_vid = set_video_id.trim();
                (!vid.is_empty() && !set_vid.is_empty())
                    .then(|| (vid.to_string(), set_vid.to_string()))
            })
            .collect();
        if cleaned.is_empty() {
            return Err(
                "No removable playlist tracks were provided (missing video ID or playlist entry ID)."
                    .to_string(),
            );
        }

        let body = build_remove_from_playlist_body(&raw_id, &cleaned);
        let resp = self.post_endpoint("browse/edit_playlist", body)?;
        self.ensure_authenticated_response(&resp)?;
        validate_edit_playlist_response(&resp, "remove tracks from playlist")?;
        Ok(cleaned.len())
    }

    pub fn delete_playlist(&self, playlist_id: &str) -> Result<(), String> {
        if !self.is_authenticated() {
            return Err("Sign in with your YouTube Music cookies to delete playlists.".to_string());
        }
        let raw_id = normalize_playlist_id(playlist_id);
        if raw_id.is_empty() {
            return Err("Playlist ID cannot be empty.".to_string());
        }

        let resp = self.post_endpoint("playlist/delete", json!({ "playlistId": raw_id }))?;
        self.ensure_authenticated_response(&resp)?;
        validate_edit_playlist_response(&resp, "delete playlist")?;
        Ok(())
    }

    pub fn fetch_web_remix_audio_format(
        &self,
        video_id: &str,
        quality: AudioQuality,
        signature_timestamp: Option<u64>,
    ) -> Result<WebRemixAudioFormat, String> {
        if !self.is_authenticated() {
            return Err(
                "Sign in with YouTube Music cookies to use Premium audio formats.".to_string(),
            );
        }

        let trimmed = video_id.trim();
        if trimmed.is_empty()
            || trimmed
                .chars()
                .any(|ch| ch.is_whitespace() || ch.is_control())
        {
            return Err("Invalid YouTube Music video ID.".to_string());
        }

        let headers = self.build_headers_with_auth_user(None)?;

        let url = format!("{YTM_ORIGIN}/youtubei/v1/player?prettyPrint=false");
        let payload = build_web_remix_player_body(trimmed, signature_timestamp);

        let response = self
            .http
            .post(&url)
            .headers(headers)
            .json(&payload)
            .send()
            .map_err(|err| format!("Network error calling YouTube Music (player): {err}"))?;

        let status = response.status();
        let text = response
            .text()
            .map_err(|err| format!("Failed to read response from player: {err}"))?;

        if !status.is_success() {
            let preview: String = text.chars().take(240).collect();
            if status.as_u16() == 401 || status.as_u16() == 403 {
                return Err(format!(
                    "YouTube Music rejected authentication (player, HTTP {}). Try re-copying your Cookie header from music.youtube.com.",
                    status.as_u16()
                ));
            }
            return Err(format!(
                "YouTube Music request (player) failed with HTTP {}: {preview}",
                status.as_u16()
            ));
        }

        let resp: Value = serde_json::from_str(&text)
            .map_err(|err| format!("Invalid JSON from YouTube Music (player): {err}"))?;

        select_web_remix_audio_format(trimmed, &resp, quality)
    }

    fn post_endpoint(&self, endpoint: &str, body: Value) -> Result<Value, String> {
        self.post_endpoint_with_auth_user(endpoint, body, None)
    }

    fn post_endpoint_with_auth_user(
        &self,
        endpoint: &str,
        body: Value,
        auth_user_override: Option<&str>,
    ) -> Result<Value, String> {
        let url = format!("{YTM_ORIGIN}/youtubei/v1/{endpoint}?prettyPrint=false");

        let mut payload = match body {
            Value::Object(map) => map,
            _ => Map::new(),
        };
        payload.insert(
            "context".to_string(),
            json!({
                "client": {
                    "clientName": YTM_CLIENT_NAME,
                    "clientVersion": WEB_REMIX_CLIENT_VERSION,
                    "hl": "en",
                    "gl": "US",
                }
            }),
        );

        let headers = self.build_headers_with_auth_user(auth_user_override)?;
        let response = self
            .http
            .post(&url)
            .headers(headers)
            .json(&Value::Object(payload))
            .send()
            .map_err(|err| format!("Network error calling YouTube Music ({endpoint}): {err}"))?;

        let status = response.status();
        let text = response
            .text()
            .map_err(|err| format!("Failed to read response from {endpoint}: {err}"))?;

        if !status.is_success() {
            let preview: String = text.chars().take(240).collect();
            if status.as_u16() == 401 || status.as_u16() == 403 {
                return Err(format!(
                    "YouTube Music rejected authentication ({endpoint}, HTTP {}). Try re-copying your Cookie header from music.youtube.com.",
                    status.as_u16()
                ));
            }
            return Err(format!(
                "YouTube Music request ({endpoint}) failed with HTTP {}: {preview}",
                status.as_u16()
            ));
        }

        serde_json::from_str(&text)
            .map_err(|err| format!("Invalid JSON from YouTube Music ({endpoint}): {err}"))
    }

    fn build_headers_with_auth_user(
        &self,
        auth_user_override: Option<&str>,
    ) -> Result<HeaderMap, String> {
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        headers.insert(ORIGIN, HeaderValue::from_static(YTM_ORIGIN));
        headers.insert(REFERER, HeaderValue::from_static(YTM_REFERER));
        headers.insert("X-Origin", HeaderValue::from_static(YTM_ORIGIN));
        headers.insert(USER_AGENT, HeaderValue::from_static(WEB_CLIENT_USER_AGENT));
        headers.insert(
            "X-YouTube-Client-Name",
            HeaderValue::from_static(WEB_REMIX_CLIENT_NAME_ID),
        );
        headers.insert(
            "X-YouTube-Client-Version",
            HeaderValue::from_static(WEB_REMIX_CLIENT_VERSION),
        );

        if let Some(ref creds) = self.creds
            && let Some(auth_header) = build_authorization_header(&creds.cookie, YTM_ORIGIN)
        {
            let cookie_val = HeaderValue::from_str(&creds.cookie)
                .map_err(|err| format!("Invalid Cookie header value: {err}"))?;
            let auth_val = HeaderValue::from_str(&auth_header)
                .map_err(|err| format!("Invalid Authorization header value: {err}"))?;
            let auth_user = auth_user_override
                .and_then(normalize_auth_user)
                .or_else(|| creds.auth_user.as_deref().and_then(normalize_auth_user))
                .unwrap_or("0");
            let auth_user_val = HeaderValue::from_str(auth_user)
                .map_err(|err| format!("Invalid X-Goog-AuthUser header value: {err}"))?;
            headers.insert(COOKIE, cookie_val);
            headers.insert(AUTHORIZATION, auth_val);
            headers.insert("X-Goog-AuthUser", auth_user_val);
        }

        Ok(headers)
    }
}

fn combine_library_results(
    liked_result: Result<Vec<Track>, String>,
    playlists_result: Result<Vec<BrowseSummary>, String>,
    albums_result: Result<Vec<BrowseSummary>, String>,
    subscribed_artists_result: Result<Vec<BrowseSummary>, String>,
    track_artists_result: Result<Vec<BrowseSummary>, String>,
) -> Result<LibraryData, String> {
    for err in [
        liked_result.as_ref().err(),
        playlists_result.as_ref().err(),
        albums_result.as_ref().err(),
        subscribed_artists_result.as_ref().err(),
        track_artists_result.as_ref().err(),
    ]
    .into_iter()
    .flatten()
    {
        if is_session_expired_error(err) {
            return Err(err.clone());
        }
    }

    let liked_songs = liked_result?;
    let playlists = if liked_songs.is_empty() && playlists_result.is_err() {
        playlists_result?
    } else {
        playlists_result.unwrap_or_default()
    };
    let albums = albums_result.unwrap_or_default();
    let artists = merge_library_artists(
        subscribed_artists_result.unwrap_or_default(),
        track_artists_result.unwrap_or_default(),
    );

    Ok(LibraryData {
        liked_songs,
        playlists,
        albums,
        artists,
    })
}

fn build_web_remix_player_body(video_id: &str, signature_timestamp: Option<u64>) -> Value {
    let mut payload = json!({
        "videoId": video_id,
        "context": {
            "client": {
                "clientName": YTM_CLIENT_NAME,
                "clientVersion": WEB_REMIX_CLIENT_VERSION,
                "hl": "en",
                "gl": "US",
            }
        },
        "racyCheckOk": true,
        "contentCheckOk": true,
    });
    if let Some(sts) = signature_timestamp.filter(|&sts| sts > 0)
        && let Some(obj) = payload.as_object_mut()
    {
        obj.insert(
            "playbackContext".to_string(),
            json!({
                "contentPlaybackContext": {
                    "signatureTimestamp": sts,
                }
            }),
        );
    }
    payload
}

pub(crate) fn select_web_remix_audio_format(
    video_id: &str,
    resp: &Value,
    quality: AudioQuality,
) -> Result<WebRemixAudioFormat, String> {
    if let Some(playability) = resp.get("playabilityStatus")
        && let Some(status) = playability
            .get("status")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        && status != "OK"
    {
        let reason = playability
            .get("reason")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                playability
                    .get("messages")
                    .and_then(Value::as_array)
                    .and_then(|msgs| msgs.first())
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            });

        return Err(match reason {
            Some(reason) => {
                format!("WEB_REMIX player playabilityStatus={status} for {video_id}: {reason}")
            }
            None => format!("WEB_REMIX player playabilityStatus={status} for {video_id}"),
        });
    }

    let formats = resp
        .pointer("/streamingData/adaptiveFormats")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            format!("WEB_REMIX player response missing streamingData.adaptiveFormats for {video_id}")
        })?;

    struct Candidate {
        index: usize,
        itag: u32,
        url: String,
        cipher_s: Option<String>,
        cipher_sp: Option<String>,
        mime_type: String,
        codec: String,
        bitrate_bps: Option<u64>,
        bitrate_kbps: Option<u32>,
        content_length: Option<u64>,
        duration_secs: Option<f64>,
        init_range: Option<(u64, u64)>,
        index_range: Option<(u64, u64)>,
        is_default_audio: bool,
    }

    let video_details_duration = parse_f64_json_field(resp.pointer("/videoDetails/lengthSeconds"))
        .filter(|d| d.is_finite() && *d > 0.0);

    let mut candidates = Vec::new();
    for (index, fmt) in formats.iter().enumerate() {
        let Some(mime_type) = fmt
            .get("mimeType")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let mime_lower = mime_type.to_ascii_lowercase();
        if !mime_lower.contains("audio/mp4") || !mime_lower.contains("mp4a") {
            continue;
        }
        let Some((url, cipher_s, cipher_sp)) = extract_format_url_and_cipher(fmt) else {
            continue;
        };
        if crate::ios_player::adaptive_format_is_drc(fmt, Some(&url)) {
            continue;
        }

        let itag = parse_u64_json_field(fmt.get("itag"))
            .and_then(|v| u32::try_from(v).ok())
            .unwrap_or(0);
        let bitrate_bps = parse_u64_json_field(fmt.get("averageBitrate"))
            .filter(|&bps| bps > 0)
            .or_else(|| parse_u64_json_field(fmt.get("bitrate")).filter(|&bps| bps > 0));
        let bitrate_kbps = bitrate_bps
            .map(|bps| bps.saturating_add(500) / 1000)
            .and_then(|kbps| u32::try_from(kbps).ok())
            .filter(|&kbps| kbps > 0);
        let content_length = parse_u64_json_field(fmt.get("contentLength")).filter(|&n| n > 0);
        let duration_secs = parse_u64_json_field(fmt.get("approxDurationMs"))
            .filter(|&ms| ms > 0)
            .map(|ms| ms as f64 / 1000.0)
            .or_else(|| {
                parse_f64_json_field(fmt.get("approxDurationMs"))
                    .map(|ms| ms / 1000.0)
                    .filter(|d| d.is_finite() && *d > 0.0)
            })
            .or(video_details_duration);
        let init_range = parse_byte_range(fmt.get("initRange"));
        let index_range = parse_byte_range(fmt.get("indexRange"));
        let codec = if mime_lower.contains("mp4a.40.5") {
            "HE-AAC".to_string()
        } else {
            "AAC".to_string()
        };
        let is_default_audio = fmt
            .pointer("/audioTrack/audioIsDefault")
            .and_then(Value::as_bool)
            != Some(false);

        candidates.push(Candidate {
            index,
            itag,
            url,
            cipher_s,
            cipher_sp,
            mime_type: mime_type.to_string(),
            codec,
            bitrate_bps,
            bitrate_kbps,
            content_length,
            duration_secs,
            init_range,
            index_range,
            is_default_audio,
        });
    }

    let selected = match quality {
        AudioQuality::Best | AudioQuality::High => candidates.into_iter().max_by_key(|c| {
            let tier = match c.itag {
                141 => 2u8,
                140 => 1,
                _ => 0,
            };
            (
                c.is_default_audio,
                tier,
                c.bitrate_bps.unwrap_or(0),
                Reverse(c.index),
            )
        }),
        AudioQuality::Standard => candidates.into_iter().max_by_key(|c| {
            let tier = match c.itag {
                140 => 2u8,
                139 => 1,
                _ => 0,
            };
            let has_bitrate = c.bitrate_kbps.is_some();
            let dist = c
                .bitrate_kbps
                .map(|kbps| kbps.abs_diff(128))
                .unwrap_or(u32::MAX);
            (
                c.is_default_audio,
                tier,
                has_bitrate,
                Reverse(dist),
                c.bitrate_bps.unwrap_or(0),
                Reverse(c.index),
            )
        }),
    }
    .ok_or_else(|| {
        format!("WEB_REMIX player response had no eligible audio/mp4 format for {video_id}")
    })?;

    Ok(WebRemixAudioFormat {
        video_id: video_id.to_string(),
        itag: selected.itag,
        url: selected.url,
        cipher_s: selected.cipher_s,
        cipher_sp: selected.cipher_sp,
        mime_type: selected.mime_type,
        codec: selected.codec,
        bitrate_kbps: selected.bitrate_kbps,
        content_length: selected.content_length,
        duration_secs: selected.duration_secs,
        init_range: selected.init_range,
        index_range: selected.index_range,
        user_agent: WEB_CLIENT_USER_AGENT.to_string(),
    })
}

fn extract_format_url_and_cipher(fmt: &Value) -> Option<(String, Option<String>, Option<String>)> {
    if let Some(direct_url) = fmt
        .get("url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some((direct_url.to_string(), None, None));
    }

    let cipher_str = ["signatureCipher", "cipher"]
        .into_iter()
        .find_map(|key| {
            fmt.get(key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })?;

    let mut extracted_url: Option<String> = None;
    let mut cipher_s: Option<String> = None;
    let mut cipher_sp: Option<String> = None;

    for (key, value) in url::form_urlencoded::parse(cipher_str.as_bytes()) {
        match key.as_ref() {
            "url" => {
                let trimmed = value.trim();
                if !trimmed.is_empty() {
                    extracted_url = Some(trimmed.to_string());
                }
            }
            "s" => {
                if !value.is_empty() {
                    cipher_s = Some(value.into_owned());
                }
            }
            "sp" => {
                let trimmed = value.trim();
                if !trimmed.is_empty() {
                    cipher_sp = Some(trimmed.to_string());
                }
            }
            _ => {}
        }
    }

    let url = extracted_url?;
    if cipher_s.is_some() && cipher_sp.is_none() {
        cipher_sp = Some("sig".to_string());
    } else if cipher_s.is_none() {
        cipher_sp = None;
    }

    Some((url, cipher_s, cipher_sp))
}

fn parse_u64_json_field(value: Option<&Value>) -> Option<u64> {
    let value = value?;
    if let Some(n) = value.as_u64() {
        return Some(n);
    }
    value.as_str()?.trim().parse::<u64>().ok()
}

fn parse_f64_json_field(value: Option<&Value>) -> Option<f64> {
    let value = value?;
    if let Some(n) = value.as_f64() {
        return Some(n);
    }
    value.as_str()?.trim().parse::<f64>().ok()
}

fn parse_byte_range(value: Option<&Value>) -> Option<(u64, u64)> {
    let obj = value?.as_object()?;
    let start = parse_u64_json_field(obj.get("start"))?;
    let end = parse_u64_json_field(obj.get("end"))?;
    (end >= start).then_some((start, end))
}

fn parse_home_shelves(resp: &Value) -> Vec<HomeShelf> {
    let sections = resp
        .pointer("/contents/singleColumnBrowseResultsRenderer/tabs/0/tabRenderer/content/sectionListRenderer/contents")
        .and_then(Value::as_array)
        .or_else(|| {
            resp.pointer("/continuationContents/sectionListContinuation/contents")
                .and_then(Value::as_array)
        })
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    let mut shelves = Vec::new();
    for section in sections {
        if let Some(carousel) = section.get("musicCarouselShelfRenderer") {
            if let Some(shelf) = parse_carousel_shelf(carousel) {
                shelves.push(shelf);
            }
        } else if let Some(list_shelf) = section.get("musicShelfRenderer")
            && let Some(shelf) = parse_music_shelf(list_shelf)
        {
            shelves.push(shelf);
        }
    }
    shelves
}

fn parse_carousel_shelf(carousel: &Value) -> Option<HomeShelf> {
    let title = {
        let raw = carousel_shelf_title(carousel);
        if raw.is_empty() {
            "Featured".to_string()
        } else {
            raw
        }
    };

    let raw_items = carousel.get("contents").and_then(Value::as_array)?;
    let mut items = Vec::new();
    let mut responsive_count = 0usize;
    let mut two_row_count = 0usize;

    for raw in raw_items {
        if let Some(two_row) = raw.get("musicTwoRowItemRenderer") {
            if let Some(item) = parse_two_row_item(two_row) {
                two_row_count += 1;
                items.push(item);
            }
        } else if let Some(responsive) = raw.get("musicResponsiveListItemRenderer")
            && let Some(item) = parse_responsive_shelf_item(responsive)
        {
            responsive_count += 1;
            items.push(item);
        }
    }

    if items.is_empty() {
        return None;
    }

    let layout = if responsive_count > two_row_count {
        ShelfLayout::TrackList
    } else {
        ShelfLayout::CardGrid
    };

    Some(HomeShelf {
        title,
        layout,
        items,
    })
}

fn parse_music_shelf(shelf: &Value) -> Option<HomeShelf> {
    let title = shelf
        .get("title")
        .map(runs_text)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "Tracks".to_string());

    let raw_items = shelf.get("contents").and_then(Value::as_array)?;
    let mut items = Vec::new();
    let mut track_count = 0usize;

    for raw in raw_items {
        if let Some(responsive) = raw.get("musicResponsiveListItemRenderer")
            && let Some(item) = parse_responsive_shelf_item(responsive)
        {
            if matches!(item, ShelfItem::Track(_)) {
                track_count += 1;
            }
            items.push(item);
        }
    }

    if items.is_empty() {
        return None;
    }

    let layout = if track_count > 0 {
        ShelfLayout::TrackList
    } else {
        ShelfLayout::CardGrid
    };

    Some(HomeShelf {
        title,
        layout,
        items,
    })
}

fn merge_explore_shelves(home: &mut Vec<HomeShelf>, explore: Vec<HomeShelf>) {
    let mut existing_titles: HashSet<String> = home
        .iter()
        .map(|shelf| shelf.title.to_ascii_lowercase())
        .collect();

    let mut prioritized = Vec::new();
    let mut rest = Vec::new();

    for shelf in explore {
        if shelf.items.is_empty() {
            continue;
        }
        let key = shelf.title.to_ascii_lowercase();
        if !existing_titles.insert(key.clone()) {
            continue;
        }
        let is_trending_tracks =
            shelf.layout == ShelfLayout::TrackList && key.contains("trending");
        let needs_fallback_tracks = shelf.layout == ShelfLayout::TrackList
            && !home.iter().any(|s| s.layout == ShelfLayout::TrackList)
            && prioritized.is_empty();
        if is_trending_tracks || needs_fallback_tracks {
            prioritized.push(shelf);
        } else {
            rest.push(shelf);
        }
    }

    if !prioritized.is_empty() {
        let insert_idx = if home
            .first()
            .is_some_and(|first| first.layout == ShelfLayout::TrackList)
        {
            1
        } else {
            0
        };
        for (offset, shelf) in prioritized.into_iter().enumerate() {
            let idx = (insert_idx + offset).min(home.len());
            home.insert(idx, shelf);
        }
    }

    home.extend(rest);
}

#[derive(Default)]
struct SearchSeen {
    songs: HashSet<String>,
    albums: HashSet<String>,
    artists: HashSet<String>,
    real_artists: HashSet<String>,
    user_channel_artists: HashSet<String>,
    playlists: HashSet<String>,
}

fn is_user_channel_artist(page_type: Option<&str>, subtitle: &str) -> bool {
    match page_type {
        Some("MUSIC_PAGE_TYPE_USER_CHANNEL") => true,
        Some("MUSIC_PAGE_TYPE_ARTIST") => false,
        _ => subtitle
            .trim()
            .to_ascii_lowercase()
            .starts_with("profile"),
    }
}

fn record_artist_channel_kind(
    browse_id: &str,
    page_type: Option<&str>,
    subtitle: &str,
    seen: &mut SearchSeen,
) {
    if is_user_channel_artist(page_type, subtitle) {
        seen.user_channel_artists.insert(browse_id.to_string());
    } else {
        seen.real_artists.insert(browse_id.to_string());
    }
}

fn parse_search_response(query: &str, filter: SearchFilter, resp: &Value) -> SearchResults {
    let mut results = SearchResults {
        query: query.trim().to_string(),
        filter,
        ..Default::default()
    };
    let sections = extract_search_sections(resp);

    let mut seen = SearchSeen::default();
    for section in sections {
        process_search_section(section, filter, &mut results, &mut seen);
    }

    if !seen.real_artists.is_empty() && !seen.user_channel_artists.is_empty() {
        results.artists.retain(|a| {
            !(seen.user_channel_artists.contains(&a.browse_id)
                && !seen.real_artists.contains(&a.browse_id))
        });
    }

    results
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CategoryHint {
    Auto,
    Song,
    Album,
    Artist,
    Playlist,
}

fn extract_search_sections(resp: &Value) -> &[Value] {
    if let Some(tabs) = resp
        .pointer("/contents/tabbedSearchResultsRenderer/tabs")
        .and_then(Value::as_array)
    {
        let selected = tabs
            .iter()
            .find(|tab| {
                tab.pointer("/tabRenderer/selected")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
            })
            .or_else(|| tabs.first());

        if let Some(contents) = selected
            .and_then(|tab| tab.pointer("/tabRenderer/content/sectionListRenderer/contents"))
            .and_then(Value::as_array)
        {
            return contents.as_slice();
        }
    }

    resp.pointer("/contents/sectionListRenderer/contents")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[])
}

fn process_search_section(
    section: &Value,
    filter: SearchFilter,
    results: &mut SearchResults,
    seen: &mut SearchSeen,
) {
    if let Some(card) = section.get("musicCardShelfRenderer") {
        parse_search_card(card, results, seen);
    } else if let Some(shelf) = section.get("musicShelfRenderer") {
        parse_search_music_shelf(shelf, filter, results, seen);
    } else if let Some(item_section) = section.get("itemSectionRenderer")
        && let Some(contents) = item_section.get("contents").and_then(Value::as_array)
    {
        let fallback_hint = filter_to_hint(filter);
        for child in contents {
            if let Some(nested_shelf) = child.get("musicShelfRenderer") {
                parse_search_music_shelf(nested_shelf, filter, results, seen);
            } else if let Some(nested_card) = child.get("musicCardShelfRenderer") {
                parse_search_card(nested_card, results, seen);
            } else if let Some(item) = child.get("musicResponsiveListItemRenderer") {
                push_responsive_search_item(item, fallback_hint, results, seen);
            }
        }
    }
}

fn parse_search_card(card: &Value, results: &mut SearchResults, seen: &mut SearchSeen) {
    let parsed_top = parse_card_top_item(card);
    if let Some((top_item, page_type)) = parsed_top.as_ref() {
        if results.top_result.is_none() {
            results.top_result = Some(top_item.clone());
        }
        if let ShelfItem::Browse(b) = top_item
            && b.kind == BrowseKind::Artist
        {
            record_artist_channel_kind(&b.browse_id, *page_type, &b.subtitle, seen);
            if seen.artists.insert(b.browse_id.clone()) {
                results.artists.insert(0, b.clone());
            } else if let Some(pos) = results
                .artists
                .iter()
                .position(|existing| existing.browse_id == b.browse_id)
            {
                results.artists.remove(pos);
                results.artists.insert(0, b.clone());
            }
        }
    }

    let card_artist: Option<(String, String)> = match parsed_top.as_ref() {
        Some((ShelfItem::Browse(b), _)) if b.kind == BrowseKind::Artist => {
            Some((b.title.clone(), b.browse_id.clone()))
        }
        None => match results.top_result.as_ref() {
            Some(ShelfItem::Browse(b)) if b.kind == BrowseKind::Artist => {
                Some((b.title.clone(), b.browse_id.clone()))
            }
            _ => None,
        },
        _ => None,
    };

    if let Some(contents) = card.get("contents").and_then(Value::as_array) {
        for entry in contents {
            if let Some(item) = entry.get("musicResponsiveListItemRenderer") {
                let songs_before = results.songs.len();
                push_responsive_search_item(item, CategoryHint::Auto, results, seen);
                if let Some((ref artist_name, ref artist_id)) = card_artist {
                    for track in &mut results.songs[songs_before..] {
                        if track.artist.trim().is_empty() {
                            track.artist = artist_name.clone();
                            if track.artist_browse_id.is_none() {
                                track.artist_browse_id = Some(artist_id.clone());
                            }
                        } else if track.artist_browse_id.is_none()
                            && track.artist.trim().eq_ignore_ascii_case(artist_name.trim())
                        {
                            track.artist_browse_id = Some(artist_id.clone());
                        }
                    }
                }
            }
        }
    }
}

fn parse_card_top_item(card: &Value) -> Option<(ShelfItem, Option<&str>)> {
    let title = card.get("title").map(runs_text).unwrap_or_default();
    if title.is_empty() {
        return None;
    }
    let subtitle = card.get("subtitle").map(runs_text).unwrap_or_default();
    let thumbnail_url = extract_thumbnail(card);

    let nav = card
        .get("onTap")
        .or_else(|| card.pointer("/title/runs/0/navigationEndpoint"));

    if let Some(watch) = nav.and_then(|n| n.get("watchEndpoint"))
        && let Some(video_id) = watch.get("videoId").and_then(Value::as_str)
        && !video_id.is_empty()
    {
        let subtitle_runs = card
            .get("subtitle")
            .and_then(|s| s.get("runs"))
            .and_then(Value::as_array)
            .map(Vec::as_slice);
        let parsed = parse_subtitle_metadata(subtitle_runs, &subtitle);
        let (menu_artist_id, menu_album_id) =
            if parsed.artist_browse_id.is_none() || parsed.album_browse_id.is_none() {
                extract_menu_browse_ids(card)
            } else {
                (None, None)
            };
        let duration_secs = parsed.duration.as_deref().and_then(parse_duration_secs);
        return Some((
            ShelfItem::Track(Track {
                provider: MusicProvider::YouTubeMusic,
                video_id: video_id.to_string(),
                title,
                artist: parsed.artist,
                artist_browse_id: parsed.artist_browse_id.or(menu_artist_id),
                album: parsed.album,
                album_browse_id: parsed.album_browse_id.or(menu_album_id),
                duration_text: parsed.duration,
                duration_secs,
                thumbnail_url,
                playlist_id: watch
                    .get("playlistId")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned),
                set_video_id: None,
                is_liked: extract_is_liked(card),
            }),
            None,
        ));
    }

    if let Some(browse) = nav.and_then(|n| n.get("browseEndpoint"))
        && let Some(browse_id) = browse
            .get("browseId")
            .and_then(Value::as_str)
            .map(normalize_artist_browse_id)
            .filter(|s| !s.is_empty())
    {
        let page_type = extract_page_type(browse);
        let kind = infer_browse_kind(browse_id, page_type, &subtitle);
        let playlist_id = extract_card_playlist_id(card, browse_id);
        let subtitle_runs = card
            .get("subtitle")
            .and_then(|s| s.get("runs"))
            .and_then(Value::as_array)
            .map(Vec::as_slice);
        let (artist_browse_id, artist_name) =
            extract_browse_artist_metadata(card, kind, subtitle_runs, &subtitle);
        return Some((
            ShelfItem::Browse(BrowseSummary {
                provider: MusicProvider::YouTubeMusic,
                browse_id: browse_id.to_string(),
                title,
                subtitle,
                kind,
                thumbnail_url,
                playlist_id,
                artist_browse_id,
                artist_name,
            }),
            page_type,
        ));
    }

    None
}

fn extract_card_playlist_id(card: &Value, browse_id: &str) -> Option<String> {
    if let Some(buttons) = card.get("buttons").and_then(Value::as_array) {
        for button in buttons {
            if let Some(pid) = button
                .pointer("/buttonRenderer/command/watchPlaylistEndpoint/playlistId")
                .or_else(|| button.pointer("/buttonRenderer/command/watchEndpoint/playlistId"))
                .and_then(Value::as_str)
                && !pid.is_empty()
            {
                return Some(pid.to_string());
            }
        }
    }
    browse_id
                .strip_prefix("VL")
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
}

fn parse_search_music_shelf(
    shelf: &Value,
    filter: SearchFilter,
    results: &mut SearchResults,
    seen: &mut SearchSeen,
) {
    let title = shelf.get("title").map(runs_text).unwrap_or_default();
    let hint = shelf_title_to_hint(&title, filter);

    let Some(contents) = shelf.get("contents").and_then(Value::as_array) else {
        return;
    };

    for entry in contents {
        if let Some(item) = entry.get("musicResponsiveListItemRenderer") {
            push_responsive_search_item(item, hint, results, seen);
        }
    }
}

fn filter_to_hint(filter: SearchFilter) -> CategoryHint {
    match filter {
        SearchFilter::All => CategoryHint::Auto,
        SearchFilter::Songs => CategoryHint::Song,
        SearchFilter::Albums => CategoryHint::Album,
        SearchFilter::Artists => CategoryHint::Artist,
        SearchFilter::Playlists => CategoryHint::Playlist,
    }
}

fn has_ep_token(lower: &str) -> bool {
    lower
        .split(|c: char| c.is_whitespace() || matches!(c, '•' | '·' | '|' | '/' | ',' | '-' | '&'))
        .any(|token| token == "ep" || token == "eps")
}

fn shelf_title_to_hint(title: &str, filter: SearchFilter) -> CategoryHint {
    let lower = title.trim().to_ascii_lowercase();
    if lower.contains("song") || lower.contains("video") {
        CategoryHint::Song
    } else if lower.contains("album") || lower.contains("single") || has_ep_token(&lower) {
        CategoryHint::Album
    } else if lower.contains("artist") {
        CategoryHint::Artist
    } else if lower.contains("playlist") {
        CategoryHint::Playlist
    } else {
        filter_to_hint(filter)
    }
}

fn insert_search_browse(
    summary: BrowseSummary,
    page_type: Option<&str>,
    results: &mut SearchResults,
    seen: &mut SearchSeen,
) {
    match summary.kind {
        BrowseKind::Album => {
            if seen.albums.insert(summary.browse_id.clone()) {
                results.albums.push(summary);
            }
        }
        BrowseKind::Artist => {
            record_artist_channel_kind(&summary.browse_id, page_type, &summary.subtitle, seen);
            if seen.artists.insert(summary.browse_id.clone()) {
                results.artists.push(summary);
            }
        }
        BrowseKind::Playlist => {
            if seen.playlists.insert(summary.browse_id.clone()) {
                results.playlists.push(summary);
            }
        }
    }
}

fn push_responsive_search_item(
    item: &Value,
    hint: CategoryHint,
    results: &mut SearchResults,
    seen: &mut SearchSeen,
) {
    let is_explicit_browse = matches!(
        hint,
        CategoryHint::Album | CategoryHint::Artist | CategoryHint::Playlist
    );

    if is_explicit_browse
        && let Some((mut summary, page_type)) = parse_responsive_browse_with_page_type(item)
    {
        apply_search_browse_hint(item, hint, &mut summary);
        insert_search_browse(summary, page_type, results, seen);
        return;
    }

    let has_video = extract_responsive_video_id(item).is_some();

    if (has_video || hint == CategoryHint::Song)
        && let Some(track) = parse_responsive_track(item)
    {
        if seen.songs.insert(track.video_id.clone()) {
            results.songs.push(track);
        }
        return;
    }

    if let Some((mut summary, page_type)) = parse_responsive_browse_with_page_type(item) {
        apply_search_browse_hint(item, hint, &mut summary);
        insert_search_browse(summary, page_type, results, seen);
    }
}

fn apply_search_browse_hint(item: &Value, hint: CategoryHint, summary: &mut BrowseSummary) {
    match hint {
        CategoryHint::Album => {
            summary.kind = BrowseKind::Album;
            if summary.artist_browse_id.is_none() || summary.artist_name.is_none() {
                let subtitle_runs = flex_column_text_and_runs(item, 1)
                    .or_else(|| flex_column_text_and_runs(item, 2))
                    .and_then(|(_, runs)| runs);
                let (fallback_id, fallback_name) = extract_browse_artist_metadata(
                    item,
                    BrowseKind::Album,
                    subtitle_runs,
                    &summary.subtitle,
                );
                if summary.artist_browse_id.is_none() {
                    summary.artist_browse_id = fallback_id;
                }
                if summary.artist_name.is_none() {
                    summary.artist_name = fallback_name;
                }
            }
        }
        CategoryHint::Artist => {
            summary.kind = BrowseKind::Artist;
            summary.artist_browse_id = None;
            summary.artist_name = None;
        }
        CategoryHint::Playlist => summary.kind = BrowseKind::Playlist,
        CategoryHint::Auto | CategoryHint::Song => {}
    }
}

#[derive(Default)]
struct CollectionHeader {
    title: String,
    subtitle: String,
    strapline: String,
    thumbnail_url: Option<String>,
    artist_name: Option<String>,
    artist_browse_id: Option<String>,
    is_artist_header: bool,
}

fn parse_collection_response(browse_id: &str, resp: &Value) -> CollectionDetail {
    let browse_id = normalize_artist_browse_id(browse_id);
    let contents = resp.get("contents").unwrap_or(&Value::Null);

    let mut header_info = CollectionHeader::default();
    let mut content_section_lists: Vec<&[Value]> = Vec::new();

    if let Some(two_col) = contents.get("twoColumnBrowseResultsRenderer") {
        if let Some(left_sections) = two_col
            .pointer("/tabs/0/tabRenderer/content/sectionListRenderer/contents")
            .and_then(Value::as_array)
        {
            for section in left_sections {
                if let Some(parsed) = extract_header_from_container(section) {
                    header_info = parsed;
                    break;
                }
            }
        }
        if header_info.title.is_empty()
            && let Some(header_obj) = resp.get("header")
            && let Some(parsed) = extract_header_from_container(header_obj)
        {
            header_info = parsed;
        }

        if let Some(right_sections) = two_col
            .pointer("/secondaryContents/sectionListRenderer/contents")
            .and_then(Value::as_array)
        {
            content_section_lists.push(right_sections.as_slice());
        }
    } else if let Some(single_col) = contents.get("singleColumnBrowseResultsRenderer") {
        if let Some(header_obj) = resp.get("header")
            && let Some(parsed) = extract_header_from_container(header_obj)
        {
            header_info = parsed;
        }

        if let Some(sections) = single_col
            .pointer("/tabs/0/tabRenderer/content/sectionListRenderer/contents")
            .and_then(Value::as_array)
        {
            if header_info.title.is_empty() {
                for section in sections {
                    if let Some(parsed) = extract_header_from_container(section) {
                        header_info = parsed;
                        break;
                    }
                }
            }
            content_section_lists.push(sections.as_slice());
        }
    } else if let Some(header_obj) = resp.get("header")
        && let Some(parsed) = extract_header_from_container(header_obj)
    {
        header_info = parsed;
    }

    let artist_page_hint = (header_info.is_artist_header
        && !browse_id.starts_with("MPREb_")
        && !browse_id.starts_with("OLAK")
        && !browse_id.starts_with("VL")
        && !browse_id.starts_with("PL"))
    .then_some("MUSIC_PAGE_TYPE_ARTIST");
    let kind = infer_browse_kind(browse_id, artist_page_hint, &header_info.subtitle);
    let title = if header_info.title.is_empty() {
        browse_id.to_string()
    } else {
        header_info.title
    };

    let mut tracks = Vec::new();
    let mut seen_videos = HashSet::new();
    let mut albums = Vec::new();
    let mut seen_albums = HashSet::new();
    let mut more_tracks_browse_id: Option<String> = None;

    if kind == BrowseKind::Artist {
        for sections in &content_section_lists {
            collect_artist_top_songs(
                sections,
                &mut tracks,
                &mut seen_videos,
                &mut more_tracks_browse_id,
            );
            collect_artist_albums_from_sections(
                sections,
                browse_id,
                &title,
                &mut albums,
                &mut seen_albums,
            );
        }
    } else {
        for sections in &content_section_lists {
            collect_tracks_from_sections(sections, &mut tracks, &mut seen_videos);
        }
    }

    let header_has_artist_id = header_info.artist_browse_id.is_some();

    let (artist_name, artist_browse_id) = match kind {
        BrowseKind::Artist => (Some(title.clone()), Some(browse_id.to_string())),
        BrowseKind::Album => {
            let name = header_info.artist_name.clone().or_else(|| {
                tracks
                    .iter()
                    .find(|t| !t.artist.trim().is_empty())
                    .map(|t| t.artist.clone())
            });
            let id = header_info
                .artist_browse_id
                .clone()
                .or_else(|| tracks.iter().find_map(|t| t.artist_browse_id.clone()));
            (name, id)
        }
        BrowseKind::Playlist => (None, None),
    };

    let default_artist = match kind {
        BrowseKind::Artist => Some(title.clone()),
        BrowseKind::Album => artist_name.clone().or_else(|| {
            let s = header_info.strapline.trim();
            (!s.is_empty()).then(|| s.to_string())
        }),
        BrowseKind::Playlist => {
            let s = header_info.strapline.trim();
            (!s.is_empty()).then(|| s.to_string())
        }
    };

    for track in &mut tracks {
        let track_artist_was_empty = track.artist.trim().is_empty();
        if track.thumbnail_url.is_none() {
            track.thumbnail_url = header_info.thumbnail_url.clone();
        }
        if track_artist_was_empty
            && let Some(ref fallback_artist) = default_artist
        {
            track.artist = fallback_artist.clone();
        }
        match kind {
            BrowseKind::Artist => {
                if track.artist_browse_id.is_none() {
                    track.artist_browse_id = Some(browse_id.to_string());
                }
            }
            BrowseKind::Album => {
                if track.album.is_none() {
                    track.album = Some(title.clone());
                }
                if track.album_browse_id.is_none() {
                    track.album_browse_id = Some(browse_id.to_string());
                }
                if track.artist_browse_id.is_none() {
                    let artist_matches = artist_name.as_deref().is_some_and(|name| {
                        track.artist.trim().eq_ignore_ascii_case(name.trim())
                    });
                    if header_has_artist_id || track_artist_was_empty || artist_matches {
                        track.artist_browse_id = artist_browse_id.clone();
                    }
                }
            }
            BrowseKind::Playlist => {}
        }
    }

    CollectionDetail {
        provider: MusicProvider::YouTubeMusic,
        browse_id: browse_id.to_string(),
        title,
        subtitle: header_info.subtitle,
        kind,
        thumbnail_url: header_info.thumbnail_url,
        artist_browse_id,
        artist_name,
        tracks,
        albums,
        more_tracks_browse_id,
    }
}

fn extract_header_from_container(container: &Value) -> Option<CollectionHeader> {
    let (header, is_artist_header) = if let Some(h) = container.get("musicResponsiveHeaderRenderer")
    {
        (h, false)
    } else if let Some(h) = container.get("musicDetailHeaderRenderer") {
        (h, false)
    } else if let Some(h) = container.get("musicImmersiveHeaderRenderer") {
        (h, true)
    } else if let Some(h) = container.get("musicVisualHeaderRenderer") {
        (h, true)
    } else if let Some(h) = container.get("musicHeaderRenderer") {
        (h, false)
    } else if let Some(h) = container.pointer(
        "/musicEditablePlaylistDetailHeaderRenderer/header/musicDetailHeaderRenderer",
    ) {
        (h, false)
    } else {
        let h = container.pointer(
            "/musicEditablePlaylistDetailHeaderRenderer/header/musicResponsiveHeaderRenderer",
        )?;
        (h, false)
    };

    let title = header.get("title").map(runs_text).unwrap_or_default();
    let strapline = header
        .get("straplineTextOne")
        .map(runs_text)
        .unwrap_or_default();
    let sub1 = header.get("subtitle").map(runs_text).unwrap_or_default();
    let sub2 = header
        .get("secondSubtitle")
        .map(runs_text)
        .unwrap_or_default();
    let desc = header
        .get("description")
        .and_then(|d| {
            d.pointer("/musicDescriptionShelfRenderer/description")
                .or(Some(d))
        })
        .map(runs_text)
        .unwrap_or_default();

    let (mut artist_browse_id, mut artist_name) = extract_artist_from_runs(
        header
            .pointer("/straplineTextOne/runs")
            .and_then(Value::as_array)
            .map(Vec::as_slice),
    );
    let subtitle_runs = header
        .pointer("/subtitle/runs")
        .and_then(Value::as_array)
        .map(Vec::as_slice);
    if artist_browse_id.is_none() || artist_name.is_none() {
        let (sub_artist_id, sub_artist_name) = extract_artist_from_runs(subtitle_runs);
        if artist_browse_id.is_none() {
            artist_browse_id = sub_artist_id;
        }
        if artist_name.is_none() {
            artist_name = sub_artist_name;
        }
    }
    if artist_name.is_none() {
        let trimmed_strapline = strapline.trim();
        if !trimmed_strapline.is_empty() {
            artist_name = Some(trimmed_strapline.to_string());
        }
    }
    if !is_artist_header {
        if artist_name.is_none() {
            let parsed = parse_subtitle_metadata(subtitle_runs, &sub1);
            if !parsed.artist.is_empty() {
                artist_name = Some(parsed.artist);
            }
            if artist_browse_id.is_none() {
                artist_browse_id = parsed.artist_browse_id;
            }
        }
        if artist_browse_id.is_none() {
            artist_browse_id = extract_menu_browse_ids(header).0;
        }
    }

    let mut subtitle_parts = Vec::new();
    for part in [&strapline, &sub1, &sub2] {
        let trimmed = part.trim();
        if !trimmed.is_empty() && !subtitle_parts.iter().any(|existing| existing == trimmed) {
            subtitle_parts.push(trimmed.to_string());
        }
    }
    let subtitle = if !subtitle_parts.is_empty() {
        subtitle_parts.join(" • ")
    } else if is_artist_header {
        let monthly = header
            .get("monthlyListenerCount")
            .map(runs_text)
            .filter(|s| !s.is_empty());
        let subscribers = header
            .pointer("/subscriptionButton/subscribeButtonRenderer/longSubscriberCountText")
            .map(runs_text)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                header
                    .pointer("/subscriptionButton/subscribeButtonRenderer/subscriberCountText")
                    .map(runs_text)
                    .filter(|s| !s.is_empty())
            });
        let mut artist_stats = Vec::new();
        if let Some(m) = monthly {
            artist_stats.push(m);
        }
        if let Some(s) = subscribers
            && !artist_stats.iter().any(|existing| existing == &s)
        {
            artist_stats.push(s);
        }
        if !artist_stats.is_empty() {
            artist_stats.join(" • ")
        } else if !desc.trim().is_empty() {
            let first_line = desc.lines().next().unwrap_or("").trim();
            first_line.chars().take(120).collect()
        } else {
            String::new()
        }
    } else if !desc.trim().is_empty() {
        let first_line = desc.lines().next().unwrap_or("").trim();
        first_line.chars().take(120).collect()
    } else {
        String::new()
    };

    let artist_browse_id = artist_browse_id
        .map(|id| normalize_artist_browse_id(&id).to_string())
        .filter(|id| !id.is_empty());
    let thumbnail_url = extract_thumbnail(header);

    Some(CollectionHeader {
        title,
        subtitle,
        strapline,
        thumbnail_url,
        artist_name,
        artist_browse_id,
        is_artist_header,
    })
}

fn carousel_shelf_title(carousel: &Value) -> String {
    carousel
        .pointer("/header/musicCarouselShelfBasicHeaderRenderer/title")
        .map(runs_text)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            carousel
                .pointer("/header/musicShelfHeaderRenderer/title")
                .map(runs_text)
                .filter(|s| !s.is_empty())
        })
        .or_else(|| {
            carousel
                .pointer("/header/musicHeaderRenderer/title")
                .map(runs_text)
                .filter(|s| !s.is_empty())
        })
        .or_else(|| {
            carousel
                .get("title")
                .map(runs_text)
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_default()
}

fn music_shelf_title(shelf: &Value) -> String {
    shelf
        .get("title")
        .map(runs_text)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            shelf
                .pointer("/header/musicShelfHeaderRenderer/title")
                .map(runs_text)
                .filter(|s| !s.is_empty())
        })
        .or_else(|| {
            shelf
                .pointer("/header/musicHeaderRenderer/title")
                .map(runs_text)
                .filter(|s| !s.is_empty())
        })
        .or_else(|| {
            shelf
                .pointer("/header/musicCarouselShelfBasicHeaderRenderer/title")
                .map(runs_text)
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_default()
}

fn collect_music_shelves<'a>(sections: &'a [Value], out: &mut Vec<&'a Value>) {
    for section in sections {
        if let Some(shelf) = section.get("musicShelfRenderer") {
            out.push(shelf);
        } else if let Some(item_section) = section.get("itemSectionRenderer")
            && let Some(items) = item_section.get("contents").and_then(Value::as_array)
        {
            collect_music_shelves(items, out);
        }
    }
}

fn extract_shelf_more_browse_id(shelf: &Value) -> Option<String> {
    let candidates = [
        shelf.pointer("/bottomEndpoint/browseEndpoint/browseId"),
        shelf.pointer("/title/runs/0/navigationEndpoint/browseEndpoint/browseId"),
        shelf.pointer(
            "/header/musicShelfHeaderRenderer/moreContentButton/buttonRenderer/navigationEndpoint/browseEndpoint/browseId",
        ),
        shelf.pointer(
            "/header/musicCarouselShelfBasicHeaderRenderer/moreContentButton/buttonRenderer/navigationEndpoint/browseEndpoint/browseId",
        ),
    ];
    candidates
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(normalize_artist_browse_id)
        .find(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

fn collect_artist_top_songs(
    sections: &[Value],
    tracks: &mut Vec<Track>,
    seen: &mut HashSet<String>,
    more_tracks_browse_id: &mut Option<String>,
) {
    let mut shelves = Vec::new();
    collect_music_shelves(sections, &mut shelves);

    let mut found_dedicated_songs = false;
    for shelf in &shelves {
        let title = music_shelf_title(shelf);
        let lower = title.trim().to_ascii_lowercase();
        let is_songs_shelf = lower == "songs"
            || lower == "top songs"
            || (lower.contains("song") && !lower.contains("video"));
        if is_songs_shelf
            && let Some(items) = shelf.get("contents").and_then(Value::as_array)
        {
            let before = tracks.len();
            collect_responsive_tracks(items, tracks, seen);
            if tracks.len() > before {
                found_dedicated_songs = true;
                if more_tracks_browse_id.is_none() {
                    *more_tracks_browse_id = extract_shelf_more_browse_id(shelf);
                }
            }
        }
    }

    if found_dedicated_songs {
        return;
    }

    for shelf in &shelves {
        let title = music_shelf_title(shelf);
        let lower = title.trim().to_ascii_lowercase();
        if lower.contains("video")
            || lower.contains("album")
            || lower.contains("single")
            || has_ep_token(&lower)
        {
            continue;
        }
        if let Some(items) = shelf.get("contents").and_then(Value::as_array) {
            let before = tracks.len();
            collect_responsive_tracks(items, tracks, seen);
            if tracks.len() > before {
                if more_tracks_browse_id.is_none() {
                    *more_tracks_browse_id = extract_shelf_more_browse_id(shelf);
                }
                return;
            }
        }
    }

    for shelf in &shelves {
        if let Some(items) = shelf.get("contents").and_then(Value::as_array) {
            let before = tracks.len();
            collect_responsive_tracks(items, tracks, seen);
            if tracks.len() > before {
                if more_tracks_browse_id.is_none() {
                    *more_tracks_browse_id = extract_shelf_more_browse_id(shelf);
                }
                return;
            }
        }
    }
}

fn should_skip_artist_album_shelf(shelf_title: &str) -> bool {
    let lower = shelf_title.trim().to_ascii_lowercase();
    lower.contains("video")
        || lower.contains("fans might also like")
        || lower.contains("related")
        || lower.contains("playlist")
        || lower.contains("featured on")
        || lower.contains("podcast")
}

fn is_artist_discography_shelf(shelf_title: &str) -> bool {
    let lower = shelf_title.trim().to_ascii_lowercase();
    lower == "albums"
        || lower == "singles"
        || lower == "singles & eps"
        || lower == "singles and eps"
        || lower.contains("album")
        || lower.contains("single")
        || has_ep_token(&lower)
}

fn backfill_artist_album_summary(
    summary: &mut BrowseSummary,
    is_discography: bool,
    artist_browse_id: &str,
    artist_title: &str,
) {
    if is_discography {
        if summary.artist_name.is_none() {
            summary.artist_name = Some(artist_title.to_string());
            if summary.artist_browse_id.is_none() {
                summary.artist_browse_id = Some(artist_browse_id.to_string());
            }
        } else if summary.artist_browse_id.is_none() {
            summary.artist_browse_id = Some(artist_browse_id.to_string());
        }
    }
}

fn collect_artist_albums_from_sections(
    sections: &[Value],
    artist_browse_id: &str,
    artist_title: &str,
    albums: &mut Vec<BrowseSummary>,
    seen_albums: &mut HashSet<String>,
) {
    let mut found_discography_shelf = false;
    collect_artist_albums_pass(
        sections,
        artist_browse_id,
        artist_title,
        true,
        &mut found_discography_shelf,
        albums,
        seen_albums,
    );
    if !found_discography_shelf {
        collect_artist_albums_pass(
            sections,
            artist_browse_id,
            artist_title,
            false,
            &mut found_discography_shelf,
            albums,
            seen_albums,
        );
    }
}

fn collect_artist_albums_pass(
    sections: &[Value],
    artist_browse_id: &str,
    artist_title: &str,
    discography_only: bool,
    found_discography_shelf: &mut bool,
    albums: &mut Vec<BrowseSummary>,
    seen_albums: &mut HashSet<String>,
) {
    for section in sections {
        if let Some(carousel) = section.get("musicCarouselShelfRenderer") {
            let shelf_title = carousel_shelf_title(carousel);
            if should_skip_artist_album_shelf(&shelf_title) {
                continue;
            }
            let is_discography = is_artist_discography_shelf(&shelf_title);
            if discography_only {
                if !is_discography {
                    continue;
                }
                *found_discography_shelf = true;
            }
            if let Some(items) = carousel.get("contents").and_then(Value::as_array) {
                for entry in items {
                    if let Some(two_row) = entry.get("musicTwoRowItemRenderer")
                        && let Some(ShelfItem::Browse(mut summary)) = parse_two_row_item(two_row)
                        && summary.kind == BrowseKind::Album
                    {
                        backfill_artist_album_summary(
                            &mut summary,
                            is_discography,
                            artist_browse_id,
                            artist_title,
                        );
                        if seen_albums.insert(summary.browse_id.clone()) {
                            albums.push(summary);
                        }
                    }
                }
            }
        } else if let Some(grid) = section.get("gridRenderer") {
            let shelf_title = grid
                .pointer("/header/gridHeaderRenderer/title")
                .map(runs_text)
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    grid.pointer("/header/musicHeaderRenderer/title")
                        .map(runs_text)
                        .filter(|s| !s.is_empty())
                })
                .unwrap_or_default();
            if should_skip_artist_album_shelf(&shelf_title) {
                continue;
            }
            let is_strict_discography = is_artist_discography_shelf(&shelf_title);
            if discography_only {
                if !is_strict_discography {
                    continue;
                }
                *found_discography_shelf = true;
            }
            let is_discography = shelf_title.is_empty() || is_strict_discography;
            if let Some(items) = grid.get("items").and_then(Value::as_array) {
                for entry in items {
                    if let Some(two_row) = entry.get("musicTwoRowItemRenderer")
                        && let Some(ShelfItem::Browse(mut summary)) = parse_two_row_item(two_row)
                        && summary.kind == BrowseKind::Album
                    {
                        backfill_artist_album_summary(
                            &mut summary,
                            is_discography,
                            artist_browse_id,
                            artist_title,
                        );
                        if seen_albums.insert(summary.browse_id.clone()) {
                            albums.push(summary);
                        }
                    }
                }
            }
        } else if let Some(shelf) = section.get("musicShelfRenderer") {
            let shelf_title = music_shelf_title(shelf);
            let lower = shelf_title.trim().to_ascii_lowercase();
            if should_skip_artist_album_shelf(&shelf_title)
                || lower == "songs"
                || lower == "top songs"
            {
                continue;
            }
            let is_discography = is_artist_discography_shelf(&shelf_title);
            if discography_only {
                if !is_discography {
                    continue;
                }
                *found_discography_shelf = true;
            }
            if let Some(items) = shelf.get("contents").and_then(Value::as_array) {
                for entry in items {
                    if let Some(two_row) = entry.get("musicTwoRowItemRenderer")
                        && let Some(ShelfItem::Browse(mut summary)) = parse_two_row_item(two_row)
                        && summary.kind == BrowseKind::Album
                    {
                        backfill_artist_album_summary(
                            &mut summary,
                            is_discography,
                            artist_browse_id,
                            artist_title,
                        );
                        if seen_albums.insert(summary.browse_id.clone()) {
                            albums.push(summary);
                        }
                    } else if let Some(responsive) = entry.get("musicResponsiveListItemRenderer")
                        && extract_responsive_video_id(responsive).is_none()
                        && let Some(mut summary) = parse_responsive_browse(responsive)
                        && summary.kind == BrowseKind::Album
                    {
                        backfill_artist_album_summary(
                            &mut summary,
                            is_discography,
                            artist_browse_id,
                            artist_title,
                        );
                        if seen_albums.insert(summary.browse_id.clone()) {
                            albums.push(summary);
                        }
                    }
                }
            }
        } else if let Some(item_section) = section.get("itemSectionRenderer")
            && let Some(items) = item_section.get("contents").and_then(Value::as_array)
        {
            collect_artist_albums_pass(
                items,
                artist_browse_id,
                artist_title,
                discography_only,
                found_discography_shelf,
                albums,
                seen_albums,
            );
        }
    }
}

fn non_empty_token(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

fn extract_continuation_item_token(entry: &Value) -> Option<String> {
    non_empty_token(
        entry.pointer("/continuationItemRenderer/continuationEndpoint/continuationCommand/token"),
    )
}

fn extract_legacy_continuation_token(container: &Value) -> Option<String> {
    container
        .get("continuations")
        .and_then(Value::as_array)?
        .iter()
        .find_map(|entry| non_empty_token(entry.pointer("/nextContinuationData/continuation")))
}

fn browse_section_list_renderers(resp: &Value) -> Vec<&Value> {
    let mut lists = Vec::new();
    let contents = resp.get("contents").unwrap_or(&Value::Null);

    if let Some(section_list) =
        contents.pointer("/twoColumnBrowseResultsRenderer/secondaryContents/sectionListRenderer")
    {
        lists.push(section_list);
    }

    for tabs_ptr in [
        "/singleColumnBrowseResultsRenderer/tabs",
        "/twoColumnBrowseResultsRenderer/tabs",
    ] {
        if let Some(tabs) = contents.pointer(tabs_ptr).and_then(Value::as_array) {
            let selected = tabs
                .iter()
                .find(|tab| {
                    tab.pointer("/tabRenderer/selected")
                        .and_then(Value::as_bool)
                        .unwrap_or(false)
                })
                .or_else(|| tabs.first());
            if let Some(section_list) =
                selected.and_then(|tab| tab.pointer("/tabRenderer/content/sectionListRenderer"))
            {
                lists.push(section_list);
            }
        }
    }

    lists
}

fn sections_contain_playlist_shelf(sections: &[Value]) -> bool {
    sections.iter().any(|section| {
        section.get("musicPlaylistShelfRenderer").is_some()
            || section
                .get("itemSectionRenderer")
                .and_then(|item_section| item_section.get("contents"))
                .and_then(Value::as_array)
                .is_some_and(|items| sections_contain_playlist_shelf(items))
    })
}

fn extract_token_from_playlist_shelves(sections: &[Value]) -> Option<String> {
    for section in sections {
        if let Some(shelf) = section.get("musicPlaylistShelfRenderer") {
            if let Some(items) = shelf.get("contents").and_then(Value::as_array)
                && let Some(token) = extract_token_from_sections(items)
            {
                return Some(token);
            }
            if let Some(token) = extract_legacy_continuation_token(shelf) {
                return Some(token);
            }
        }
        if let Some(item_section) = section.get("itemSectionRenderer")
            && let Some(items) = item_section.get("contents").and_then(Value::as_array)
            && let Some(token) = extract_token_from_playlist_shelves(items)
        {
            return Some(token);
        }
    }
    None
}

fn extract_token_from_sections(sections: &[Value]) -> Option<String> {
    if sections_contain_playlist_shelf(sections) {
        return extract_token_from_playlist_shelves(sections);
    }

    for section in sections {
        if let Some(token) = extract_continuation_item_token(section) {
            return Some(token);
        }
        if let Some(shelf) = section.get("musicShelfRenderer") {
            if let Some(items) = shelf.get("contents").and_then(Value::as_array)
                && let Some(token) = extract_token_from_sections(items)
            {
                return Some(token);
            }
            if let Some(token) = extract_legacy_continuation_token(shelf) {
                return Some(token);
            }
        }
        if let Some(grid) = section.get("gridRenderer") {
            if let Some(items) = grid.get("items").and_then(Value::as_array)
                && let Some(token) = extract_token_from_sections(items)
            {
                return Some(token);
            }
            if let Some(token) = extract_legacy_continuation_token(grid) {
                return Some(token);
            }
        }
        if let Some(section_list) = section.get("sectionListRenderer") {
            let has_playlist_shelf = section_list
                .get("contents")
                .and_then(Value::as_array)
                .is_some_and(|items| sections_contain_playlist_shelf(items));
            if let Some(items) = section_list.get("contents").and_then(Value::as_array)
                && let Some(token) = extract_token_from_sections(items)
            {
                return Some(token);
            }
            if !has_playlist_shelf
                && let Some(token) = extract_legacy_continuation_token(section_list)
            {
                return Some(token);
            }
        }
        if let Some(item_section) = section.get("itemSectionRenderer")
            && let Some(items) = item_section.get("contents").and_then(Value::as_array)
            && let Some(token) = extract_token_from_sections(items)
        {
            return Some(token);
        }
    }
    None
}

fn extract_continuation_token(resp: &Value) -> Option<String> {
    if let Some(actions) = resp
        .get("onResponseReceivedActions")
        .and_then(Value::as_array)
    {
        for action in actions {
            if let Some(items) = action
                .pointer("/appendContinuationItemsAction/continuationItems")
                .and_then(Value::as_array)
                && let Some(token) = extract_token_from_sections(items)
            {
                return Some(token);
            }
        }
    }

    if let Some(cont) = resp.get("continuationContents") {
        for key in [
            "musicPlaylistShelfContinuation",
            "musicShelfContinuation",
            "gridContinuation",
            "sectionListContinuation",
        ] {
            if let Some(node) = cont.get(key) {
                let has_playlist_shelf = key == "sectionListContinuation"
                    && node
                        .get("contents")
                        .and_then(Value::as_array)
                        .is_some_and(|items| sections_contain_playlist_shelf(items));
                if let Some(items) = node.get("contents").and_then(Value::as_array)
                    && let Some(token) = extract_token_from_sections(items)
                {
                    return Some(token);
                }
                if let Some(items) = node.get("items").and_then(Value::as_array)
                    && let Some(token) = extract_token_from_sections(items)
                {
                    return Some(token);
                }
                if !has_playlist_shelf
                    && let Some(token) = extract_legacy_continuation_token(node)
                {
                    return Some(token);
                }
            }
        }
    }

    for section_list in browse_section_list_renderers(resp) {
        let has_playlist_shelf = section_list
            .get("contents")
            .and_then(Value::as_array)
            .is_some_and(|sections| sections_contain_playlist_shelf(sections));
        if let Some(sections) = section_list.get("contents").and_then(Value::as_array)
            && let Some(token) = extract_token_from_sections(sections)
        {
            return Some(token);
        }
        if !has_playlist_shelf
            && let Some(token) = extract_legacy_continuation_token(section_list)
        {
            return Some(token);
        }
    }

    None
}

fn paginate_innertube_continuations<F, C>(
    initial_token: Option<String>,
    max_pages: usize,
    mut fetch_continuation: F,
    mut collect_page: C,
) where
    F: FnMut(&str) -> Result<Value, String>,
    C: FnMut(&Value),
{
    let mut visited_tokens = HashSet::new();
    let mut next_token = initial_token;
    let mut pages_fetched = 1usize;

    while pages_fetched < max_pages {
        let Some(token) = next_token.take() else {
            break;
        };
        if !visited_tokens.insert(token.clone()) {
            break;
        }
        let Ok(page) = fetch_continuation(&token) else {
            break;
        };
        pages_fetched += 1;
        collect_page(&page);
        next_token = extract_continuation_token(&page);
    }
}

fn paginate_innertube_responses<F, C>(
    first_page: &Value,
    max_pages: usize,
    fetch_continuation: F,
    mut collect_page: C,
) where
    F: FnMut(&str) -> Result<Value, String>,
    C: FnMut(&Value),
{
    if max_pages == 0 {
        return;
    }
    collect_page(first_page);
    paginate_innertube_continuations(
        extract_continuation_token(first_page),
        max_pages,
        fetch_continuation,
        collect_page,
    );
}

fn collect_browse_tracks(resp: &Value, tracks: &mut Vec<Track>, seen: &mut HashSet<String>) {
    for section_list in browse_section_list_renderers(resp) {
        if let Some(sections) = section_list.get("contents").and_then(Value::as_array) {
            collect_tracks_from_sections(sections, tracks, seen);
        }
    }

    if let Some(actions) = resp
        .get("onResponseReceivedActions")
        .and_then(Value::as_array)
    {
        for action in actions {
            if let Some(items) = action
                .pointer("/appendContinuationItemsAction/continuationItems")
                .and_then(Value::as_array)
            {
                collect_tracks_from_sections(items, tracks, seen);
                collect_responsive_tracks(items, tracks, seen);
            }
        }
    }

    if let Some(cont) = resp.get("continuationContents") {
        for key in [
            "musicPlaylistShelfContinuation",
            "musicShelfContinuation",
            "sectionListContinuation",
        ] {
            if let Some(items) = cont
                .get(key)
                .and_then(|node| node.get("contents"))
                .and_then(Value::as_array)
            {
                collect_tracks_from_sections(items, tracks, seen);
                collect_responsive_tracks(items, tracks, seen);
            }
        }
    }
}

fn collect_tracks_from_sections(
    sections: &[Value],
    tracks: &mut Vec<Track>,
    seen: &mut HashSet<String>,
) {
    let has_playlist_shelf = sections
        .iter()
        .any(|section| section.get("musicPlaylistShelfRenderer").is_some());

    for section in sections {
        if let Some(playlist_shelf) = section.get("musicPlaylistShelfRenderer")
            && let Some(items) = playlist_shelf.get("contents").and_then(Value::as_array)
        {
            collect_responsive_tracks(items, tracks, seen);
        } else if !has_playlist_shelf
            && let Some(shelf) = section.get("musicShelfRenderer")
            && let Some(items) = shelf.get("contents").and_then(Value::as_array)
        {
            collect_responsive_tracks(items, tracks, seen);
        } else if let Some(item_section) = section.get("itemSectionRenderer")
            && let Some(items) = item_section.get("contents").and_then(Value::as_array)
        {
            collect_tracks_from_sections(items, tracks, seen);
            collect_responsive_tracks(items, tracks, seen);
        }
    }
}

fn collect_responsive_tracks(
    items: &[Value],
    tracks: &mut Vec<Track>,
    seen: &mut HashSet<String>,
) {
    for entry in items {
        if let Some(renderer) = entry.get("musicResponsiveListItemRenderer")
            && let Some(track) = parse_responsive_track(renderer)
            && seen.insert(track.video_id.clone())
        {
            tracks.push(track);
        }
    }
}

fn for_each_library_response_slice(resp: &Value, mut visit: impl FnMut(&[Value])) {
    for section_list in browse_section_list_renderers(resp) {
        if let Some(sections) = section_list.get("contents").and_then(Value::as_array) {
            visit(sections.as_slice());
        }
    }

    if let Some(actions) = resp
        .get("onResponseReceivedActions")
        .and_then(Value::as_array)
    {
        for action in actions {
            if let Some(items) = action
                .pointer("/appendContinuationItemsAction/continuationItems")
                .and_then(Value::as_array)
            {
                visit(items.as_slice());
            }
        }
    }

    if let Some(cont) = resp.get("continuationContents") {
        if let Some(items) = cont
            .pointer("/gridContinuation/items")
            .and_then(Value::as_array)
        {
            visit(items.as_slice());
        }
        for key in [
            "musicShelfContinuation",
            "musicPlaylistShelfContinuation",
            "sectionListContinuation",
        ] {
            if let Some(items) = cont
                .get(key)
                .and_then(|node| node.get("contents"))
                .and_then(Value::as_array)
            {
                visit(items.as_slice());
            }
        }
    }
}

fn parse_library_playlists(resp: &Value) -> Vec<BrowseSummary> {
    let mut playlists = Vec::new();
    let mut seen = HashSet::new();
    collect_library_playlists(resp, &mut playlists, &mut seen);
    playlists
}

fn collect_library_playlists(
    resp: &Value,
    playlists: &mut Vec<BrowseSummary>,
    seen: &mut HashSet<String>,
) {
    for_each_library_response_slice(resp, |sections| {
        collect_playlists_from_sections(sections, playlists, seen);
    });
}

fn should_include_library_playlist(summary: &BrowseSummary) -> bool {
    let browse_id = summary.browse_id.trim();
    if browse_id.is_empty() {
        return false;
    }
    if summary.title.trim().eq_ignore_ascii_case("new playlist") {
        return false;
    }
    if browse_id == "VLLM" || browse_id == "LM" || summary.playlist_id.as_deref() == Some("LM") {
        return false;
    }
    true
}

fn push_library_playlist_item(
    entry: &Value,
    playlists: &mut Vec<BrowseSummary>,
    seen: &mut HashSet<String>,
) {
    let parsed = if let Some(two_row) = entry.get("musicTwoRowItemRenderer") {
        match parse_two_row_item(two_row) {
            Some(ShelfItem::Browse(summary)) => Some(summary),
            _ => None,
        }
    } else if let Some(responsive) = entry.get("musicResponsiveListItemRenderer") {
        parse_responsive_browse(responsive)
    } else {
        None
    };

    if let Some(mut summary) = parsed {
        summary.kind = BrowseKind::Playlist;
        if should_include_library_playlist(&summary) && seen.insert(summary.browse_id.clone()) {
            playlists.push(summary);
        }
    }
}

fn collect_playlists_from_sections(
    sections: &[Value],
    playlists: &mut Vec<BrowseSummary>,
    seen: &mut HashSet<String>,
) {
    for section in sections {
        if let Some(grid) = section.get("gridRenderer")
            && let Some(items) = grid.get("items").and_then(Value::as_array)
        {
            for entry in items {
                push_library_playlist_item(entry, playlists, seen);
            }
        } else if let Some(shelf) = section.get("musicShelfRenderer")
            && let Some(items) = shelf.get("contents").and_then(Value::as_array)
        {
            for entry in items {
                push_library_playlist_item(entry, playlists, seen);
            }
        } else if let Some(playlist_shelf) = section.get("musicPlaylistShelfRenderer")
            && let Some(items) = playlist_shelf.get("contents").and_then(Value::as_array)
        {
            for entry in items {
                push_library_playlist_item(entry, playlists, seen);
            }
        } else if let Some(carousel) = section.get("musicCarouselShelfRenderer")
            && let Some(items) = carousel.get("contents").and_then(Value::as_array)
        {
            for entry in items {
                push_library_playlist_item(entry, playlists, seen);
            }
        } else if let Some(item_section) = section.get("itemSectionRenderer")
            && let Some(items) = item_section.get("contents").and_then(Value::as_array)
        {
            collect_playlists_from_sections(items, playlists, seen);
        } else {
            push_library_playlist_item(section, playlists, seen);
        }
    }
}

#[cfg(test)]
fn parse_library_albums(resp: &Value) -> Vec<BrowseSummary> {
    let mut albums = Vec::new();
    let mut seen = HashSet::new();
    collect_library_albums(resp, &mut albums, &mut seen);
    albums
}

fn collect_library_albums(
    resp: &Value,
    albums: &mut Vec<BrowseSummary>,
    seen: &mut HashSet<String>,
) {
    for_each_library_response_slice(resp, |sections| {
        collect_albums_from_sections(sections, albums, seen);
    });
}

fn push_library_album_item(
    entry: &Value,
    albums: &mut Vec<BrowseSummary>,
    seen: &mut HashSet<String>,
) {
    let parsed = if let Some(two_row) = entry.get("musicTwoRowItemRenderer") {
        match parse_two_row_item(two_row) {
            Some(ShelfItem::Browse(mut summary)) => {
                summary.kind = BrowseKind::Album;
                if summary.artist_browse_id.is_none() || summary.artist_name.is_none() {
                    let subtitle_runs = two_row
                        .pointer("/subtitle/runs")
                        .and_then(Value::as_array)
                        .map(Vec::as_slice);
                    let (fallback_id, fallback_name) = extract_browse_artist_metadata(
                        two_row,
                        BrowseKind::Album,
                        subtitle_runs,
                        &summary.subtitle,
                    );
                    if summary.artist_browse_id.is_none() {
                        summary.artist_browse_id = fallback_id;
                    }
                    if summary.artist_name.is_none() {
                        summary.artist_name = fallback_name;
                    }
                }
                Some(summary)
            }
            _ => None,
        }
    } else if let Some(responsive) = entry.get("musicResponsiveListItemRenderer") {
        parse_responsive_browse(responsive).map(|mut summary| {
            apply_search_browse_hint(responsive, CategoryHint::Album, &mut summary);
            summary
        })
    } else {
        None
    };

    if let Some(summary) = parsed {
        let browse_id = summary.browse_id.trim();
        if !browse_id.is_empty() && seen.insert(browse_id.to_string()) {
            albums.push(summary);
        }
    }
}

fn collect_albums_from_sections(
    sections: &[Value],
    albums: &mut Vec<BrowseSummary>,
    seen: &mut HashSet<String>,
) {
    for section in sections {
        if let Some(grid) = section.get("gridRenderer")
            && let Some(items) = grid.get("items").and_then(Value::as_array)
        {
            for entry in items {
                push_library_album_item(entry, albums, seen);
            }
        } else if let Some(shelf) = section.get("musicShelfRenderer")
            && let Some(items) = shelf.get("contents").and_then(Value::as_array)
        {
            for entry in items {
                push_library_album_item(entry, albums, seen);
            }
        } else if let Some(playlist_shelf) = section.get("musicPlaylistShelfRenderer")
            && let Some(items) = playlist_shelf.get("contents").and_then(Value::as_array)
        {
            for entry in items {
                push_library_album_item(entry, albums, seen);
            }
        } else if let Some(carousel) = section.get("musicCarouselShelfRenderer")
            && let Some(items) = carousel.get("contents").and_then(Value::as_array)
        {
            for entry in items {
                push_library_album_item(entry, albums, seen);
            }
        } else if let Some(item_section) = section.get("itemSectionRenderer")
            && let Some(items) = item_section.get("contents").and_then(Value::as_array)
        {
            collect_albums_from_sections(items, albums, seen);
        } else {
            push_library_album_item(section, albums, seen);
        }
    }
}

#[cfg(test)]
fn parse_library_artists(resp: &Value) -> Vec<BrowseSummary> {
    let mut artists = Vec::new();
    let mut seen = HashSet::new();
    collect_library_artists(resp, &mut artists, &mut seen);
    artists
}

fn collect_library_artists(
    resp: &Value,
    artists: &mut Vec<BrowseSummary>,
    seen: &mut HashSet<String>,
) {
    for_each_library_response_slice(resp, |sections| {
        collect_artists_from_sections(sections, artists, seen);
    });
}

fn push_library_artist_item(
    entry: &Value,
    artists: &mut Vec<BrowseSummary>,
    seen: &mut HashSet<String>,
) {
    let parsed = if let Some(responsive) = entry.get("musicResponsiveListItemRenderer") {
        parse_responsive_browse(responsive)
    } else if let Some(two_row) = entry.get("musicTwoRowItemRenderer") {
        match parse_two_row_item(two_row) {
            Some(ShelfItem::Browse(summary)) => Some(summary),
            _ => None,
        }
    } else {
        None
    };

    if let Some(mut summary) = parsed {
        let normalized_id = normalize_artist_browse_id(&summary.browse_id).to_string();
        if normalized_id.is_empty() || summary.title.trim().is_empty() {
            return;
        }
        summary.browse_id = normalized_id;
        summary.kind = BrowseKind::Artist;
        summary.artist_browse_id = None;
        summary.artist_name = None;
        if seen.insert(summary.browse_id.clone()) {
            artists.push(summary);
        }
    }
}

fn collect_artists_from_sections(
    sections: &[Value],
    artists: &mut Vec<BrowseSummary>,
    seen: &mut HashSet<String>,
) {
    for section in sections {
        if let Some(shelf) = section.get("musicShelfRenderer")
            && let Some(items) = shelf.get("contents").and_then(Value::as_array)
        {
            for entry in items {
                push_library_artist_item(entry, artists, seen);
            }
        } else if let Some(grid) = section.get("gridRenderer")
            && let Some(items) = grid.get("items").and_then(Value::as_array)
        {
            for entry in items {
                push_library_artist_item(entry, artists, seen);
            }
        } else if let Some(playlist_shelf) = section.get("musicPlaylistShelfRenderer")
            && let Some(items) = playlist_shelf.get("contents").and_then(Value::as_array)
        {
            for entry in items {
                push_library_artist_item(entry, artists, seen);
            }
        } else if let Some(carousel) = section.get("musicCarouselShelfRenderer")
            && let Some(items) = carousel.get("contents").and_then(Value::as_array)
        {
            for entry in items {
                push_library_artist_item(entry, artists, seen);
            }
        } else if let Some(item_section) = section.get("itemSectionRenderer")
            && let Some(items) = item_section.get("contents").and_then(Value::as_array)
        {
            collect_artists_from_sections(items, artists, seen);
        } else {
            push_library_artist_item(section, artists, seen);
        }
    }
}

fn merge_library_artists(
    subscribed: Vec<BrowseSummary>,
    track_artists: Vec<BrowseSummary>,
) -> Vec<BrowseSummary> {
    let mut merged = Vec::new();
    let mut seen_ids = HashSet::new();
    let mut seen_titles = HashSet::new();

    for mut artist in subscribed.into_iter().chain(track_artists) {
        let normalized_id = normalize_artist_browse_id(&artist.browse_id).to_string();
        let title_key = artist.title.trim().to_lowercase();
        if normalized_id.is_empty() || title_key.is_empty() {
            continue;
        }
        if seen_ids.contains(&normalized_id) || seen_titles.contains(&title_key) {
            continue;
        }
        seen_ids.insert(normalized_id.clone());
        seen_titles.insert(title_key);
        artist.browse_id = normalized_id;
        artist.kind = BrowseKind::Artist;
        artist.artist_browse_id = None;
        artist.artist_name = None;
        merged.push(artist);
    }

    merged
}

fn parse_history_sections(resp: &Value) -> Vec<HistorySection> {
    let section_lists: Vec<&[Value]> = [
        resp.pointer(
            "/contents/singleColumnBrowseResultsRenderer/tabs/0/tabRenderer/content/sectionListRenderer/contents",
        ),
        resp.pointer(
            "/contents/twoColumnBrowseResultsRenderer/secondaryContents/sectionListRenderer/contents",
        ),
        resp.pointer(
            "/contents/twoColumnBrowseResultsRenderer/tabs/0/tabRenderer/content/sectionListRenderer/contents",
        ),
        resp.pointer("/continuationContents/sectionListContinuation/contents"),
    ]
    .into_iter()
    .flatten()
    .filter_map(Value::as_array)
    .map(Vec::as_slice)
    .collect();

    let mut sections = Vec::new();
    for raw_sections in section_lists {
        collect_history_sections(raw_sections, &mut sections);
    }
    sections
}

fn collect_history_sections(raw_sections: &[Value], out: &mut Vec<HistorySection>) {
    let mut bare_tracks: Vec<Track> = Vec::new();

    for section in raw_sections {
        if let Some(shelf) = section.get("musicShelfRenderer") {
            let title = shelf
                .get("title")
                .map(runs_text)
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    shelf
                        .pointer("/header/musicShelfHeaderRenderer/title")
                        .map(runs_text)
                        .filter(|s| !s.is_empty())
                })
                .unwrap_or_else(|| "History".to_string());

            let Some(items) = shelf.get("contents").and_then(Value::as_array) else {
                continue;
            };

            let mut tracks: Vec<Track> = Vec::new();
            for entry in items {
                if let Some(renderer) = entry.get("musicResponsiveListItemRenderer")
                    && let Some(track) = parse_responsive_track(renderer)
                    && !track.video_id.trim().is_empty()
                {
                    if tracks
                        .last()
                        .is_some_and(|prev| prev.video_id == track.video_id)
                    {
                        continue;
                    }
                    tracks.push(track);
                }
            }

            if !tracks.is_empty() {
                out.push(HistorySection { title, tracks });
            }
        } else if let Some(item_section) = section.get("itemSectionRenderer")
            && let Some(contents) = item_section.get("contents").and_then(Value::as_array)
        {
            collect_history_sections(contents, out);
        } else if let Some(renderer) = section.get("musicResponsiveListItemRenderer")
            && let Some(track) = parse_responsive_track(renderer)
            && !track.video_id.trim().is_empty()
        {
            if bare_tracks
                .last()
                .is_some_and(|prev| prev.video_id == track.video_id)
            {
                continue;
            }
            bare_tracks.push(track);
        }
    }

    if !bare_tracks.is_empty() {
        out.push(HistorySection {
            title: "History".to_string(),
            tracks: bare_tracks,
        });
    }
}

fn parse_two_row_item(item: &Value) -> Option<ShelfItem> {
    let title = item.get("title").map(runs_text).unwrap_or_default();
    if title.is_empty() {
        return None;
    }
    let subtitle = item.get("subtitle").map(runs_text).unwrap_or_default();
    let thumbnail_url = extract_thumbnail(item);
    let nav = item
        .get("navigationEndpoint")
        .or_else(|| item.pointer("/title/runs/0/navigationEndpoint"));

    if let Some(browse) = nav.and_then(|n| n.get("browseEndpoint"))
        && let Some(browse_id) = browse
            .get("browseId")
            .and_then(Value::as_str)
            .map(normalize_artist_browse_id)
            .filter(|s| !s.is_empty())
    {
        let page_type = extract_page_type(browse);
        let kind = infer_browse_kind(browse_id, page_type, &subtitle);
        let playlist_id = item
            .pointer("/thumbnailOverlay/musicItemThumbnailOverlayRenderer/content/musicPlayButtonRenderer/playNavigationEndpoint/watchPlaylistEndpoint/playlistId")
            .or_else(|| {
                item.pointer("/thumbnailOverlay/musicItemThumbnailOverlayRenderer/content/musicPlayButtonRenderer/playNavigationEndpoint/watchEndpoint/playlistId")
            })
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .or_else(|| browse_id
                .strip_prefix("VL")
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned));

        let subtitle_runs = item
            .get("subtitle")
            .and_then(|s| s.get("runs"))
            .and_then(Value::as_array)
            .map(Vec::as_slice);
        let (artist_browse_id, artist_name) =
            extract_browse_artist_metadata(item, kind, subtitle_runs, &subtitle);

        return Some(ShelfItem::Browse(BrowseSummary {
            provider: MusicProvider::YouTubeMusic,
            browse_id: browse_id.to_string(),
            title,
            subtitle,
            kind,
            thumbnail_url,
            playlist_id,
            artist_browse_id,
            artist_name,
        }));
    }

    if let Some(watch) = nav.and_then(|n| n.get("watchEndpoint"))
        && let Some(video_id) = watch.get("videoId").and_then(Value::as_str)
        && !video_id.is_empty()
    {
        let subtitle_runs = item
            .get("subtitle")
            .and_then(|s| s.get("runs"))
            .and_then(Value::as_array)
            .map(Vec::as_slice);
        let parsed = parse_subtitle_metadata(subtitle_runs, &subtitle);
        let (menu_artist_id, menu_album_id) =
            if parsed.artist_browse_id.is_none() || parsed.album_browse_id.is_none() {
                extract_menu_browse_ids(item)
            } else {
                (None, None)
            };
        let duration_secs = parsed.duration.as_deref().and_then(parse_duration_secs);
        return Some(ShelfItem::Track(Track {
            provider: MusicProvider::YouTubeMusic,
            video_id: video_id.to_string(),
            title,
            artist: parsed.artist,
            artist_browse_id: parsed.artist_browse_id.or(menu_artist_id),
            album: parsed.album,
            album_browse_id: parsed.album_browse_id.or(menu_album_id),
            duration_text: parsed.duration,
            duration_secs,
            thumbnail_url,
            playlist_id: watch
                .get("playlistId")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
            set_video_id: None,
            is_liked: extract_is_liked(item),
        }));
    }

    None
}

fn parse_responsive_shelf_item(item: &Value) -> Option<ShelfItem> {
    if extract_responsive_video_id(item).is_some()
        && let Some(track) = parse_responsive_track(item)
    {
        return Some(ShelfItem::Track(track));
    }
    parse_responsive_browse(item).map(ShelfItem::Browse)
}

fn parse_responsive_track(item: &Value) -> Option<Track> {
    let video_id = extract_responsive_video_id(item)?;
    let title = flex_column_text(item, 0)?;
    if title.is_empty() {
        return None;
    }

    let mut artist = String::new();
    let mut artist_browse_id: Option<String> = None;
    let mut album: Option<String> = None;
    let mut album_browse_id: Option<String> = None;
    let mut duration_text: Option<String> = None;

    if let Some(fixed_cols) = item.get("fixedColumns").and_then(Value::as_array) {
        for col in fixed_cols {
            let text = col
                .pointer("/musicResponsiveListItemFixedColumnRenderer/text")
                .map(runs_text)
                .unwrap_or_default();
            if parse_duration_secs(&text).is_some() {
                duration_text = Some(text);
                break;
            }
        }
    }

    if let Some(flex_cols) = item.get("flexColumns").and_then(Value::as_array) {
        for (idx, col) in flex_cols.iter().enumerate().skip(1) {
            let Some(text_obj) = col.pointer("/musicResponsiveListItemFlexColumnRenderer/text")
            else {
                continue;
            };
            let full_text = runs_text(text_obj);
            if full_text.is_empty() {
                continue;
            }
            let runs = text_obj
                .get("runs")
                .and_then(Value::as_array)
                .map(Vec::as_slice);

            if idx == 1 {
                let parsed = parse_subtitle_metadata(runs, &full_text);
                if artist.is_empty() && !parsed.artist.is_empty() {
                    artist = parsed.artist;
                }
                if artist_browse_id.is_none() {
                    artist_browse_id = parsed.artist_browse_id;
                }
                if album.is_none() {
                    album = parsed.album;
                }
                if album_browse_id.is_none() {
                    album_browse_id = parsed.album_browse_id;
                }
                if duration_text.is_none() {
                    duration_text = parsed.duration;
                }
            } else {
                if let Some(runs) = runs {
                    for run in runs {
                        let text = run.get("text").and_then(Value::as_str).unwrap_or("").trim();
                        if text.is_empty() || is_separator(text) {
                            continue;
                        }
                        if duration_text.is_none() && parse_duration_secs(text).is_some() {
                            duration_text = Some(text.to_string());
                            continue;
                        }
                        if let Some((bid, page_type)) = run_browse_endpoint(run) {
                            if is_album_browse_endpoint(bid, page_type) {
                                if album.is_none() {
                                    album = Some(text.to_string());
                                }
                                if album_browse_id.is_none() {
                                    album_browse_id = Some(bid.to_string());
                                }
                            } else if is_artist_browse_endpoint(bid, page_type) {
                                if artist.is_empty() {
                                    artist = text.to_string();
                                }
                                if artist_browse_id.is_none() {
                                    artist_browse_id = Some(bid.to_string());
                                }
                            }
                        }
                    }
                }
                let trimmed = full_text.trim();
                if duration_text.is_none() && parse_duration_secs(trimmed).is_some() {
                    duration_text = Some(trimmed.to_string());
                } else if album.is_none()
                    && !is_metadata_noise(trimmed)
                    && trimmed != artist
                    && !is_media_type_label(trimmed)
                {
                    album = Some(trimmed.to_string());
                }
            }
        }
    }

    if artist_browse_id.is_none() || album_browse_id.is_none() {
        let (menu_artist_id, menu_album_id) = extract_menu_browse_ids(item);
        if artist_browse_id.is_none() {
            artist_browse_id = menu_artist_id;
        }
        if album_browse_id.is_none() {
            album_browse_id = menu_album_id;
        }
    }

    let duration_secs = duration_text.as_deref().and_then(parse_duration_secs);
    let thumbnail_url = extract_thumbnail(item);
    let playlist_id = extract_responsive_playlist_id(item);
    let set_video_id = extract_responsive_set_video_id(item);
    let is_liked = extract_is_liked(item);

    Some(Track {
        provider: MusicProvider::YouTubeMusic,
        video_id,
        title,
        artist,
        artist_browse_id,
        album,
        album_browse_id,
        duration_text,
        duration_secs,
        thumbnail_url,
        playlist_id,
        set_video_id,
        is_liked,
    })
}

fn parse_responsive_browse(item: &Value) -> Option<BrowseSummary> {
    parse_responsive_browse_with_page_type(item).map(|(summary, _)| summary)
}

fn parse_responsive_browse_with_page_type(item: &Value) -> Option<(BrowseSummary, Option<&str>)> {
    let browse = item
        .pointer("/navigationEndpoint/browseEndpoint")
        .or_else(|| {
            item.pointer(
                "/flexColumns/0/musicResponsiveListItemFlexColumnRenderer/text/runs/0/navigationEndpoint/browseEndpoint",
            )
        })?;
    let browse_id = browse
        .get("browseId")
        .and_then(Value::as_str)
        .map(normalize_artist_browse_id)
        .filter(|s| !s.is_empty())?;
    let title = flex_column_text(item, 0)?;
    if title.is_empty() {
        return None;
    }

    let (subtitle, subtitle_runs) = flex_column_text_and_runs(item, 1)
        .or_else(|| flex_column_text_and_runs(item, 2))
        .unwrap_or_else(|| (String::new(), None));
    let page_type = extract_page_type(browse);
    let kind = infer_browse_kind(browse_id, page_type, &subtitle);
    let thumbnail_url = extract_thumbnail(item);
    let playlist_id = item
        .pointer("/overlay/musicItemThumbnailOverlayRenderer/content/musicPlayButtonRenderer/playNavigationEndpoint/watchPlaylistEndpoint/playlistId")
        .or_else(|| {
            item.pointer("/overlay/musicItemThumbnailOverlayRenderer/content/musicPlayButtonRenderer/playNavigationEndpoint/watchEndpoint/playlistId")
        })
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .or_else(|| browse_id
                .strip_prefix("VL")
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned));

    let (mut artist_browse_id, mut artist_name) =
        extract_browse_artist_metadata(item, kind, subtitle_runs, &subtitle);
    if kind != BrowseKind::Artist
        && (artist_browse_id.is_none() || artist_name.is_none())
        && let Some((_, col2_runs)) = flex_column_text_and_runs(item, 2)
    {
        let (col2_id, col2_name) = extract_artist_from_runs(col2_runs);
        if artist_browse_id.is_none() {
            artist_browse_id = col2_id;
        }
        if artist_name.is_none() {
            artist_name = col2_name;
        }
    }

    Some((
        BrowseSummary {
            provider: MusicProvider::YouTubeMusic,
            browse_id: browse_id.to_string(),
            title,
            subtitle,
            kind,
            thumbnail_url,
            playlist_id,
            artist_browse_id,
            artist_name,
        },
        page_type,
    ))
}

fn parse_playlist_panel_video(renderer: &Value, default_playlist_id: &str) -> Option<Track> {
    let video_id = renderer
        .get("videoId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())?
        .to_string();
    let title = renderer
        .get("title")
        .map(runs_text)
        .filter(|s| !s.is_empty())?;

    let short_byline = renderer
        .get("shortBylineText")
        .map(runs_text)
        .unwrap_or_default();
    let short_runs = renderer
        .pointer("/shortBylineText/runs")
        .and_then(Value::as_array)
        .map(Vec::as_slice);
    let long_byline = renderer
        .get("longBylineText")
        .map(runs_text)
        .unwrap_or_default();
    let long_runs = renderer
        .pointer("/longBylineText/runs")
        .and_then(Value::as_array)
        .map(Vec::as_slice);

    let long_parsed = parse_subtitle_metadata(long_runs, &long_byline);
    let short_parsed = parse_subtitle_metadata(short_runs, &short_byline);
    let artist = if !short_byline.is_empty() {
        short_byline
    } else {
        long_parsed.artist
    };
    let mut artist_browse_id = long_parsed
        .artist_browse_id
        .or(short_parsed.artist_browse_id);
    let album = long_parsed.album.or(short_parsed.album);
    let mut album_browse_id = long_parsed
        .album_browse_id
        .or(short_parsed.album_browse_id);
    if artist_browse_id.is_none() || album_browse_id.is_none() {
        let (menu_artist_id, menu_album_id) = extract_menu_browse_ids(renderer);
        if artist_browse_id.is_none() {
            artist_browse_id = menu_artist_id;
        }
        if album_browse_id.is_none() {
            album_browse_id = menu_album_id;
        }
    }

    let duration_text = renderer
        .get("lengthText")
        .map(runs_text)
        .filter(|s| !s.is_empty());
    let duration_secs = duration_text.as_deref().and_then(parse_duration_secs);
    let thumbnail_url = extract_thumbnail(renderer);
    let playlist_id = renderer
        .pointer("/navigationEndpoint/watchEndpoint/playlistId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .or_else(|| Some(default_playlist_id.to_string()));
    let set_video_id = renderer
        .get("playlistSetVideoId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);

    Some(Track {
        provider: MusicProvider::YouTubeMusic,
        video_id,
        title,
        artist,
        artist_browse_id,
        album,
        album_browse_id,
        duration_text,
        duration_secs,
        thumbnail_url,
        playlist_id,
        set_video_id,
        is_liked: extract_is_liked(renderer),
    })
}

fn extract_responsive_video_id(item: &Value) -> Option<String> {
    let candidates = [
        item.pointer("/playlistItemData/videoId"),
        item.pointer(
            "/overlay/musicItemThumbnailOverlayRenderer/content/musicPlayButtonRenderer/playNavigationEndpoint/watchEndpoint/videoId",
        ),
        item.pointer(
            "/flexColumns/0/musicResponsiveListItemFlexColumnRenderer/text/runs/0/navigationEndpoint/watchEndpoint/videoId",
        ),
        item.pointer("/navigationEndpoint/watchEndpoint/videoId"),
    ];
    candidates
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .find(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

fn extract_responsive_playlist_id(item: &Value) -> Option<String> {
    let candidates = [
        item.pointer(
            "/overlay/musicItemThumbnailOverlayRenderer/content/musicPlayButtonRenderer/playNavigationEndpoint/watchEndpoint/playlistId",
        ),
        item.pointer(
            "/flexColumns/0/musicResponsiveListItemFlexColumnRenderer/text/runs/0/navigationEndpoint/watchEndpoint/playlistId",
        ),
        item.pointer("/navigationEndpoint/watchEndpoint/playlistId"),
    ];
    candidates
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .find(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

fn extract_responsive_set_video_id(item: &Value) -> Option<String> {
    if let Some(id) = item
        .pointer("/playlistItemData/playlistSetVideoId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some(id.to_string());
    }

    let menu_items = item
        .pointer("/menu/menuRenderer/items")
        .and_then(Value::as_array)?;
    for entry in menu_items {
        let Some(actions) = entry
            .pointer("/menuServiceItemRenderer/serviceEndpoint/playlistEditEndpoint/actions")
            .and_then(Value::as_array)
        else {
            continue;
        };
        for action in actions {
            if action.get("action").and_then(Value::as_str) == Some("ACTION_REMOVE_VIDEO")
                && let Some(set_id) = action
                    .get("setVideoId")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            {
                return Some(set_id.to_string());
            }
        }
    }

    None
}

fn build_create_playlist_body(
    title: &str,
    description: &str,
    privacy: PlaylistPrivacy,
    video_ids: &[String],
) -> Value {
    let mut payload = Map::new();
    payload.insert("title".to_string(), Value::String(title.to_string()));
    payload.insert(
        "privacyStatus".to_string(),
        Value::String(privacy.innertube_status().to_string()),
    );
    payload.insert(
        "description".to_string(),
        Value::String(description.to_string()),
    );
    if !video_ids.is_empty() {
        payload.insert(
            "videoIds".to_string(),
            Value::Array(
                video_ids
                    .iter()
                    .map(|id| Value::String(id.clone()))
                    .collect(),
            ),
        );
    }
    Value::Object(payload)
}

fn build_add_to_playlist_body(playlist_id: &str, video_ids: &[String]) -> Value {
    let actions: Vec<Value> = video_ids
        .iter()
        .map(|vid| {
            json!({
                "action": "ACTION_ADD_VIDEO",
                "addedVideoId": vid,
            })
        })
        .collect();
    json!({
        "playlistId": playlist_id,
        "actions": actions,
    })
}

fn build_remove_from_playlist_body(playlist_id: &str, items: &[(String, String)]) -> Value {
    let actions: Vec<Value> = items
        .iter()
        .map(|(vid, set_vid)| {
            json!({
                "action": "ACTION_REMOVE_VIDEO",
                "setVideoId": set_vid,
                "removedVideoId": vid,
            })
        })
        .collect();
    json!({
        "playlistId": playlist_id,
        "actions": actions,
    })
}

fn extract_created_playlist_id(resp: &Value) -> Option<String> {
    if let Some(id) = resp
        .get("playlistId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some(id.to_string());
    }

    if let Some(actions) = resp.get("actions").and_then(Value::as_array) {
        for action in actions {
            if let Some(popup) = action.get("openPopupAction")
                && let Some(id) = find_non_empty_string_field(popup, "playlistId")
            {
                return Some(id);
            }
            if let Some(id) = find_non_empty_string_field(action, "playlistId") {
                return Some(id);
            }
        }
    }

    None
}

fn find_non_empty_string_field(value: &Value, key: &str) -> Option<String> {
    match value {
        Value::Object(map) => {
            if let Some(val) = map
                .get(key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                return Some(val.to_string());
            }
            for child in map.values() {
                if let Some(found) = find_non_empty_string_field(child, key) {
                    return Some(found);
                }
            }
            None
        }
        Value::Array(items) => {
            for item in items {
                if let Some(found) = find_non_empty_string_field(item, key) {
                    return Some(found);
                }
            }
            None
        }
        _ => None,
    }
}

fn validate_edit_playlist_response(resp: &Value, action_label: &str) -> Result<(), String> {
    if let Some(err_msg) = resp
        .pointer("/error/message")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Err(format!("YouTube Music failed to {action_label}: {err_msg}"));
    }

    if resp
        .get("status")
        .and_then(Value::as_str)
        .is_some_and(|status| status.eq_ignore_ascii_case("STATUS_FAILED"))
    {
        let detail = resp
            .get("actions")
            .and_then(Value::as_array)
            .and_then(|actions| {
                actions.iter().find_map(|action| {
                    action
                        .pointer("/addToToastAction/item/notificationTextRenderer/text")
                        .map(runs_text)
                        .filter(|s| !s.is_empty())
                })
            });
        return Err(match detail {
            Some(msg) => format!("YouTube Music failed to {action_label}: {msg}"),
            None => format!("YouTube Music failed to {action_label}."),
        });
    }

    Ok(())
}

fn format_playlist_count_subtitle(count: usize) -> String {
    let noun = if count == 1 { "song" } else { "songs" };
    format!("{count} {noun}")
}

fn extract_is_liked(item: &Value) -> bool {
    let Some(menu_items) = item
        .pointer("/menu/menuRenderer/items")
        .and_then(Value::as_array)
    else {
        return false;
    };

    for entry in menu_items {
        let Some(toggle) = entry.get("toggleMenuServiceItemRenderer") else {
            continue;
        };
        let default_icon = toggle
            .pointer("/defaultIcon/iconType")
            .and_then(Value::as_str);
        let toggled_icon = toggle
            .pointer("/toggledIcon/iconType")
            .and_then(Value::as_str);
        let is_like_toggle =
            matches!(default_icon, Some("LIKE" | "FAVORITE")) || matches!(toggled_icon, Some("LIKE" | "FAVORITE"));
        if !is_like_toggle {
            continue;
        }
        if toggle
            .get("isToggled")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            return true;
        }
        if toggle
            .pointer("/defaultServiceEndpoint/likeEndpoint/status")
            .and_then(Value::as_str)
            == Some("INDIFFERENT")
        {
            return true;
        }
    }

    false
}

fn infer_browse_kind(browse_id: &str, page_type: Option<&str>, subtitle: &str) -> BrowseKind {
    let browse_id = normalize_artist_browse_id(browse_id);
    if let Some(pt) = page_type {
        match pt {
            "MUSIC_PAGE_TYPE_ALBUM" | "MUSIC_PAGE_TYPE_AUDIOBOOK" => return BrowseKind::Album,
            "MUSIC_PAGE_TYPE_ARTIST" | "MUSIC_PAGE_TYPE_USER_CHANNEL" => return BrowseKind::Artist,
            "MUSIC_PAGE_TYPE_PLAYLIST" => return BrowseKind::Playlist,
            _ => {}
        }
    }

    if browse_id.starts_with("MPREb_") || browse_id.starts_with("OLAK") {
        return BrowseKind::Album;
    }
    if browse_id.starts_with("UC") {
        return BrowseKind::Artist;
    }
    if browse_id.starts_with("VL")
        || browse_id.starts_with("RDCLAK")
        || browse_id.starts_with("PL")
        || browse_id.starts_with("LM")
    {
        return BrowseKind::Playlist;
    }

    let lower = subtitle.trim().to_ascii_lowercase();
    let first_token = lower
        .split(|c: char| c.is_whitespace() || matches!(c, '•' | '·' | '|' | '/' | ','))
        .next()
        .unwrap_or("");
    if lower.starts_with("album") || lower.starts_with("single") || first_token == "ep" {
        BrowseKind::Album
    } else if lower.starts_with("artist") {
        BrowseKind::Artist
    } else {
        BrowseKind::Playlist
    }
}

#[derive(Default)]
struct ParsedSubtitleMetadata {
    artist: String,
    artist_browse_id: Option<String>,
    album: Option<String>,
    album_browse_id: Option<String>,
    duration: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SubtitleSegmentKind {
    Unclassified,
    Artist,
    Album,
}

struct SubtitleSegment {
    text: String,
    kind: SubtitleSegmentKind,
    artist_browse_id: Option<String>,
    album_browse_id: Option<String>,
}

fn is_artist_browse_endpoint(browse_id: &str, page_type: Option<&str>) -> bool {
    let browse_id = normalize_artist_browse_id(browse_id);
    browse_id.len() > 2
        && (matches!(
            page_type,
            Some("MUSIC_PAGE_TYPE_ARTIST" | "MUSIC_PAGE_TYPE_USER_CHANNEL")
        ) || browse_id.starts_with("UC"))
}

fn is_album_browse_endpoint(browse_id: &str, page_type: Option<&str>) -> bool {
    !browse_id.is_empty()
        && (page_type == Some("MUSIC_PAGE_TYPE_ALBUM") || browse_id.starts_with("MPREb_"))
}

fn extract_menu_browse_ids(item: &Value) -> (Option<String>, Option<String>) {
    let mut artist_browse_id: Option<String> = None;
    let mut album_browse_id: Option<String> = None;

    let Some(menu_items) = item
        .pointer("/menu/menuRenderer/items")
        .and_then(Value::as_array)
    else {
        return (None, None);
    };

    for entry in menu_items {
        let Some(nav_item) = entry.get("menuNavigationItemRenderer") else {
            continue;
        };
        let Some((browse_id, page_type)) = run_browse_endpoint(nav_item) else {
            continue;
        };
        if artist_browse_id.is_none() && is_artist_browse_endpoint(browse_id, page_type) {
            artist_browse_id = Some(browse_id.to_string());
        } else if album_browse_id.is_none() && is_album_browse_endpoint(browse_id, page_type) {
            album_browse_id = Some(browse_id.to_string());
        }
        if artist_browse_id.is_some() && album_browse_id.is_some() {
            break;
        }
    }

    (artist_browse_id, album_browse_id)
}

fn extract_artist_from_runs(runs: Option<&[Value]>) -> (Option<String>, Option<String>) {
    let Some(runs) = runs else {
        return (None, None);
    };
    let mut artist_browse_id: Option<String> = None;
    let mut artist_names: Vec<String> = Vec::new();
    for run in runs {
        let text = run.get("text").and_then(Value::as_str).unwrap_or("").trim();
        if text.is_empty() || is_separator(text) {
            continue;
        }
        if let Some((bid, page_type)) = run_browse_endpoint(run)
            && is_artist_browse_endpoint(bid, page_type)
        {
            if artist_browse_id.is_none() {
                artist_browse_id = Some(bid.to_string());
            }
            if !artist_names.iter().any(|existing| existing == text) {
                artist_names.push(text.to_string());
            }
        }
    }
    let artist_name = if artist_names.is_empty() {
        None
    } else {
        Some(artist_names.join(", "))
    };
    (artist_browse_id, artist_name)
}

fn extract_browse_artist_metadata(
    item: &Value,
    kind: BrowseKind,
    runs: Option<&[Value]>,
    subtitle: &str,
) -> (Option<String>, Option<String>) {
    if kind == BrowseKind::Artist {
        return (None, None);
    }

    let (mut artist_browse_id, mut artist_name) = extract_artist_from_runs(runs);

    if kind == BrowseKind::Album {
        if artist_browse_id.is_none() {
            let (menu_artist_id, _) = extract_menu_browse_ids(item);
            artist_browse_id = menu_artist_id;
        }
        if artist_name.is_none() || artist_browse_id.is_none() {
            let parsed = parse_subtitle_metadata(runs, subtitle);
            if artist_name.is_none() && !parsed.artist.is_empty() {
                artist_name = Some(parsed.artist);
            }
            if artist_browse_id.is_none() {
                artist_browse_id = parsed.artist_browse_id;
            }
        }
    }

    (artist_browse_id, artist_name)
}

fn parse_subtitle_metadata(
    runs: Option<&[Value]>,
    fallback_text: &str,
) -> ParsedSubtitleMetadata {
    let mut out = ParsedSubtitleMetadata::default();

    if let Some(runs) = runs {
        let mut segments: Vec<SubtitleSegment> = Vec::new();
        let mut current_text = String::new();
        let mut current_kind = SubtitleSegmentKind::Unclassified;
        let mut current_artist_browse_id: Option<String> = None;
        let mut current_album_browse_id: Option<String> = None;

        for run in runs {
            let text = run.get("text").and_then(Value::as_str).unwrap_or("");
            if is_separator(text) {
                let trimmed = current_text.trim();
                if !trimmed.is_empty() {
                    segments.push(SubtitleSegment {
                        text: trimmed.to_string(),
                        kind: current_kind,
                        artist_browse_id: current_artist_browse_id.take(),
                        album_browse_id: current_album_browse_id.take(),
                    });
                } else {
                    current_artist_browse_id = None;
                    current_album_browse_id = None;
                }
                current_text.clear();
                current_kind = SubtitleSegmentKind::Unclassified;
            } else {
                current_text.push_str(text);
                if let Some((bid, page_type)) = run_browse_endpoint(run) {
                    if is_artist_browse_endpoint(bid, page_type) {
                        if current_artist_browse_id.is_none() {
                            current_artist_browse_id = Some(bid.to_string());
                        }
                        if current_kind == SubtitleSegmentKind::Unclassified {
                            current_kind = SubtitleSegmentKind::Artist;
                        }
                    } else if is_album_browse_endpoint(bid, page_type) {
                        if current_album_browse_id.is_none() {
                            current_album_browse_id = Some(bid.to_string());
                        }
                        if current_kind == SubtitleSegmentKind::Unclassified {
                            current_kind = SubtitleSegmentKind::Album;
                        }
                    }
                }
            }
        }
        let trimmed = current_text.trim();
        if !trimmed.is_empty() {
            segments.push(SubtitleSegment {
                text: trimmed.to_string(),
                kind: current_kind,
                artist_browse_id: current_artist_browse_id,
                album_browse_id: current_album_browse_id,
            });
        }

        let mut unclassified = Vec::new();
        for seg in segments {
            if parse_duration_secs(&seg.text).is_some() {
                if out.duration.is_none() {
                    out.duration = Some(seg.text);
                }
                continue;
            }
            if seg.kind == SubtitleSegmentKind::Unclassified
                && (is_media_type_label(&seg.text) || is_metadata_noise(&seg.text))
            {
                continue;
            }
            if out.artist_browse_id.is_none() && seg.artist_browse_id.is_some() {
                out.artist_browse_id = seg.artist_browse_id;
            }
            if out.album_browse_id.is_none() && seg.album_browse_id.is_some() {
                out.album_browse_id = seg.album_browse_id;
            }
            match seg.kind {
                SubtitleSegmentKind::Artist => {
                    if out.artist.is_empty() {
                        out.artist = seg.text;
                    }
                }
                SubtitleSegmentKind::Album => {
                    if out.album.is_none() {
                        out.album = Some(seg.text);
                    }
                }
                SubtitleSegmentKind::Unclassified => unclassified.push(seg.text),
            }
        }

        for seg in unclassified {
            if out.artist.is_empty() {
                out.artist = seg;
            } else if out.album.is_none() {
                out.album = Some(seg);
            }
        }

        return out;
    }

    for part in fallback_text.split(['•', '·']) {
        let seg = part.trim();
        if seg.is_empty() {
            continue;
        }
        if parse_duration_secs(seg).is_some() {
            if out.duration.is_none() {
                out.duration = Some(seg.to_string());
            }
            continue;
        }
        if is_media_type_label(seg) || is_metadata_noise(seg) {
            continue;
        }
        if out.artist.is_empty() {
            out.artist = seg.to_string();
        } else if out.album.is_none() {
            out.album = Some(seg.to_string());
        }
    }

    out
}

fn is_separator(text: &str) -> bool {
    let trimmed = text.trim();
    trimmed == "•" || trimmed == "·" || trimmed == "|"
}

fn is_media_type_label(text: &str) -> bool {
    matches!(
        text.trim().to_ascii_lowercase().as_str(),
        "song"
            | "video"
            | "single"
            | "album"
            | "live album"
            | "compilation"
            | "soundtrack"
            | "ep"
            | "playlist"
            | "podcast"
            | "episode"
    )
}

fn is_metadata_noise(text: &str) -> bool {
    let lower = text.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return true;
    }
    if lower.ends_with("plays")
        || lower.ends_with("play")
        || lower.ends_with("views")
        || lower.ends_with("view")
        || lower.ends_with("subscribers")
        || lower.ends_with("monthly audience")
        || lower.ends_with("listeners")
    {
        return true;
    }
    lower.len() == 4 && lower.chars().all(|ch| ch.is_ascii_digit())
}

fn extract_page_type(browse_endpoint: &Value) -> Option<&str> {
    browse_endpoint
        .pointer("/browseEndpointContextSupportedConfigs/browseEndpointContextMusicConfig/pageType")
        .and_then(Value::as_str)
}

fn run_browse_endpoint(run: &Value) -> Option<(&str, Option<&str>)> {
    let browse = run.pointer("/navigationEndpoint/browseEndpoint")?;
    let browse_id = browse
        .get("browseId")
        .and_then(Value::as_str)
        .map(normalize_artist_browse_id)
        .filter(|s| !s.is_empty())?;
    let page_type = extract_page_type(browse);
    Some((browse_id, page_type))
}

fn flex_column_text(item: &Value, index: usize) -> Option<String> {
    flex_column_text_and_runs(item, index).map(|(text, _)| text)
}

fn flex_column_text_and_runs(item: &Value, index: usize) -> Option<(String, Option<&[Value]>)> {
    let col = item.get("flexColumns")?.as_array()?.get(index)?;
    let text_obj = col.pointer("/musicResponsiveListItemFlexColumnRenderer/text")?;
    let text = runs_text(text_obj);
    if text.is_empty() {
        return None;
    }
    let runs = text_obj
        .get("runs")
        .and_then(Value::as_array)
        .map(Vec::as_slice);
    Some((text, runs))
}

fn runs_text(val: &Value) -> String {
    if let Some(runs) = val.get("runs").and_then(Value::as_array) {
        let mut out = String::new();
        for run in runs {
            if let Some(piece) = run.get("text").and_then(Value::as_str) {
                out.push_str(piece);
            }
        }
        return out.trim().to_string();
    }
    val.get("simpleText")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

fn extract_thumbnail(node: &Value) -> Option<String> {
    let pointer_candidates = [
        "/thumbnail/musicThumbnailRenderer/thumbnail/thumbnails",
        "/thumbnail/croppedSquareThumbnailRenderer/thumbnail/thumbnails",
        "/thumbnail/thumbnails",
        "/thumbnailRenderer/musicThumbnailRenderer/thumbnail/thumbnails",
        "/thumbnailRenderer/croppedSquareThumbnailRenderer/thumbnail/thumbnails",
        "/musicThumbnailRenderer/thumbnail/thumbnails",
        "/croppedSquareThumbnailRenderer/thumbnail/thumbnails",
        "/thumbnails",
    ];

    for pointer in pointer_candidates {
        if let Some(thumbs) = node.pointer(pointer).and_then(Value::as_array)
            && let Some(url) = pick_best_thumbnail_url(thumbs)
        {
            return Some(upgrade_thumbnail_url(&url));
        }
    }

    None
}

fn pick_best_thumbnail_url(thumbs: &[Value]) -> Option<String> {
    if thumbs.is_empty() {
        return None;
    }

    let best = thumbs
        .iter()
        .filter_map(|entry| {
            let url = entry.get("url").and_then(Value::as_str)?;
            if url.is_empty() {
                return None;
            }
            let width = entry.get("width").and_then(Value::as_u64).unwrap_or(0);
            let height = entry.get("height").and_then(Value::as_u64).unwrap_or(0);
            Some((width.saturating_mul(height), url))
        })
        .max_by_key(|(area, _)| *area)
        .map(|(_, url)| url.to_string());

    best.or_else(|| {
        thumbs
            .last()
            .and_then(|entry| entry.get("url"))
            .and_then(Value::as_str)
            .filter(|url| !url.is_empty())
            .map(ToOwned::to_owned)
    })
}

fn upgrade_thumbnail_url(raw: &str) -> String {
    let normalized = if raw.starts_with("//") {
        format!("https:{raw}")
    } else {
        raw.to_string()
    };

    if normalized.contains("=w60-h60") {
        normalized.replace("=w60-h60", "=w300-h300")
    } else if normalized.contains("=w120-h120") {
        normalized.replace("=w120-h120", "=w300-h300")
    } else {
        normalized
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn responsive_track_json(video_id: &str, title: &str, artist: &str, duration: &str) -> Value {
        json!({
            "musicResponsiveListItemRenderer": {
                "playlistItemData": { "videoId": video_id },
                "flexColumns": [
                    {
                        "musicResponsiveListItemFlexColumnRenderer": {
                            "text": {
                                "runs": [{ "text": title }]
                            }
                        }
                    },
                    {
                        "musicResponsiveListItemFlexColumnRenderer": {
                            "text": {
                                "runs": [
                                    { "text": artist },
                                    { "text": " • " },
                                    { "text": duration }
                                ]
                            }
                        }
                    }
                ],
                "thumbnail": {
                    "musicThumbnailRenderer": {
                        "thumbnail": {
                            "thumbnails": [
                                { "url": format!("https://lh3.googleusercontent.com/{video_id}=w60-h60"), "width": 60, "height": 60 }
                            ]
                        }
                    }
                }
            }
        })
    }

    #[test]
    fn parse_history_sections_multi_section_collapses_consecutive_duplicates_and_drops_empty() {
        let resp = json!({
            "contents": {
                "singleColumnBrowseResultsRenderer": {
                    "tabs": [
                        {
                            "tabRenderer": {
                                "content": {
                                    "sectionListRenderer": {
                                        "contents": [
                                            {
                                                "musicShelfRenderer": {
                                                    "title": { "runs": [{ "text": "Today" }] },
                                                    "contents": [
                                                        responsive_track_json("vid_a", "Song A", "Artist A", "3:10"),
                                                        responsive_track_json("vid_a", "Song A", "Artist A", "3:10"),
                                                        responsive_track_json("vid_b", "Song B", "Artist B", "4:05"),
                                                        responsive_track_json("vid_a", "Song A", "Artist A", "3:10")
                                                    ]
                                                }
                                            },
                                            {
                                                "musicShelfRenderer": {
                                                    "title": { "runs": [{ "text": "Empty Day" }] },
                                                    "contents": [
                                                        { "musicResponsiveListItemRenderer": { "flexColumns": [] } }
                                                    ]
                                                }
                                            },
                                            {
                                                "musicShelfRenderer": {
                                                    "title": { "runs": [{ "text": "Yesterday" }] },
                                                    "contents": [
                                                        responsive_track_json("vid_c", "Song C", "Artist C", "2:45")
                                                    ]
                                                }
                                            },
                                            {
                                                "itemSectionRenderer": {
                                                    "contents": [
                                                        {
                                                            "musicShelfRenderer": {
                                                                "header": {
                                                                    "musicShelfHeaderRenderer": {
                                                                        "title": { "runs": [{ "text": "Last week" }] }
                                                                    }
                                                                },
                                                                "contents": [
                                                                    responsive_track_json("vid_d", "Song D", "Artist D", "5:00")
                                                                ]
                                                            }
                                                        }
                                                    ]
                                                }
                                            }
                                        ]
                                    }
                                }
                            }
                        }
                    ]
                }
            }
        });

        let sections = parse_history_sections(&resp);
        assert_eq!(sections.len(), 3);

        assert_eq!(sections[0].title, "Today");
        let today_ids: Vec<&str> = sections[0]
            .tracks
            .iter()
            .map(|t| t.video_id.as_str())
            .collect();
        assert_eq!(today_ids, vec!["vid_a", "vid_b", "vid_a"]);
        assert_eq!(sections[0].tracks[0].title, "Song A");
        assert_eq!(sections[0].tracks[0].artist, "Artist A");
        assert_eq!(sections[0].tracks[0].duration_text.as_deref(), Some("3:10"));
        assert_eq!(
            sections[0].tracks[0].thumbnail_url.as_deref(),
            Some("https://lh3.googleusercontent.com/vid_a=w300-h300")
        );

        assert_eq!(sections[1].title, "Yesterday");
        assert_eq!(sections[1].tracks.len(), 1);
        assert_eq!(sections[1].tracks[0].video_id, "vid_c");

        assert_eq!(sections[2].title, "Last week");
        assert_eq!(sections[2].tracks.len(), 1);
        assert_eq!(sections[2].tracks[0].video_id, "vid_d");
    }

    #[test]
    fn parse_history_sections_supports_continuation_and_default_title() {
        let resp = json!({
            "continuationContents": {
                "sectionListContinuation": {
                    "contents": [
                        {
                            "musicShelfRenderer": {
                                "contents": [
                                    responsive_track_json("vid_x", "Track X", "Artist X", "3:00")
                                ]
                            }
                        }
                    ]
                }
            }
        });

        let sections = parse_history_sections(&resp);
        assert_eq!(sections.len(), 1);
        assert_eq!(sections[0].title, "History");
        assert_eq!(sections[0].tracks.len(), 1);
        assert_eq!(sections[0].tracks[0].video_id, "vid_x");
    }

    #[test]
    fn parse_responsive_track_extracts_artist_and_album_browse_ids_from_flex_and_menu() {
        let from_flex = json!({
            "playlistItemData": { "videoId": "vid_flex" },
            "flexColumns": [
                {
                    "musicResponsiveListItemFlexColumnRenderer": {
                        "text": { "runs": [{ "text": "Paranoid Android" }] }
                    }
                },
                {
                    "musicResponsiveListItemFlexColumnRenderer": {
                        "text": {
                            "runs": [
                                {
                                    "text": "Radiohead",
                                    "navigationEndpoint": {
                                        "browseEndpoint": {
                                            "browseId": "UCq19-LqvG35A-30oyAiPiqA",
                                            "browseEndpointContextSupportedConfigs": {
                                                "browseEndpointContextMusicConfig": {
                                                    "pageType": "MUSIC_PAGE_TYPE_ARTIST"
                                                }
                                            }
                                        }
                                    }
                                },
                                { "text": " • " },
                                { "text": "6:23" }
                            ]
                        }
                    }
                },
                {
                    "musicResponsiveListItemFlexColumnRenderer": {
                        "text": {
                            "runs": [
                                {
                                    "text": "OK Computer",
                                    "navigationEndpoint": {
                                        "browseEndpoint": {
                                            "browseId": "MPREb_okcomputer123",
                                            "browseEndpointContextSupportedConfigs": {
                                                "browseEndpointContextMusicConfig": {
                                                    "pageType": "MUSIC_PAGE_TYPE_ALBUM"
                                                }
                                            }
                                        }
                                    }
                                }
                            ]
                        }
                    }
                }
            ]
        });

        let track = parse_responsive_track(&from_flex).expect("parse track from flexColumns");
        assert_eq!(track.artist, "Radiohead");
        assert_eq!(
            track.artist_browse_id.as_deref(),
            Some("UCq19-LqvG35A-30oyAiPiqA")
        );
        assert_eq!(track.album.as_deref(), Some("OK Computer"));
        assert_eq!(
            track.album_browse_id.as_deref(),
            Some("MPREb_okcomputer123")
        );
        assert_eq!(track.duration_text.as_deref(), Some("6:23"));

        let from_menu = json!({
            "playlistItemData": { "videoId": "vid_menu" },
            "flexColumns": [
                {
                    "musicResponsiveListItemFlexColumnRenderer": {
                        "text": { "runs": [{ "text": "Let Down" }] }
                    }
                },
                {
                    "musicResponsiveListItemFlexColumnRenderer": {
                        "text": {
                            "runs": [
                                { "text": "Radiohead" },
                                { "text": " • " },
                                { "text": "OK Computer" },
                                { "text": " • " },
                                { "text": "4:59" }
                            ]
                        }
                    }
                }
            ],
            "menu": {
                "menuRenderer": {
                    "items": [
                        {
                            "menuNavigationItemRenderer": {
                                "text": { "runs": [{ "text": "Go to artist" }] },
                                "navigationEndpoint": {
                                    "browseEndpoint": {
                                        "browseId": "UCmenuArtist999"
                                    }
                                }
                            }
                        },
                        {
                            "menuNavigationItemRenderer": {
                                "text": { "runs": [{ "text": "Go to album" }] },
                                "navigationEndpoint": {
                                    "browseEndpoint": {
                                        "browseId": "MPREb_menuAlbum999"
                                    }
                                }
                            }
                        }
                    ]
                }
            }
        });

        let fallback = parse_responsive_track(&from_menu).expect("parse track with menu fallback");
        assert_eq!(fallback.artist, "Radiohead");
        assert_eq!(fallback.artist_browse_id.as_deref(), Some("UCmenuArtist999"));
        assert_eq!(fallback.album.as_deref(), Some("OK Computer"));
        assert_eq!(
            fallback.album_browse_id.as_deref(),
            Some("MPREb_menuAlbum999")
        );
    }

    #[test]
    fn parse_playlist_panel_video_extracts_artist_and_album_browse_ids() {
        let renderer = json!({
            "videoId": "vid_panel_1",
            "title": { "runs": [{ "text": "Digital Love" }] },
            "shortBylineText": {
                "runs": [
                    {
                        "text": "Daft Punk",
                        "navigationEndpoint": {
                            "browseEndpoint": {
                                "browseId": "UC_daftpunk123",
                                "browseEndpointContextSupportedConfigs": {
                                    "browseEndpointContextMusicConfig": {
                                        "pageType": "MUSIC_PAGE_TYPE_ARTIST"
                                    }
                                }
                            }
                        }
                    }
                ]
            },
            "longBylineText": {
                "runs": [
                    { "text": "Daft Punk" },
                    { "text": " • " },
                    {
                        "text": "Discovery",
                        "navigationEndpoint": {
                            "browseEndpoint": {
                                "browseId": "MPREb_discovery01",
                                "browseEndpointContextSupportedConfigs": {
                                    "browseEndpointContextMusicConfig": {
                                        "pageType": "MUSIC_PAGE_TYPE_ALBUM"
                                    }
                                }
                            }
                        }
                    },
                    { "text": " • " },
                    { "text": "2001" }
                ]
            },
            "lengthText": { "runs": [{ "text": "4:58" }] }
        });

        let track = parse_playlist_panel_video(&renderer, "RDAMVMvid_panel_1")
            .expect("parse playlist panel video");
        assert_eq!(track.title, "Digital Love");
        assert_eq!(track.artist, "Daft Punk");
        assert_eq!(track.artist_browse_id.as_deref(), Some("UC_daftpunk123"));
        assert_eq!(track.album.as_deref(), Some("Discovery"));
        assert_eq!(track.album_browse_id.as_deref(), Some("MPREb_discovery01"));
        assert_eq!(track.duration_text.as_deref(), Some("4:58"));
    }

    #[test]
    fn parse_collection_response_artist_extracts_top_songs_and_discography_excluding_unrelated_shelves() {
        let resp = json!({
            "header": {
                "musicImmersiveHeaderRenderer": {
                    "title": { "runs": [{ "text": "Radiohead" }] },
                    "monthlyListenerCount": { "runs": [{ "text": "23.4M monthly audience" }] },
                    "description": {
                        "runs": [{ "text": "Radiohead are an English rock band formed in Abingdon, Oxfordshire, in 1985..." }]
                    }
                }
            },
            "contents": {
                "singleColumnBrowseResultsRenderer": {
                    "tabs": [
                        {
                            "tabRenderer": {
                                "content": {
                                    "sectionListRenderer": {
                                        "contents": [
                                            {
                                                "musicShelfRenderer": {
                                                    "title": { "runs": [{ "text": "Songs" }] },
                                                    "contents": [
                                                        responsive_track_json("vid_song_1", "Creep", "Radiohead", "3:59"),
                                                        responsive_track_json("vid_song_2", "Karma Police", "", "4:24")
                                                    ]
                                                }
                                            },
                                            {
                                                "musicShelfRenderer": {
                                                    "title": { "runs": [{ "text": "Videos" }] },
                                                    "contents": [
                                                        responsive_track_json("vid_mv_1", "Creep (Official Video)", "Radiohead", "4:01")
                                                    ]
                                                }
                                            },
                                            {
                                                "musicCarouselShelfRenderer": {
                                                    "header": {
                                                        "musicCarouselShelfBasicHeaderRenderer": {
                                                            "title": { "runs": [{ "text": "Albums" }] }
                                                        }
                                                    },
                                                    "contents": [
                                                        {
                                                            "musicTwoRowItemRenderer": {
                                                                "title": { "runs": [{ "text": "In Rainbows" }] },
                                                                "subtitle": { "runs": [{ "text": "Album" }, { "text": " • " }, { "text": "2007" }] },
                                                                "navigationEndpoint": {
                                                                    "browseEndpoint": {
                                                                        "browseId": "MPREb_inrainbows",
                                                                        "browseEndpointContextSupportedConfigs": {
                                                                            "browseEndpointContextMusicConfig": {
                                                                                "pageType": "MUSIC_PAGE_TYPE_ALBUM"
                                                                            }
                                                                        }
                                                                    }
                                                                }
                                                            }
                                                        }
                                                    ]
                                                }
                                            },
                                            {
                                                "musicCarouselShelfRenderer": {
                                                    "header": {
                                                        "musicCarouselShelfBasicHeaderRenderer": {
                                                            "title": { "runs": [{ "text": "Singles" }] }
                                                        }
                                                    },
                                                    "contents": [
                                                        {
                                                            "musicTwoRowItemRenderer": {
                                                                "title": { "runs": [{ "text": "Spectre" }] },
                                                                "subtitle": { "runs": [{ "text": "Single" }, { "text": " • " }, { "text": "2015" }] },
                                                                "navigationEndpoint": {
                                                                    "browseEndpoint": {
                                                                        "browseId": "MPREb_spectre",
                                                                        "browseEndpointContextSupportedConfigs": {
                                                                            "browseEndpointContextMusicConfig": {
                                                                                "pageType": "MUSIC_PAGE_TYPE_ALBUM"
                                                                            }
                                                                        }
                                                                    }
                                                                }
                                                            }
                                                        }
                                                    ]
                                                }
                                            },
                                            {
                                                "musicCarouselShelfRenderer": {
                                                    "header": {
                                                        "musicCarouselShelfBasicHeaderRenderer": {
                                                            "title": { "runs": [{ "text": "Videos" }] }
                                                        }
                                                    },
                                                    "contents": [
                                                        {
                                                            "musicTwoRowItemRenderer": {
                                                                "title": { "runs": [{ "text": "Live From The Basement" }] },
                                                                "subtitle": { "runs": [{ "text": "Album" }, { "text": " • " }, { "text": "2008" }] },
                                                                "navigationEndpoint": {
                                                                    "browseEndpoint": {
                                                                        "browseId": "MPREb_video_should_skip",
                                                                        "browseEndpointContextSupportedConfigs": {
                                                                            "browseEndpointContextMusicConfig": {
                                                                                "pageType": "MUSIC_PAGE_TYPE_ALBUM"
                                                                            }
                                                                        }
                                                                    }
                                                                }
                                                            }
                                                        }
                                                    ]
                                                }
                                            },
                                            {
                                                "musicCarouselShelfRenderer": {
                                                    "header": {
                                                        "musicCarouselShelfBasicHeaderRenderer": {
                                                            "title": { "runs": [{ "text": "Fans might also like" }] }
                                                        }
                                                    },
                                                    "contents": [
                                                        {
                                                            "musicTwoRowItemRenderer": {
                                                                "title": { "runs": [{ "text": "Thom Yorke" }] },
                                                                "subtitle": { "runs": [{ "text": "1.5M monthly audience" }] },
                                                                "navigationEndpoint": {
                                                                    "browseEndpoint": {
                                                                        "browseId": "UC_thomyorke",
                                                                        "browseEndpointContextSupportedConfigs": {
                                                                            "browseEndpointContextMusicConfig": {
                                                                                "pageType": "MUSIC_PAGE_TYPE_ARTIST"
                                                                            }
                                                                        }
                                                                    }
                                                                }
                                                            }
                                                        },
                                                        {
                                                            "musicTwoRowItemRenderer": {
                                                                "title": { "runs": [{ "text": "Related Album" }] },
                                                                "subtitle": { "runs": [{ "text": "Album" }] },
                                                                "navigationEndpoint": {
                                                                    "browseEndpoint": {
                                                                        "browseId": "MPREb_related_should_skip",
                                                                        "browseEndpointContextSupportedConfigs": {
                                                                            "browseEndpointContextMusicConfig": {
                                                                                "pageType": "MUSIC_PAGE_TYPE_ALBUM"
                                                                            }
                                                                        }
                                                                    }
                                                                }
                                                            }
                                                        }
                                                    ]
                                                }
                                            }
                                        ]
                                    }
                                }
                            }
                        }
                    ]
                }
            }
        });

        let detail = parse_collection_response("UCq19-LqvG35A-30oyAiPiqA", &resp);
        assert_eq!(detail.kind, BrowseKind::Artist);
        assert_eq!(detail.title, "Radiohead");
        assert_eq!(detail.subtitle, "23.4M monthly audience");
        assert_eq!(detail.artist_name.as_deref(), Some("Radiohead"));
        assert_eq!(
            detail.artist_browse_id.as_deref(),
            Some("UCq19-LqvG35A-30oyAiPiqA")
        );

        let track_ids: Vec<&str> = detail.tracks.iter().map(|t| t.video_id.as_str()).collect();
        assert_eq!(track_ids, vec!["vid_song_1", "vid_song_2"]);
        assert_eq!(detail.tracks[1].artist, "Radiohead");
        assert_eq!(
            detail.tracks[0].artist_browse_id.as_deref(),
            Some("UCq19-LqvG35A-30oyAiPiqA")
        );

        let album_ids: Vec<&str> = detail.albums.iter().map(|a| a.browse_id.as_str()).collect();
        assert_eq!(album_ids, vec!["MPREb_inrainbows", "MPREb_spectre"]);
        assert_eq!(detail.albums[0].artist_name.as_deref(), Some("Radiohead"));
        assert_eq!(
            detail.albums[0].artist_browse_id.as_deref(),
            Some("UCq19-LqvG35A-30oyAiPiqA")
        );
        assert_eq!(detail.albums[1].artist_name.as_deref(), Some("Radiohead"));
        assert_eq!(
            detail.albums[1].artist_browse_id.as_deref(),
            Some("UCq19-LqvG35A-30oyAiPiqA")
        );
    }

    #[test]
    fn extract_album_header_and_collection_captures_artist_from_strapline() {
        let resp = json!({
            "contents": {
                "twoColumnBrowseResultsRenderer": {
                    "tabs": [
                        {
                            "tabRenderer": {
                                "content": {
                                    "sectionListRenderer": {
                                        "contents": [
                                            {
                                                "musicResponsiveHeaderRenderer": {
                                                    "title": { "runs": [{ "text": "Random Access Memories" }] },
                                                    "straplineTextOne": {
                                                        "runs": [
                                                            {
                                                                "text": "Daft Punk",
                                                                "navigationEndpoint": {
                                                                    "browseEndpoint": {
                                                                        "browseId": "UC_daftpunk123",
                                                                        "browseEndpointContextSupportedConfigs": {
                                                                            "browseEndpointContextMusicConfig": {
                                                                                "pageType": "MUSIC_PAGE_TYPE_ARTIST"
                                                                            }
                                                                        }
                                                                    }
                                                                }
                                                            }
                                                        ]
                                                    },
                                                    "subtitle": {
                                                        "runs": [
                                                            { "text": "Album" },
                                                            { "text": " • " },
                                                            { "text": "2013" }
                                                        ]
                                                    }
                                                }
                                            }
                                        ]
                                    }
                                }
                            }
                        }
                    ],
                    "secondaryContents": {
                        "sectionListRenderer": {
                            "contents": [
                                {
                                    "musicShelfRenderer": {
                                        "contents": [
                                            responsive_track_json("vid_ram_1", "Give Life Back to Music", "", "4:35")
                                        ]
                                    }
                                }
                            ]
                        }
                    }
                }
            }
        });

        let detail = parse_collection_response("MPREb_ram2013", &resp);
        assert_eq!(detail.kind, BrowseKind::Album);
        assert_eq!(detail.title, "Random Access Memories");
        assert_eq!(detail.artist_name.as_deref(), Some("Daft Punk"));
        assert_eq!(detail.artist_browse_id.as_deref(), Some("UC_daftpunk123"));
        assert!(detail.albums.is_empty());
        assert_eq!(detail.tracks.len(), 1);
        assert_eq!(detail.tracks[0].artist, "Daft Punk");
        assert_eq!(
            detail.tracks[0].artist_browse_id.as_deref(),
            Some("UC_daftpunk123")
        );
        assert_eq!(
            detail.tracks[0].album.as_deref(),
            Some("Random Access Memories")
        );
        assert_eq!(
            detail.tracks[0].album_browse_id.as_deref(),
            Some("MPREb_ram2013")
        );
    }

    fn two_row_album_json(browse_id: &str, title: &str, subtitle_parts: &[&str]) -> Value {
        let mut runs = Vec::new();
        for (idx, part) in subtitle_parts.iter().enumerate() {
            if idx > 0 {
                runs.push(json!({ "text": " • " }));
            }
            runs.push(json!({ "text": part }));
        }
        json!({
            "musicTwoRowItemRenderer": {
                "title": { "runs": [{ "text": title }] },
                "subtitle": { "runs": runs },
                "navigationEndpoint": {
                    "browseEndpoint": {
                        "browseId": browse_id,
                        "browseEndpointContextSupportedConfigs": {
                            "browseEndpointContextMusicConfig": {
                                "pageType": "MUSIC_PAGE_TYPE_ALBUM"
                            }
                        }
                    }
                }
            }
        })
    }

    #[test]
    fn parse_collection_response_artist_filters_non_discography_and_resolves_music_header_renderer()
    {
        let resp = json!({
            "header": {
                "musicImmersiveHeaderRenderer": {
                    "title": { "runs": [{ "text": "Daft Punk" }] }
                }
            },
            "contents": {
                "singleColumnBrowseResultsRenderer": {
                    "tabs": [
                        {
                            "tabRenderer": {
                                "content": {
                                    "sectionListRenderer": {
                                        "contents": [
                                            {
                                                "musicShelfRenderer": {
                                                    "header": {
                                                        "musicHeaderRenderer": {
                                                            "title": { "runs": [{ "text": "Songs" }] }
                                                        }
                                                    },
                                                    "contents": [
                                                        responsive_track_json("vid_dp_1", "One More Time", "Daft Punk", "5:20")
                                                    ]
                                                }
                                            },
                                            {
                                                "musicCarouselShelfRenderer": {
                                                    "header": {
                                                        "musicHeaderRenderer": {
                                                            "title": { "runs": [{ "text": "Albums" }] }
                                                        }
                                                    },
                                                    "contents": [
                                                        two_row_album_json("MPREb_discovery01", "Discovery", &["Album", "2001"])
                                                    ]
                                                }
                                            },
                                            {
                                                "musicCarouselShelfRenderer": {
                                                    "header": {
                                                        "musicHeaderRenderer": {
                                                            "title": { "runs": [{ "text": "Singles" }] }
                                                        }
                                                    },
                                                    "contents": [
                                                        two_row_album_json("MPREb_getlucky", "Get Lucky", &["Single", "2013"])
                                                    ]
                                                }
                                            },
                                            {
                                                "musicCarouselShelfRenderer": {
                                                    "header": {
                                                        "musicHeaderRenderer": {
                                                            "title": { "runs": [{ "text": "Appears on" }] }
                                                        }
                                                    },
                                                    "contents": [
                                                        two_row_album_json("MPREb_appears_on", "French Touch Hits", &["Compilation", "2010"])
                                                    ]
                                                }
                                            },
                                            {
                                                "musicCarouselShelfRenderer": {
                                                    "header": {
                                                        "musicCarouselShelfBasicHeaderRenderer": {
                                                            "title": { "runs": [{ "text": "Live performances" }] }
                                                        }
                                                    },
                                                    "contents": [
                                                        two_row_album_json("MPREb_live_perf", "Alive 2007", &["Live album", "2007"])
                                                    ]
                                                }
                                            },
                                            {
                                                "musicCarouselShelfRenderer": {
                                                    "header": {
                                                        "musicHeaderRenderer": {
                                                            "title": { "runs": [{ "text": "From your library" }] }
                                                        }
                                                    },
                                                    "contents": [
                                                        two_row_album_json("MPREb_from_library", "Saved Album", &["Album", "2015"])
                                                    ]
                                                }
                                            },
                                            {
                                                "musicCarouselShelfRenderer": {
                                                    "contents": [
                                                        two_row_album_json("MPREb_untitled_shelf", "Untitled Carousel Album", &["Album", "2018"])
                                                    ]
                                                }
                                            }
                                        ]
                                    }
                                }
                            }
                        }
                    ]
                }
            }
        });

        let detail = parse_collection_response("UC_daftpunk123", &resp);
        assert_eq!(detail.kind, BrowseKind::Artist);
        assert_eq!(detail.tracks.len(), 1);
        assert_eq!(detail.tracks[0].video_id, "vid_dp_1");

        let album_ids: Vec<&str> = detail.albums.iter().map(|a| a.browse_id.as_str()).collect();
        assert_eq!(album_ids, vec!["MPREb_discovery01", "MPREb_getlucky"]);

        let shelf_with_basic_header = json!({
            "header": {
                "musicCarouselShelfBasicHeaderRenderer": {
                    "title": { "runs": [{ "text": "Top songs" }] }
                }
            }
        });
        assert_eq!(music_shelf_title(&shelf_with_basic_header), "Top songs");

        // Fallback when zero discography shelves exist across sections (e.g. localized title).
        let localized_resp = json!({
            "header": {
                "musicImmersiveHeaderRenderer": {
                    "title": { "runs": [{ "text": "Daft Punk" }] }
                }
            },
            "contents": {
                "singleColumnBrowseResultsRenderer": {
                    "tabs": [
                        {
                            "tabRenderer": {
                                "content": {
                                    "sectionListRenderer": {
                                        "contents": [
                                            {
                                                "musicCarouselShelfRenderer": {
                                                    "header": {
                                                        "musicHeaderRenderer": {
                                                            "title": { "runs": [{ "text": "Discografía" }] }
                                                        }
                                                    },
                                                    "contents": [
                                                        two_row_album_json("MPREb_localized", "Homework", &["Album", "1997"])
                                                    ]
                                                }
                                            }
                                        ]
                                    }
                                }
                            }
                        }
                    ]
                }
            }
        });
        let localized_detail = parse_collection_response("UC_daftpunk123", &localized_resp);
        let localized_ids: Vec<&str> = localized_detail
            .albums
            .iter()
            .map(|a| a.browse_id.as_str())
            .collect();
        assert_eq!(localized_ids, vec!["MPREb_localized"]);
    }

    #[test]
    fn parse_collection_response_compilation_album_does_not_stamp_first_artist_id_on_other_artists()
    {
        let linked_first_track = json!({
            "musicResponsiveListItemRenderer": {
                "playlistItemData": { "videoId": "vid_comp_1" },
                "flexColumns": [
                    {
                        "musicResponsiveListItemFlexColumnRenderer": {
                            "text": { "runs": [{ "text": "Track One" }] }
                        }
                    },
                    {
                        "musicResponsiveListItemFlexColumnRenderer": {
                            "text": {
                                "runs": [
                                    {
                                        "text": "Artist Alpha",
                                        "navigationEndpoint": {
                                            "browseEndpoint": {
                                                "browseId": "UC_artist_alpha",
                                                "browseEndpointContextSupportedConfigs": {
                                                    "browseEndpointContextMusicConfig": {
                                                        "pageType": "MUSIC_PAGE_TYPE_ARTIST"
                                                    }
                                                }
                                            }
                                        }
                                    },
                                    { "text": " • " },
                                    { "text": "3:15" }
                                ]
                            }
                        }
                    }
                ]
            }
        });

        let resp = json!({
            "contents": {
                "twoColumnBrowseResultsRenderer": {
                    "tabs": [
                        {
                            "tabRenderer": {
                                "content": {
                                    "sectionListRenderer": {
                                        "contents": [
                                            {
                                                "musicResponsiveHeaderRenderer": {
                                                    "title": { "runs": [{ "text": "Summer Compilation" }] },
                                                    "subtitle": {
                                                        "runs": [
                                                            { "text": "Compilation" },
                                                            { "text": " • " },
                                                            { "text": "2024" }
                                                        ]
                                                    }
                                                }
                                            }
                                        ]
                                    }
                                }
                            }
                        }
                    ],
                    "secondaryContents": {
                        "sectionListRenderer": {
                            "contents": [
                                {
                                    "musicShelfRenderer": {
                                        "contents": [
                                            linked_first_track,
                                            responsive_track_json("vid_comp_2", "Track Two", "Artist Beta", "3:40"),
                                            responsive_track_json("vid_comp_3", "Track Three", "artist alpha", "4:02"),
                                            responsive_track_json("vid_comp_4", "Track Four", "", "2:55")
                                        ]
                                    }
                                }
                            ]
                        }
                    }
                }
            }
        });

        let detail = parse_collection_response("MPREb_compilation2024", &resp);
        assert_eq!(detail.kind, BrowseKind::Album);
        assert_eq!(detail.artist_name.as_deref(), Some("Artist Alpha"));
        assert_eq!(detail.artist_browse_id.as_deref(), Some("UC_artist_alpha"));
        assert_eq!(detail.tracks.len(), 4);

        assert_eq!(detail.tracks[0].artist, "Artist Alpha");
        assert_eq!(
            detail.tracks[0].artist_browse_id.as_deref(),
            Some("UC_artist_alpha")
        );

        assert_eq!(detail.tracks[1].artist, "Artist Beta");
        assert_eq!(detail.tracks[1].artist_browse_id, None);

        assert_eq!(detail.tracks[2].artist, "artist alpha");
        assert_eq!(
            detail.tracks[2].artist_browse_id.as_deref(),
            Some("UC_artist_alpha")
        );

        assert_eq!(detail.tracks[3].artist, "Artist Alpha");
        assert_eq!(
            detail.tracks[3].artist_browse_id.as_deref(),
            Some("UC_artist_alpha")
        );
    }

    #[test]
    fn extract_album_header_unlinked_subtitle_artist_and_media_type_labels() {
        let resp = json!({
            "header": {
                "musicDetailHeaderRenderer": {
                    "title": { "runs": [{ "text": "Random Access Memories" }] },
                    "subtitle": {
                        "runs": [
                            { "text": "Album" },
                            { "text": " • " },
                            { "text": "Daft Punk" },
                            { "text": " • " },
                            { "text": "2013" }
                        ]
                    },
                    "menu": {
                        "menuRenderer": {
                            "items": [
                                {
                                    "menuNavigationItemRenderer": {
                                        "text": { "runs": [{ "text": "Go to artist" }] },
                                        "navigationEndpoint": {
                                            "browseEndpoint": {
                                                "browseId": "UC_daftpunk123"
                                            }
                                        }
                                    }
                                }
                            ]
                        }
                    }
                }
            },
            "contents": {
                "singleColumnBrowseResultsRenderer": {
                    "tabs": [
                        {
                            "tabRenderer": {
                                "content": {
                                    "sectionListRenderer": {
                                        "contents": [
                                            {
                                                "musicShelfRenderer": {
                                                    "contents": [
                                                        responsive_track_json("vid_ram_unlinked", "Instant Crush", "", "5:37")
                                                    ]
                                                }
                                            }
                                        ]
                                    }
                                }
                            }
                        }
                    ]
                }
            }
        });

        let detail = parse_collection_response("MPREb_ram_unlinked", &resp);
        assert_eq!(detail.kind, BrowseKind::Album);
        assert_eq!(detail.artist_name.as_deref(), Some("Daft Punk"));
        assert_eq!(detail.artist_browse_id.as_deref(), Some("UC_daftpunk123"));
        assert_eq!(detail.tracks[0].artist, "Daft Punk");
        assert_eq!(
            detail.tracks[0].artist_browse_id.as_deref(),
            Some("UC_daftpunk123")
        );

        // Standalone live album / compilation / soundtrack cards must not store media-type labels as artist_name.
        for (browse_id, label) in [
            ("MPREb_live2008", "Live album"),
            ("MPREb_comp2020", "Compilation"),
            ("MPREb_ost2022", "Soundtrack"),
        ] {
            let card = two_row_album_json(browse_id, "Release Title", &[label, "2008"]);
            let two_row = card
                .get("musicTwoRowItemRenderer")
                .expect("two-row item wrapper");
            let Some(ShelfItem::Browse(summary)) = parse_two_row_item(two_row) else {
                panic!("expected browse summary for {browse_id}");
            };
            assert_eq!(summary.kind, BrowseKind::Album);
            assert_eq!(summary.artist_name, None);
        }
    }

    #[test]
    fn playlist_id_helpers_normalize_and_round_trip_vl_prefix() {
        assert_eq!(normalize_playlist_id("VLPLabc123"), "PLabc123");
        assert_eq!(normalize_playlist_id("  VLPLabc123  "), "PLabc123");
        assert_eq!(normalize_playlist_id("PLabc123"), "PLabc123");
        assert_eq!(normalize_playlist_id("VLVLabc"), "VLabc");
        assert_eq!(normalize_playlist_id("VL"), "VL");
        assert_eq!(normalize_playlist_id("   "), "");

        assert_eq!(playlist_browse_id("PLabc123"), "VLPLabc123");
        assert_eq!(playlist_browse_id("  PLabc123  "), "VLPLabc123");
        assert_eq!(playlist_browse_id("VLPLabc123"), "VLPLabc123");
        assert_eq!(playlist_browse_id("   "), "");
        assert_eq!(
            playlist_browse_id(&normalize_playlist_id("VLPLabc123")),
            "VLPLabc123"
        );
    }

    #[test]
    fn build_create_playlist_body_handles_privacy_and_optional_video_ids() {
        assert_eq!(
            build_create_playlist_body("Late Night", "Synthwave cuts", PlaylistPrivacy::Private, &[]),
            json!({
                "title": "Late Night",
                "privacyStatus": "PRIVATE",
                "description": "Synthwave cuts"
            })
        );

        let ids = vec!["vid_1".to_string(), "vid_2".to_string()];
        assert_eq!(
            build_create_playlist_body("Road Trip", "", PlaylistPrivacy::Unlisted, &ids),
            json!({
                "title": "Road Trip",
                "privacyStatus": "UNLISTED",
                "description": "",
                "videoIds": ["vid_1", "vid_2"]
            })
        );

        assert_eq!(
            build_create_playlist_body("Public Mix", "All hits", PlaylistPrivacy::Public, &ids),
            json!({
                "title": "Public Mix",
                "privacyStatus": "PUBLIC",
                "description": "All hits",
                "videoIds": ["vid_1", "vid_2"]
            })
        );
    }

    #[test]
    fn build_add_and_remove_playlist_bodies_produce_exact_innertube_actions() {
        let add_body = build_add_to_playlist_body(
            "PL12345",
            &["vid_a".to_string(), "vid_b".to_string()],
        );
        assert_eq!(
            add_body,
            json!({
                "playlistId": "PL12345",
                "actions": [
                    { "action": "ACTION_ADD_VIDEO", "addedVideoId": "vid_a" },
                    { "action": "ACTION_ADD_VIDEO", "addedVideoId": "vid_b" }
                ]
            })
        );

        let remove_body = build_remove_from_playlist_body(
            "PL12345",
            &[
                ("vid_a".to_string(), "SET_A".to_string()),
                ("vid_b".to_string(), "SET_B".to_string()),
            ],
        );
        assert_eq!(
            remove_body,
            json!({
                "playlistId": "PL12345",
                "actions": [
                    {
                        "action": "ACTION_REMOVE_VIDEO",
                        "setVideoId": "SET_A",
                        "removedVideoId": "vid_a"
                    },
                    {
                        "action": "ACTION_REMOVE_VIDEO",
                        "setVideoId": "SET_B",
                        "removedVideoId": "vid_b"
                    }
                ]
            })
        );
    }

    #[test]
    fn extract_responsive_set_video_id_reads_playlist_item_data_and_menu_fallback() {
        let direct = json!({
            "playlistItemData": {
                "videoId": "vid_1",
                "playlistSetVideoId": "  SET_DIRECT_1  "
            },
            "flexColumns": [
                {
                    "musicResponsiveListItemFlexColumnRenderer": {
                        "text": { "runs": [{ "text": "Song Direct" }] }
                    }
                }
            ]
        });
        assert_eq!(
            extract_responsive_set_video_id(&direct).as_deref(),
            Some("SET_DIRECT_1")
        );
        let direct_track = parse_responsive_track(&direct).expect("parse direct track");
        assert_eq!(direct_track.set_video_id.as_deref(), Some("SET_DIRECT_1"));

        let from_menu = json!({
            "playlistItemData": {
                "videoId": "vid_2"
            },
            "flexColumns": [
                {
                    "musicResponsiveListItemFlexColumnRenderer": {
                        "text": { "runs": [{ "text": "Song Menu" }] }
                    }
                }
            ],
            "menu": {
                "menuRenderer": {
                    "items": [
                        {
                            "menuServiceItemRenderer": {
                                "serviceEndpoint": {
                                    "playlistEditEndpoint": {
                                        "playlistId": "PLabc",
                                        "actions": [
                                            {
                                                "action": "ACTION_REMOVE_VIDEO",
                                                "removedVideoId": "vid_2",
                                                "setVideoId": "SET_MENU_2"
                                            }
                                        ]
                                    }
                                }
                            }
                        }
                    ]
                }
            }
        });
        assert_eq!(
            extract_responsive_set_video_id(&from_menu).as_deref(),
            Some("SET_MENU_2")
        );
        let menu_track = parse_responsive_track(&from_menu).expect("parse menu track");
        assert_eq!(menu_track.set_video_id.as_deref(), Some("SET_MENU_2"));

        let panel = json!({
            "videoId": "vid_panel_set",
            "playlistSetVideoId": "SET_PANEL_9",
            "title": { "runs": [{ "text": "Panel Song" }] }
        });
        let panel_track = parse_playlist_panel_video(&panel, "PLabc").expect("parse panel track");
        assert_eq!(panel_track.set_video_id.as_deref(), Some("SET_PANEL_9"));
    }

    #[test]
    fn validate_edit_playlist_response_handles_success_and_failures() {
        assert!(
            validate_edit_playlist_response(
                &json!({ "status": "STATUS_SUCCEEDED" }),
                "add tracks to playlist"
            )
            .is_ok()
        );
        assert!(validate_edit_playlist_response(&json!({}), "add tracks to playlist").is_ok());

        let failed = validate_edit_playlist_response(
            &json!({ "status": "STATUS_FAILED" }),
            "add tracks to playlist",
        );
        assert!(failed.is_err());

        let with_error = validate_edit_playlist_response(
            &json!({ "error": { "message": "Permission denied" } }),
            "remove tracks from playlist",
        );
        let err = with_error.expect_err("expected error message failure");
        assert!(err.contains("Permission denied"));

        let later_toast = validate_edit_playlist_response(
            &json!({
                "status": "STATUS_FAILED",
                "actions": [
                    { "openPopupAction": { "popup": {} } },
                    {
                        "addToToastAction": {
                            "item": {
                                "notificationTextRenderer": {
                                    "text": {
                                        "runs": [{ "text": "Playlist limit reached" }]
                                    }
                                }
                            }
                        }
                    }
                ]
            }),
            "create playlist",
        );
        let err = later_toast.expect_err("expected STATUS_FAILED with later toast action");
        assert!(err.contains("create playlist"));
        assert!(err.contains("Playlist limit reached"));

        let create_err = validate_edit_playlist_response(
            &json!({ "error": { "message": "Invalid playlist title" } }),
            "create playlist",
        );
        let err = create_err.expect_err("expected create_playlist error response failure");
        assert!(err.contains("create playlist"));
        assert!(err.contains("Invalid playlist title"));
    }

    #[test]
    fn extract_created_playlist_id_supports_top_level_and_actions_fallback() {
        assert_eq!(
            extract_created_playlist_id(&json!({ "playlistId": "PLdirect123" })).as_deref(),
            Some("PLdirect123")
        );
        assert_eq!(
            extract_created_playlist_id(&json!({
                "actions": [
                    {
                        "openPopupAction": {
                            "popup": {
                                "playlistId": "PLpopup456"
                            }
                        }
                    }
                ]
            }))
            .as_deref(),
            Some("PLpopup456")
        );
        assert_eq!(extract_created_playlist_id(&json!({})), None);
    }

    fn search_response_json(sections: Vec<Value>) -> Value {
        json!({
            "contents": {
                "tabbedSearchResultsRenderer": {
                    "tabs": [
                        {
                            "tabRenderer": {
                                "selected": true,
                                "content": {
                                    "sectionListRenderer": {
                                        "contents": sections
                                    }
                                }
                            }
                        }
                    ]
                }
            }
        })
    }

    fn responsive_artist_json(
        browse_id: &str,
        title: &str,
        subtitle: &str,
        page_type: Option<&str>,
    ) -> Value {
        let mut browse_endpoint = json!({ "browseId": browse_id });
        if let Some(pt) = page_type {
            browse_endpoint["browseEndpointContextSupportedConfigs"] = json!({
                "browseEndpointContextMusicConfig": {
                    "pageType": pt
                }
            });
        }
        json!({
            "musicResponsiveListItemRenderer": {
                "navigationEndpoint": {
                    "browseEndpoint": browse_endpoint
                },
                "flexColumns": [
                    {
                        "musicResponsiveListItemFlexColumnRenderer": {
                            "text": { "runs": [{ "text": title }] }
                        }
                    },
                    {
                        "musicResponsiveListItemFlexColumnRenderer": {
                            "text": { "runs": [{ "text": subtitle }] }
                        }
                    }
                ]
            }
        })
    }

    #[test]
    fn parse_search_response_inserts_top_result_artist_first_and_dedupes() {
        let resp = search_response_json(vec![
            json!({
                "musicShelfRenderer": {
                    "title": { "runs": [{ "text": "Artists" }] },
                    "contents": [
                        responsive_artist_json(
                            "UC_other_artist",
                            "Other Artist",
                            "Artist • 50K monthly audience",
                            Some("MUSIC_PAGE_TYPE_ARTIST"),
                        ),
                        responsive_artist_json(
                            "UC_teebs_123",
                            "Teebs",
                            "Artist • 210K monthly audience",
                            Some("MUSIC_PAGE_TYPE_ARTIST"),
                        )
                    ]
                }
            }),
            json!({
                "musicCardShelfRenderer": {
                    "title": { "runs": [{ "text": "Teebs" }] },
                    "subtitle": { "runs": [{ "text": "Artist" }, { "text": " • " }, { "text": "210K monthly audience" }] },
                    "onTap": {
                        "browseEndpoint": {
                            "browseId": "UC_teebs_123",
                            "browseEndpointContextSupportedConfigs": {
                                "browseEndpointContextMusicConfig": {
                                    "pageType": "MUSIC_PAGE_TYPE_ARTIST"
                                }
                            }
                        }
                    }
                }
            }),
        ]);

        let results = parse_search_response("Teebs", SearchFilter::All, &resp);
        assert!(matches!(
            results.top_result,
            Some(ShelfItem::Browse(ref b)) if b.browse_id == "UC_teebs_123" && b.kind == BrowseKind::Artist
        ));
        let artist_ids: Vec<&str> = results
            .artists
            .iter()
            .map(|a| a.browse_id.as_str())
            .collect();
        assert_eq!(artist_ids, vec!["UC_teebs_123", "UC_other_artist"]);

        // Also verify card-first ordering with duplicate later in Artists shelf.
        let card_first_resp = search_response_json(vec![
            json!({
                "musicCardShelfRenderer": {
                    "title": { "runs": [{ "text": "Teebs" }] },
                    "subtitle": { "runs": [{ "text": "Artist" }] },
                    "onTap": {
                        "browseEndpoint": {
                            "browseId": "UC_teebs_123",
                            "browseEndpointContextSupportedConfigs": {
                                "browseEndpointContextMusicConfig": {
                                    "pageType": "MUSIC_PAGE_TYPE_ARTIST"
                                }
                            }
                        }
                    }
                }
            }),
            json!({
                "musicShelfRenderer": {
                    "title": { "runs": [{ "text": "Artists" }] },
                    "contents": [
                        responsive_artist_json(
                            "UC_teebs_123",
                            "Teebs",
                            "Artist",
                            Some("MUSIC_PAGE_TYPE_ARTIST"),
                        ),
                        responsive_artist_json(
                            "UC_second_artist",
                            "Flying Lotus",
                            "Artist",
                            Some("MUSIC_PAGE_TYPE_ARTIST"),
                        )
                    ]
                }
            }),
        ]);
        let card_first = parse_search_response("Teebs", SearchFilter::All, &card_first_resp);
        let card_first_ids: Vec<&str> = card_first
            .artists
            .iter()
            .map(|a| a.browse_id.as_str())
            .collect();
        assert_eq!(card_first_ids, vec!["UC_teebs_123", "UC_second_artist"]);
    }

    #[test]
    fn parse_search_response_filters_user_channels_only_when_real_artists_exist() {
        let mixed_resp = search_response_json(vec![
            json!({
                "musicCardShelfRenderer": {
                    "title": { "runs": [{ "text": "Aceii" }] },
                    "subtitle": { "runs": [{ "text": "Artist" }] },
                    "onTap": {
                        "browseEndpoint": {
                            "browseId": "UC_aceii_real",
                            "browseEndpointContextSupportedConfigs": {
                                "browseEndpointContextMusicConfig": {
                                    "pageType": "MUSIC_PAGE_TYPE_ARTIST"
                                }
                            }
                        }
                    }
                }
            }),
            json!({
                "musicShelfRenderer": {
                    "title": { "runs": [{ "text": "Artists" }] },
                    "contents": [
                        responsive_artist_json(
                            "UC_user_chan_1",
                            "Aceii Fan",
                            "Profile • @aceiifan",
                            Some("MUSIC_PAGE_TYPE_USER_CHANNEL"),
                        ),
                        responsive_artist_json(
                            "UC_user_chan_2",
                            "Aceii Profile",
                            "Profile • @aceii2",
                            None,
                        ),
                        responsive_artist_json(
                            "UC_other_real",
                            "Aceii Collective",
                            "Artist • 10K monthly audience",
                            Some("MUSIC_PAGE_TYPE_ARTIST"),
                        )
                    ]
                }
            }),
        ]);

        let mixed = parse_search_response("Aceii", SearchFilter::All, &mixed_resp);
        let mixed_ids: Vec<&str> = mixed.artists.iter().map(|a| a.browse_id.as_str()).collect();
        assert_eq!(mixed_ids, vec!["UC_aceii_real", "UC_other_real"]);

        // When NO real artist exists, user channel profiles are preserved.
        let profile_only_resp = search_response_json(vec![json!({
            "musicShelfRenderer": {
                "title": { "runs": [{ "text": "Artists" }] },
                "contents": [
                    responsive_artist_json(
                        "UC_profile_only",
                        "Some Listener",
                        "Profile • @somelistener",
                        Some("MUSIC_PAGE_TYPE_USER_CHANNEL"),
                    )
                ]
            }
        })]);

        let profile_only =
            parse_search_response("@somelistener", SearchFilter::All, &profile_only_resp);
        let profile_ids: Vec<&str> = profile_only
            .artists
            .iter()
            .map(|a| a.browse_id.as_str())
            .collect();
        assert_eq!(profile_ids, vec!["UC_profile_only"]);
    }

    #[test]
    fn parse_search_card_backfills_empty_nested_song_artist_without_overwriting_others() {
        let nested_empty_artist = json!({
            "musicResponsiveListItemRenderer": {
                "playlistItemData": { "videoId": "vid_nested_empty" },
                "flexColumns": [
                    {
                        "musicResponsiveListItemFlexColumnRenderer": {
                            "text": { "runs": [{ "text": "Why Like This?" }] }
                        }
                    },
                    {
                        "musicResponsiveListItemFlexColumnRenderer": {
                            "text": {
                                "runs": [
                                    { "text": "Song" },
                                    { "text": " • " },
                                    { "text": "2:34" }
                                ]
                            }
                        }
                    }
                ]
            }
        });
        let nested_same_artist_no_id =
            responsive_track_json("vid_nested_same", "Autumn Antique", "teebs", "3:12");
        let nested_other_artist =
            responsive_track_json("vid_nested_other", "Collab Cut", "Prefuse 73", "4:00");

        let resp = search_response_json(vec![json!({
            "musicCardShelfRenderer": {
                "title": { "runs": [{ "text": "Teebs" }] },
                "subtitle": { "runs": [{ "text": "Artist" }] },
                "onTap": {
                    "browseEndpoint": {
                        "browseId": "UC_teebs_card",
                        "browseEndpointContextSupportedConfigs": {
                            "browseEndpointContextMusicConfig": {
                                "pageType": "MUSIC_PAGE_TYPE_ARTIST"
                            }
                        }
                    }
                },
                "contents": [
                    nested_empty_artist,
                    nested_same_artist_no_id,
                    nested_other_artist
                ]
            }
        })]);

        let results = parse_search_response("Teebs", SearchFilter::All, &resp);
        assert_eq!(results.songs.len(), 3);

        assert_eq!(results.songs[0].video_id, "vid_nested_empty");
        assert_eq!(results.songs[0].artist, "Teebs");
        assert_eq!(
            results.songs[0].artist_browse_id.as_deref(),
            Some("UC_teebs_card")
        );

        assert_eq!(results.songs[1].video_id, "vid_nested_same");
        assert_eq!(results.songs[1].artist, "teebs");
        assert_eq!(
            results.songs[1].artist_browse_id.as_deref(),
            Some("UC_teebs_card")
        );

        assert_eq!(results.songs[2].video_id, "vid_nested_other");
        assert_eq!(results.songs[2].artist, "Prefuse 73");
        assert_eq!(results.songs[2].artist_browse_id, None);
    }

    #[test]
    fn normalize_artist_browse_id_strips_mpla_prefix_and_applies_across_parsers() {
        assert_eq!(
            normalize_artist_browse_id("MPLAUCq19-LqvG35A-30oyAiPiqA"),
            "UCq19-LqvG35A-30oyAiPiqA"
        );
        assert_eq!(
            normalize_artist_browse_id("  MPLAUC12345  "),
            "UC12345"
        );
        assert_eq!(normalize_artist_browse_id("UC12345"), "UC12345");
        assert_eq!(normalize_artist_browse_id("MPREb_album1"), "MPREb_album1");
        assert_eq!(normalize_artist_browse_id("VLPLabc123"), "VLPLabc123");
        assert_eq!(normalize_artist_browse_id("MPLA"), "MPLA");
        assert_eq!(normalize_artist_browse_id("MPLAUC"), "MPLAUC");
        assert!(is_artist_browse_endpoint("MPLAUC12345", None));
        assert!(!is_artist_browse_endpoint("MPLAUC", None));
        assert_eq!(infer_browse_kind("MPLAUC12345", None, ""), BrowseKind::Artist);

        let responsive = responsive_artist_json("MPLAUC_resp_1", "Library Artist", "Artist", None);
        let responsive_summary =
            parse_responsive_browse(responsive.get("musicResponsiveListItemRenderer").unwrap())
                .expect("parse responsive browse with MPLAUC");
        assert_eq!(responsive_summary.browse_id, "UC_resp_1");
        assert_eq!(responsive_summary.kind, BrowseKind::Artist);

        let two_row = json!({
            "title": { "runs": [{ "text": "Library TwoRow Artist" }] },
            "subtitle": { "runs": [{ "text": "Artist" }] },
            "navigationEndpoint": {
                "browseEndpoint": {
                    "browseId": "MPLAUC_tworow_2"
                }
            }
        });
        let Some(ShelfItem::Browse(two_row_summary)) = parse_two_row_item(&two_row) else {
            panic!("expected two-row artist summary");
        };
        assert_eq!(two_row_summary.browse_id, "UC_tworow_2");
        assert_eq!(two_row_summary.kind, BrowseKind::Artist);

        let card = json!({
            "title": { "runs": [{ "text": "Library Card Artist" }] },
            "subtitle": { "runs": [{ "text": "Artist" }] },
            "onTap": {
                "browseEndpoint": {
                    "browseId": "MPLAUC_card_3"
                }
            }
        });
        let Some((ShelfItem::Browse(card_summary), _)) = parse_card_top_item(&card) else {
            panic!("expected card artist summary");
        };
        assert_eq!(card_summary.browse_id, "UC_card_3");
        assert_eq!(card_summary.kind, BrowseKind::Artist);

        let collection_resp = json!({
            "header": {
                "musicImmersiveHeaderRenderer": {
                    "title": { "runs": [{ "text": "Library Artist Page" }] }
                }
            },
            "contents": {
                "singleColumnBrowseResultsRenderer": {
                    "tabs": [
                        {
                            "tabRenderer": {
                                "content": {
                                    "sectionListRenderer": {
                                        "contents": [
                                            {
                                                "musicShelfRenderer": {
                                                    "title": { "runs": [{ "text": "Songs" }] },
                                                    "contents": [
                                                        responsive_track_json("vid_lib_1", "Cut 1", "", "3:00")
                                                    ]
                                                }
                                            }
                                        ]
                                    }
                                }
                            }
                        }
                    ]
                }
            }
        });
        let detail = parse_collection_response("MPLAUC_page_4", &collection_resp);
        assert_eq!(detail.kind, BrowseKind::Artist);
        assert_eq!(detail.browse_id, "UC_page_4");
        assert_eq!(detail.artist_browse_id.as_deref(), Some("UC_page_4"));
        assert_eq!(
            detail.tracks[0].artist_browse_id.as_deref(),
            Some("UC_page_4")
        );
    }

    #[test]
    fn parse_collection_response_artist_captures_more_tracks_browse_id() {
        let resp = json!({
            "header": {
                "musicImmersiveHeaderRenderer": {
                    "title": { "runs": [{ "text": "Teebs" }] }
                }
            },
            "contents": {
                "singleColumnBrowseResultsRenderer": {
                    "tabs": [
                        {
                            "tabRenderer": {
                                "content": {
                                    "sectionListRenderer": {
                                        "contents": [
                                            {
                                                "musicShelfRenderer": {
                                                    "title": { "runs": [{ "text": "Top songs" }] },
                                                    "bottomEndpoint": {
                                                        "browseEndpoint": {
                                                            "browseId": "VLOLAK5uy_test123"
                                                        }
                                                    },
                                                    "contents": [
                                                        responsive_track_json("vid_t_1", "Track 1", "Teebs", "2:30"),
                                                        responsive_track_json("vid_t_2", "Track 2", "Teebs", "3:10")
                                                    ]
                                                }
                                            }
                                        ]
                                    }
                                }
                            }
                        }
                    ]
                }
            }
        });

        let detail = parse_collection_response("UC_teebs_artist", &resp);
        assert_eq!(detail.kind, BrowseKind::Artist);
        assert_eq!(
            detail.more_tracks_browse_id.as_deref(),
            Some("VLOLAK5uy_test123")
        );
    }

    #[test]
    fn select_web_remix_audio_format_parses_signature_cipher_with_explicit_and_default_sp() {
        let resp_explicit = json!({
            "playabilityStatus": { "status": "OK" },
            "streamingData": {
                "adaptiveFormats": [
                    {
                        "itag": 141,
                        "mimeType": "audio/mp4; codecs=\"mp4a.40.2\"",
                        "signatureCipher": "s=abc%2F123%3D&sp=signature&url=https%3A%2F%2Frr1.googlevideo.com%2Fvideoplayback%3Fitag%3D141",
                        "averageBitrate": 256400,
                        "contentLength": "8123456",
                        "approxDurationMs": "250000"
                    }
                ]
            }
        });

        let fmt = select_web_remix_audio_format("vid_cipher_1", &resp_explicit, AudioQuality::Best)
            .expect("select format with explicit sp");
        assert_eq!(fmt.video_id, "vid_cipher_1");
        assert_eq!(fmt.itag, 141);
        assert_eq!(
            fmt.url,
            "https://rr1.googlevideo.com/videoplayback?itag=141"
        );
        assert_eq!(fmt.cipher_s.as_deref(), Some("abc/123="));
        assert_eq!(fmt.cipher_sp.as_deref(), Some("signature"));
        assert_eq!(fmt.codec, "AAC");
        assert_eq!(fmt.bitrate_kbps, Some(256));
        assert_eq!(fmt.content_length, Some(8_123_456));
        assert_eq!(fmt.duration_secs, Some(250.0));
        assert_eq!(fmt.user_agent, WEB_CLIENT_USER_AGENT);

        let resp_default_sp = json!({
            "playabilityStatus": { "status": "OK" },
            "streamingData": {
                "adaptiveFormats": [
                    {
                        "itag": 141,
                        "mimeType": "audio/mp4; codecs=\"mp4a.40.5\"",
                        "cipher": "s=xyz987&url=https%3A%2F%2Frr2.googlevideo.com%2Fvideoplayback%3Fitag%3D141",
                        "bitrate": "255600"
                    }
                ]
            }
        });

        let fmt_default =
            select_web_remix_audio_format("vid_cipher_2", &resp_default_sp, AudioQuality::High)
                .expect("select format with default sp");
        assert_eq!(fmt_default.cipher_s.as_deref(), Some("xyz987"));
        assert_eq!(fmt_default.cipher_sp.as_deref(), Some("sig"));
        assert_eq!(fmt_default.codec, "HE-AAC");
        assert_eq!(fmt_default.bitrate_kbps, Some(256));
    }

    #[test]
    fn select_web_remix_audio_format_ranks_by_quality_and_falls_back_to_140() {
        let resp_all = json!({
            "playabilityStatus": { "status": "OK" },
            "streamingData": {
                "adaptiveFormats": [
                    {
                        "itag": 251,
                        "mimeType": "audio/webm; codecs=\"opus\"",
                        "url": "https://rr.example/251",
                        "averageBitrate": 160000
                    },
                    {
                        "itag": 139,
                        "mimeType": "audio/mp4; codecs=\"mp4a.40.5\"",
                        "url": "https://rr.example/139",
                        "averageBitrate": 48800
                    },
                    {
                        "itag": 140,
                        "mimeType": "audio/mp4; codecs=\"mp4a.40.2\"",
                        "url": "https://rr.example/140",
                        "averageBitrate": 129500
                    },
                    {
                        "itag": 141,
                        "mimeType": "audio/mp4; codecs=\"mp4a.40.2\"",
                        "url": "https://rr.example/141",
                        "averageBitrate": 256200
                    }
                ]
            }
        });

        let best = select_web_remix_audio_format("vid_q", &resp_all, AudioQuality::Best)
            .expect("best picks 141");
        assert_eq!(best.itag, 141);
        assert_eq!(best.url, "https://rr.example/141");
        assert_eq!(best.cipher_s, None);
        assert_eq!(best.cipher_sp, None);

        let high = select_web_remix_audio_format("vid_q", &resp_all, AudioQuality::High)
            .expect("high picks 141");
        assert_eq!(high.itag, 141);

        let standard = select_web_remix_audio_format("vid_q", &resp_all, AudioQuality::Standard)
            .expect("standard picks 140");
        assert_eq!(standard.itag, 140);
        assert_eq!(standard.url, "https://rr.example/140");

        let resp_no_141 = json!({
            "playabilityStatus": { "status": "OK" },
            "streamingData": {
                "adaptiveFormats": [
                    {
                        "itag": 139,
                        "mimeType": "audio/mp4; codecs=\"mp4a.40.5\"",
                        "url": "https://rr.example/139",
                        "averageBitrate": 48800
                    },
                    {
                        "itag": 140,
                        "mimeType": "audio/mp4; codecs=\"mp4a.40.2\"",
                        "url": "https://rr.example/140",
                        "averageBitrate": 129500
                    }
                ]
            }
        });

        let fallback = select_web_remix_audio_format("vid_q", &resp_no_141, AudioQuality::Best)
            .expect("best falls back to 140 when 141 absent");
        assert_eq!(fallback.itag, 140);
    }

    #[test]
    fn select_web_remix_audio_format_excludes_drc_and_prefers_default_track() {
        let resp = json!({
            "playabilityStatus": { "status": "OK" },
            "streamingData": {
                "adaptiveFormats": [
                    {
                        "itag": 141,
                        "mimeType": "audio/mp4; codecs=\"mp4a.40.2\"",
                        "url": "https://rr.example/141-drc-flag",
                        "isDrc": true,
                        "averageBitrate": 280000
                    },
                    {
                        "itag": 141,
                        "mimeType": "audio/mp4; codecs=\"mp4a.40.2\"",
                        "url": "https://rr.example/141-drc-xtags",
                        "xtags": "acont=original:drc=1",
                        "averageBitrate": 275000
                    },
                    {
                        "itag": 141,
                        "mimeType": "audio/mp4; codecs=\"mp4a.40.2\"",
                        "url": "https://rr.example/141-drc-track",
                        "audioTrack": {
                            "id": "en.4.drc",
                            "displayName": "English (DRC)",
                            "audioIsDefault": true
                        },
                        "averageBitrate": 270000
                    },
                    {
                        "itag": 141,
                        "mimeType": "audio/mp4; codecs=\"mp4a.40.2\"",
                        "url": "https://rr.example/141-nondefault",
                        "audioTrack": {
                            "id": "es.4",
                            "displayName": "Spanish",
                            "audioIsDefault": false
                        },
                        "averageBitrate": 265000
                    },
                    {
                        "itag": 141,
                        "mimeType": "audio/mp4; codecs=\"mp4a.40.2\"",
                        "url": "https://rr.example/141-clean",
                        "audioTrack": {
                            "id": "en.4",
                            "displayName": "English original",
                            "audioIsDefault": true
                        },
                        "averageBitrate": 256000
                    }
                ]
            }
        });

        let selected = select_web_remix_audio_format("vid_drc", &resp, AudioQuality::Best)
            .expect("select non-drc default 141");
        assert_eq!(selected.url, "https://rr.example/141-clean");
        assert_eq!(selected.itag, 141);
    }

    #[test]
    fn select_web_remix_audio_format_parses_ranges_and_duration_fallback() {
        let resp = json!({
            "playabilityStatus": { "status": "OK" },
            "videoDetails": {
                "lengthSeconds": "204"
            },
            "streamingData": {
                "adaptiveFormats": [
                    {
                        "itag": 141,
                        "mimeType": "audio/mp4; codecs=\"mp4a.40.2\"",
                        "url": "https://rr.example/141",
                        "bitrate": 256000,
                        "contentLength": 6543210,
                        "initRange": { "start": "0", "end": "707" },
                        "indexRange": { "start": 708, "end": 1499 }
                    }
                ]
            }
        });

        let selected = select_web_remix_audio_format("vid_ranges", &resp, AudioQuality::Best)
            .expect("select format with ranges");
        assert_eq!(selected.init_range, Some((0, 707)));
        assert_eq!(selected.index_range, Some((708, 1499)));
        assert_eq!(selected.content_length, Some(6_543_210));
        assert_eq!(selected.duration_secs, Some(204.0));

        let resp_invalid_range = json!({
            "playabilityStatus": { "status": "OK" },
            "streamingData": {
                "adaptiveFormats": [
                    {
                        "itag": 140,
                        "mimeType": "audio/mp4; codecs=\"mp4a.40.2\"",
                        "url": "https://rr.example/140",
                        "initRange": { "start": "900", "end": "700" }
                    }
                ]
            }
        });
        let invalid_range =
            select_web_remix_audio_format("vid_bad_range", &resp_invalid_range, AudioQuality::Best)
                .expect("invalid range yields None");
        assert_eq!(invalid_range.init_range, None);
    }

    #[test]
    fn build_web_remix_player_body_includes_or_omits_signature_timestamp() {
        let with_sts = build_web_remix_player_body("dQw4w9WgXcQ", Some(20789));
        assert_eq!(with_sts["videoId"], "dQw4w9WgXcQ");
        assert_eq!(
            with_sts["playbackContext"]["contentPlaybackContext"]["signatureTimestamp"],
            20789
        );

        let without_sts = build_web_remix_player_body("dQw4w9WgXcQ", None);
        assert!(without_sts.get("playbackContext").is_none());

        let zero_sts = build_web_remix_player_body("dQw4w9WgXcQ", Some(0));
        assert!(zero_sts.get("playbackContext").is_none());
    }

    #[test]
    fn select_web_remix_audio_format_excludes_url_drc_without_false_positive_on_cipher_s() {
        let resp = json!({
            "playabilityStatus": { "status": "OK" },
            "streamingData": {
                "adaptiveFormats": [
                    {
                        "itag": 141,
                        "mimeType": "audio/mp4; codecs=\"mp4a.40.2\"",
                        "url": "https://rr.example/videoplayback?itag=141&drc=1",
                        "averageBitrate": 290000
                    },
                    {
                        "itag": 141,
                        "mimeType": "audio/mp4; codecs=\"mp4a.40.2\"",
                        "url": "https://rr.example/videoplayback?itag=141&xtags=acont%3Doriginal%3Adrc%3D1",
                        "averageBitrate": 285000
                    },
                    {
                        "itag": 141,
                        "mimeType": "audio/mp4; codecs=\"mp4a.40.2\"",
                        "signatureCipher": "s=abc123&sp=sig&url=https%3A%2F%2Frr.example%2Fvideoplayback%3Fitag%3D141%26drc%3D1",
                        "averageBitrate": 280000
                    },
                    {
                        "itag": 141,
                        "mimeType": "audio/mp4; codecs=\"mp4a.40.2\"",
                        "signatureCipher": "s=abc123&sp=sig&url=https%3A%2F%2Frr.example%2Fvideoplayback%3Fitag%3D141%26xtags%3Ddrc%253D1",
                        "averageBitrate": 275000
                    },
                    {
                        "itag": 141,
                        "mimeType": "audio/mp4; codecs=\"mp4a.40.2\"",
                        "signatureCipher": "s=foo_drc%3D1_bar_drc&sp=sig&url=https%3A%2F%2Frr.example%2Fvideoplayback%3Fitag%3D141",
                        "averageBitrate": 256000
                    }
                ]
            }
        });

        let selected = select_web_remix_audio_format("vid_url_drc", &resp, AudioQuality::Best)
            .expect("select format whose cipher s contains drc");
        assert_eq!(selected.url, "https://rr.example/videoplayback?itag=141");
        assert_eq!(selected.cipher_s.as_deref(), Some("foo_drc=1_bar_drc"));
        assert_eq!(selected.cipher_sp.as_deref(), Some("sig"));
    }

    #[test]
    fn select_web_remix_audio_format_prefers_default_audio_over_higher_tier_non_default() {
        let resp = json!({
            "playabilityStatus": { "status": "OK" },
            "streamingData": {
                "adaptiveFormats": [
                    {
                        "itag": 141,
                        "mimeType": "audio/mp4; codecs=\"mp4a.40.2\"",
                        "url": "https://rr.example/141-nondefault",
                        "audioTrack": {
                            "id": "es.4",
                            "displayName": "Spanish",
                            "audioIsDefault": false
                        },
                        "averageBitrate": 256000
                    },
                    {
                        "itag": 140,
                        "mimeType": "audio/mp4; codecs=\"mp4a.40.2\"",
                        "url": "https://rr.example/140-default",
                        "audioTrack": {
                            "id": "en.4",
                            "displayName": "English original",
                            "audioIsDefault": true
                        },
                        "averageBitrate": 128000
                    }
                ]
            }
        });

        let best = select_web_remix_audio_format("vid_default_prec", &resp, AudioQuality::Best)
            .expect("default 140 must beat non-default 141");
        assert_eq!(best.itag, 140);
        assert_eq!(best.url, "https://rr.example/140-default");

        let standard_resp = json!({
            "playabilityStatus": { "status": "OK" },
            "streamingData": {
                "adaptiveFormats": [
                    {
                        "itag": 140,
                        "mimeType": "audio/mp4; codecs=\"mp4a.40.2\"",
                        "url": "https://rr.example/140-nondefault",
                        "audioTrack": {
                            "id": "es.4",
                            "displayName": "Spanish",
                            "audioIsDefault": false
                        },
                        "averageBitrate": 128000
                    },
                    {
                        "itag": 139,
                        "mimeType": "audio/mp4; codecs=\"mp4a.40.5\"",
                        "url": "https://rr.example/139-default",
                        "audioTrack": {
                            "id": "en.4",
                            "displayName": "English original",
                            "audioIsDefault": true
                        },
                        "averageBitrate": 48000
                    }
                ]
            }
        });

        let standard = select_web_remix_audio_format(
            "vid_default_prec_std",
            &standard_resp,
            AudioQuality::Standard,
        )
        .expect("default 139 must beat non-default 140 in Standard");
        assert_eq!(standard.itag, 139);
        assert_eq!(standard.url, "https://rr.example/139-default");
    }

    #[test]
    fn select_web_remix_audio_format_falls_back_to_cipher_when_signature_cipher_is_null_or_empty() {
        let resp = json!({
            "playabilityStatus": { "status": "OK" },
            "streamingData": {
                "adaptiveFormats": [
                    {
                        "itag": 141,
                        "mimeType": "audio/mp4; codecs=\"mp4a.40.2\"",
                        "signatureCipher": null,
                        "cipher": "s=fallback_sig&sp=sig&url=https%3A%2F%2Frr.example%2F141-null-fallback",
                        "averageBitrate": 256000
                    }
                ]
            }
        });

        let selected = select_web_remix_audio_format("vid_null_cipher", &resp, AudioQuality::Best)
            .expect("null signatureCipher should fall back to cipher");
        assert_eq!(selected.url, "https://rr.example/141-null-fallback");
        assert_eq!(selected.cipher_s.as_deref(), Some("fallback_sig"));
        assert_eq!(selected.cipher_sp.as_deref(), Some("sig"));

        let resp_empty = json!({
            "playabilityStatus": { "status": "OK" },
            "streamingData": {
                "adaptiveFormats": [
                    {
                        "itag": 140,
                        "mimeType": "audio/mp4; codecs=\"mp4a.40.2\"",
                        "signatureCipher": "   ",
                        "cipher": "s=empty_fallback&url=https%3A%2F%2Frr.example%2F140-empty-fallback",
                        "averageBitrate": 400
                    }
                ]
            }
        });

        let selected_empty =
            select_web_remix_audio_format("vid_empty_cipher", &resp_empty, AudioQuality::Best)
                .expect("whitespace signatureCipher should fall back to cipher");
        assert_eq!(selected_empty.url, "https://rr.example/140-empty-fallback");
        assert_eq!(selected_empty.cipher_s.as_deref(), Some("empty_fallback"));
        assert_eq!(selected_empty.bitrate_kbps, None);
    }

    #[test]
    fn select_web_remix_audio_format_rejects_non_ok_playability_status() {
        let resp = json!({
            "playabilityStatus": {
                "status": "LOGIN_REQUIRED",
                "reason": "Sign in to confirm you're not a bot"
            },
            "streamingData": {
                "adaptiveFormats": []
            }
        });

        let err = select_web_remix_audio_format("vid_locked", &resp, AudioQuality::Best)
            .expect_err("non-OK playability status should error");
        assert!(err.contains("LOGIN_REQUIRED"));
        assert!(err.contains("Sign in to confirm"));

        let resp_empty_reason = json!({
            "playabilityStatus": {
                "status": "UNPLAYABLE",
                "reason": "   ",
                "messages": ["Video unavailable in your region"]
            },
            "streamingData": {
                "adaptiveFormats": []
            }
        });

        let err_fallback =
            select_web_remix_audio_format("vid_region", &resp_empty_reason, AudioQuality::Best)
                .expect_err("empty reason should fall back to messages[0]");
        assert!(err_fallback.contains("UNPLAYABLE"));
        assert!(err_fallback.contains("Video unavailable in your region"));
    }

    #[test]
    fn fetch_web_remix_audio_format_requires_authentication_and_valid_video_id() {
        let unauth = InnerTubeClient::new(None);
        let err = unauth
            .fetch_web_remix_audio_format("dQw4w9WgXcQ", AudioQuality::Best, Some(20789))
            .expect_err("unauthenticated call must fail");
        assert!(err.contains("Sign in with YouTube Music cookies"));

        let authed = InnerTubeClient::new(Some(AuthCredentials {
            cookie: "SAPISID=test/cookie".to_string(),
            account_label: None,
            auth_user: Some("0".to_string()),
        }));
        let err_empty = authed
            .fetch_web_remix_audio_format("   ", AudioQuality::Best, None)
            .expect_err("empty video_id must fail");
        assert!(err_empty.contains("Invalid YouTube Music video ID"));

        let err_ws = authed
            .fetch_web_remix_audio_format("abc def", AudioQuality::Best, None)
            .expect_err("whitespace video_id must fail");
        assert!(err_ws.contains("Invalid YouTube Music video ID"));
    }

    #[test]
    fn innertube_headers_present_one_safari_web_remix_identity() {
        assert!(WEB_SAFARI_USER_AGENT.ends_with(WEB_SAFARI_UA_SUFFIX));
        assert!(WEB_LINUX_USER_AGENT.ends_with("Safari/605.1.15"));

        let client = InnerTubeClient::new(None);
        let headers = client
            .build_headers_with_auth_user(None)
            .expect("headers");
        assert_eq!(headers[USER_AGENT], WEB_CLIENT_USER_AGENT);
        assert_eq!(headers[ORIGIN], YTM_ORIGIN);
        assert_eq!(headers[REFERER], YTM_REFERER);
        assert_eq!(headers["X-Origin"], YTM_ORIGIN);
        assert_eq!(headers["X-YouTube-Client-Name"], WEB_REMIX_CLIENT_NAME_ID);
        assert_eq!(headers["X-YouTube-Client-Version"], WEB_REMIX_CLIENT_VERSION);

        let body = build_web_remix_player_body("dQw4w9WgXcQ", None);
        assert_eq!(body["context"]["client"]["clientName"], YTM_CLIENT_NAME);
        assert_eq!(body["context"]["client"]["clientVersion"], WEB_REMIX_CLIENT_VERSION);
    }

    #[test]
    fn web_identity_matches_webkit_and_ios_sources() {
        let webkit = include_str!("../../../src/audio/webkit_player_macos.m");
        assert!(
            webkit.contains(&format!(
                "kMuzakSafariUserAgentSuffix = @\"{WEB_SAFARI_UA_SUFFIX}\";"
            )),
            "macOS WKWebView UA suffix must equal WEB_SAFARI_UA_SUFFIX"
        );

        let ios = include_str!("../../../ios/Muzak/Sources/Playback/WebIdentity.swift");
        assert!(
            ios.contains(&format!("\"{WEB_SAFARI_USER_AGENT}\"")),
            "WebIdentity.safariUserAgent must equal WEB_SAFARI_USER_AGENT"
        );
    }

    #[test]
    fn extract_continuation_token_supports_modern_and_legacy_shapes_and_skips_blank() {
        let modern_page1 = json!({
            "contents": {
                "twoColumnBrowseResultsRenderer": {
                    "secondaryContents": {
                        "sectionListRenderer": {
                            "contents": [
                                {
                                    "musicPlaylistShelfRenderer": {
                                        "contents": [
                                            responsive_track_json("vid_1", "Track One", "Artist One", "3:15"),
                                            {
                                                "continuationItemRenderer": {
                                                    "continuationEndpoint": {
                                                        "continuationCommand": { "token": "   " }
                                                    }
                                                }
                                            },
                                            {
                                                "continuationItemRenderer": {
                                                    "continuationEndpoint": {
                                                        "continuationCommand": { "token": "tok_modern_p1" }
                                                    }
                                                }
                                            }
                                        ]
                                    }
                                }
                            ]
                        }
                    }
                }
            }
        });
        assert_eq!(
            extract_continuation_token(&modern_page1).as_deref(),
            Some("tok_modern_p1")
        );

        let modern_grid = json!({
            "contents": {
                "singleColumnBrowseResultsRenderer": {
                    "tabs": [{
                        "tabRenderer": {
                            "selected": true,
                            "content": {
                                "sectionListRenderer": {
                                    "contents": [{
                                        "gridRenderer": {
                                            "items": [{
                                                "continuationItemRenderer": {
                                                    "continuationEndpoint": {
                                                        "continuationCommand": { "token": "tok_grid_p1" }
                                                    }
                                                }
                                            }]
                                        }
                                    }]
                                }
                            }
                        }
                    }]
                }
            }
        });
        assert_eq!(
            extract_continuation_token(&modern_grid).as_deref(),
            Some("tok_grid_p1")
        );

        let modern_action = json!({
            "onResponseReceivedActions": [{
                "appendContinuationItemsAction": {
                    "continuationItems": [
                        responsive_track_json("vid_2", "Track Two", "Artist Two", "2:45"),
                        {
                            "continuationItemRenderer": {
                                "continuationEndpoint": {
                                    "continuationCommand": { "token": "tok_action_p2" }
                                }
                            }
                        }
                    ]
                }
            }]
        });
        assert_eq!(
            extract_continuation_token(&modern_action).as_deref(),
            Some("tok_action_p2")
        );

        let legacy_shelf = json!({
            "contents": {
                "singleColumnBrowseResultsRenderer": {
                    "tabs": [{
                        "tabRenderer": {
                            "content": {
                                "sectionListRenderer": {
                                    "contents": [{
                                        "musicShelfRenderer": {
                                            "contents": [],
                                            "continuations": [{
                                                "nextContinuationData": { "continuation": "tok_legacy_shelf" }
                                            }]
                                        }
                                    }]
                                }
                            }
                        }
                    }]
                }
            }
        });
        assert_eq!(
            extract_continuation_token(&legacy_shelf).as_deref(),
            Some("tok_legacy_shelf")
        );

        let legacy_section_list = json!({
            "contents": {
                "singleColumnBrowseResultsRenderer": {
                    "tabs": [{
                        "tabRenderer": {
                            "content": {
                                "sectionListRenderer": {
                                    "contents": [],
                                    "continuations": [{
                                        "nextContinuationData": { "continuation": "tok_legacy_section" }
                                    }]
                                }
                            }
                        }
                    }]
                }
            }
        });
        assert_eq!(
            extract_continuation_token(&legacy_section_list).as_deref(),
            Some("tok_legacy_section")
        );

        for cont_key in [
            "musicPlaylistShelfContinuation",
            "musicShelfContinuation",
            "gridContinuation",
            "sectionListContinuation",
        ] {
            let legacy_cont = json!({
                "continuationContents": {
                    cont_key: {
                        "continuations": [{
                            "nextContinuationData": { "continuation": format!("tok_{cont_key}") }
                        }]
                    }
                }
            });
            assert_eq!(
                extract_continuation_token(&legacy_cont).as_deref(),
                Some(format!("tok_{cont_key}").as_str())
            );
        }

        let blank_only = json!({
            "onResponseReceivedActions": [{
                "appendContinuationItemsAction": {
                    "continuationItems": [{
                        "continuationItemRenderer": {
                            "continuationEndpoint": {
                                "continuationCommand": { "token": " \t\n " }
                            }
                        }
                    }]
                }
            }]
        });
        assert_eq!(extract_continuation_token(&blank_only), None);

        let playlist_without_own_cont = json!({
            "contents": {
                "twoColumnBrowseResultsRenderer": {
                    "secondaryContents": {
                        "sectionListRenderer": {
                            "contents": [
                                {
                                    "musicPlaylistShelfRenderer": {
                                        "contents": [
                                            responsive_track_json("vid_only", "Only Track", "Artist", "3:00")
                                        ]
                                    }
                                },
                                {
                                    "continuationItemRenderer": {
                                        "continuationEndpoint": {
                                            "continuationCommand": { "token": "tok_related_suggestions" }
                                        }
                                    }
                                }
                            ],
                            "continuations": [{
                                "nextContinuationData": { "continuation": "tok_legacy_suggestions" }
                            }]
                        }
                    }
                }
            }
        });
        assert_eq!(extract_continuation_token(&playlist_without_own_cont), None);
    }

    #[test]
    fn collect_browse_tracks_reads_modern_and_legacy_continuations_and_deduplicates() {
        let mut tracks = Vec::new();
        let mut seen = HashSet::new();

        let modern_cont = json!({
            "onResponseReceivedActions": [{
                "appendContinuationItemsAction": {
                    "continuationItems": [
                        responsive_track_json("vid_1", "Song One", "Artist One", "3:00"),
                        responsive_track_json("vid_2", "Song Two", "Artist Two", "3:20")
                    ]
                }
            }]
        });
        collect_browse_tracks(&modern_cont, &mut tracks, &mut seen);

        let legacy_playlist_cont = json!({
            "continuationContents": {
                "musicPlaylistShelfContinuation": {
                    "contents": [
                        responsive_track_json("vid_2", "Song Two Dup", "Artist Two", "3:20"),
                        responsive_track_json("vid_3", "Song Three", "Artist Three", "4:10")
                    ]
                }
            }
        });
        collect_browse_tracks(&legacy_playlist_cont, &mut tracks, &mut seen);

        let legacy_shelf_cont = json!({
            "continuationContents": {
                "musicShelfContinuation": {
                    "contents": [
                        responsive_track_json("vid_4", "Song Four", "Artist Four", "2:55")
                    ]
                }
            }
        });
        collect_browse_tracks(&legacy_shelf_cont, &mut tracks, &mut seen);

        let legacy_section_cont = json!({
            "continuationContents": {
                "sectionListContinuation": {
                    "contents": [{
                        "musicShelfRenderer": {
                            "contents": [
                                responsive_track_json("vid_5", "Song Five", "Artist Five", "3:40")
                            ]
                        }
                    }]
                }
            }
        });
        collect_browse_tracks(&legacy_section_cont, &mut tracks, &mut seen);

        let ids: Vec<&str> = tracks.iter().map(|t| t.video_id.as_str()).collect();
        assert_eq!(ids, vec!["vid_1", "vid_2", "vid_3", "vid_4", "vid_5"]);
    }

    #[test]
    fn library_albums_parsing_handles_two_row_responsive_fallback_and_continuations() {
        let page1 = json!({
            "contents": {
                "singleColumnBrowseResultsRenderer": {
                    "tabs": [{
                        "tabRenderer": {
                            "content": {
                                "sectionListRenderer": {
                                    "contents": [{
                                        "gridRenderer": {
                                            "items": [
                                                {
                                                    "musicTwoRowItemRenderer": {
                                                        "title": { "runs": [{ "text": "Midnight Echoes" }] },
                                                        "subtitle": {
                                                            "runs": [
                                                                { "text": "Album" },
                                                                { "text": " • " },
                                                                {
                                                                    "text": "Solaris",
                                                                    "navigationEndpoint": {
                                                                        "browseEndpoint": {
                                                                            "browseId": "UCsolaris001",
                                                                            "browseEndpointContextSupportedConfigs": {
                                                                                "browseEndpointContextMusicConfig": {
                                                                                    "pageType": "MUSIC_PAGE_TYPE_ARTIST"
                                                                                }
                                                                            }
                                                                        }
                                                                    }
                                                                },
                                                                { "text": " • " },
                                                                { "text": "2024" }
                                                            ]
                                                        },
                                                        "navigationEndpoint": {
                                                            "browseEndpoint": {
                                                                "browseId": "MPREb_album001",
                                                                "browseEndpointContextSupportedConfigs": {
                                                                    "browseEndpointContextMusicConfig": {
                                                                        "pageType": "MUSIC_PAGE_TYPE_ALBUM"
                                                                    }
                                                                }
                                                            }
                                                        },
                                                        "thumbnailRenderer": {
                                                            "musicThumbnailRenderer": {
                                                                "thumbnail": {
                                                                    "thumbnails": [{ "url": "https://img.example/alb1.jpg", "width": 226, "height": 226 }]
                                                                }
                                                            }
                                                        }
                                                    }
                                                },
                                                {
                                                    "musicTwoRowItemRenderer": {
                                                        "title": { "runs": [{ "text": "Missing ID Album" }] },
                                                        "navigationEndpoint": { "browseEndpoint": { "browseId": "   " } }
                                                    }
                                                }
                                            ]
                                        }
                                    }]
                                }
                            }
                        }
                    }]
                }
            }
        });

        let cont_action = json!({
            "onResponseReceivedActions": [{
                "appendContinuationItemsAction": {
                    "continuationItems": [
                        {
                            "musicTwoRowItemRenderer": {
                                "title": { "runs": [{ "text": "Midnight Echoes Dup" }] },
                                "navigationEndpoint": {
                                    "browseEndpoint": { "browseId": "MPREb_album001" }
                                }
                            }
                        },
                        {
                            "musicResponsiveListItemRenderer": {
                                "navigationEndpoint": {
                                    "browseEndpoint": {
                                        "browseId": "MPREb_album002",
                                        "browseEndpointContextSupportedConfigs": {
                                            "browseEndpointContextMusicConfig": {
                                                "pageType": "MUSIC_PAGE_TYPE_ALBUM"
                                            }
                                        }
                                    }
                                },
                                "flexColumns": [
                                    {
                                        "musicResponsiveListItemFlexColumnRenderer": {
                                            "text": { "runs": [{ "text": "Neon Horizon" }] }
                                        }
                                    },
                                    {
                                        "musicResponsiveListItemFlexColumnRenderer": {
                                            "text": {
                                                "runs": [
                                                    { "text": "EP" },
                                                    { "text": " • " },
                                                    {
                                                        "text": "Vesper",
                                                        "navigationEndpoint": {
                                                            "browseEndpoint": {
                                                                "browseId": "UCvesper002",
                                                                "browseEndpointContextSupportedConfigs": {
                                                                    "browseEndpointContextMusicConfig": {
                                                                        "pageType": "MUSIC_PAGE_TYPE_ARTIST"
                                                                    }
                                                                }
                                                            }
                                                        }
                                                    }
                                                ]
                                            }
                                        }
                                    }
                                ]
                            }
                        }
                    ]
                }
            }]
        });

        let cont_legacy = json!({
            "continuationContents": {
                "gridContinuation": {
                    "items": [{
                        "musicTwoRowItemRenderer": {
                            "title": { "runs": [{ "text": "Starlight Suite" }] },
                            "subtitle": { "runs": [{ "text": "Album • Lyra" }] },
                            "navigationEndpoint": {
                                "browseEndpoint": { "browseId": "MPREb_album003" }
                            }
                        }
                    }]
                }
            }
        });

        let mut albums = parse_library_albums(&page1);
        let mut seen: HashSet<String> = albums.iter().map(|a| a.browse_id.clone()).collect();
        collect_library_albums(&cont_action, &mut albums, &mut seen);
        collect_library_albums(&cont_legacy, &mut albums, &mut seen);

        assert_eq!(albums.len(), 3);
        assert_eq!(albums[0].browse_id, "MPREb_album001");
        assert_eq!(albums[0].kind, BrowseKind::Album);
        assert_eq!(albums[0].artist_browse_id.as_deref(), Some("UCsolaris001"));
        assert_eq!(albums[0].artist_name.as_deref(), Some("Solaris"));
        assert_eq!(albums[1].browse_id, "MPREb_album002");
        assert_eq!(albums[1].kind, BrowseKind::Album);
        assert_eq!(albums[1].artist_browse_id.as_deref(), Some("UCvesper002"));
        assert_eq!(albums[1].artist_name.as_deref(), Some("Vesper"));
        assert_eq!(albums[2].browse_id, "MPREb_album003");
        assert_eq!(albums[2].kind, BrowseKind::Album);
    }

    #[test]
    fn library_artists_parsing_normalizes_mplauc_and_merges_with_deduplication() {
        let subscribed_resp = json!({
            "contents": {
                "singleColumnBrowseResultsRenderer": {
                    "tabs": [{
                        "tabRenderer": {
                            "content": {
                                "sectionListRenderer": {
                                    "contents": [{
                                        "musicShelfRenderer": {
                                            "contents": [
                                                {
                                                    "musicResponsiveListItemRenderer": {
                                                        "navigationEndpoint": {
                                                            "browseEndpoint": {
                                                                "browseId": "UCalphachannel01",
                                                                "browseEndpointContextSupportedConfigs": {
                                                                    "browseEndpointContextMusicConfig": {
                                                                        "pageType": "MUSIC_PAGE_TYPE_ARTIST"
                                                                    }
                                                                }
                                                            }
                                                        },
                                                        "flexColumns": [
                                                            { "musicResponsiveListItemFlexColumnRenderer": { "text": { "runs": [{ "text": "Alpha Waves" }] } } },
                                                            { "musicResponsiveListItemFlexColumnRenderer": { "text": { "runs": [{ "text": "120K subscribers" }] } } }
                                                        ]
                                                    }
                                                },
                                                {
                                                    "musicTwoRowItemRenderer": {
                                                        "title": { "runs": [{ "text": "Beta Pulse" }] },
                                                        "subtitle": { "runs": [{ "text": "Artist" }] },
                                                        "navigationEndpoint": {
                                                            "browseEndpoint": { "browseId": "UCbetachannel02" }
                                                        }
                                                    }
                                                }
                                            ]
                                        }
                                    }]
                                }
                            }
                        }
                    }]
                }
            }
        });

        let track_artists_resp = json!({
            "onResponseReceivedActions": [{
                "appendContinuationItemsAction": {
                    "continuationItems": [
                        {
                            "musicResponsiveListItemRenderer": {
                                "navigationEndpoint": {
                                    "browseEndpoint": {
                                        "browseId": "MPLAUCalphachannel01",
                                        "browseEndpointContextSupportedConfigs": {
                                            "browseEndpointContextMusicConfig": {
                                                "pageType": "MUSIC_PAGE_TYPE_LIBRARY_ARTIST"
                                            }
                                        }
                                    }
                                },
                                "flexColumns": [
                                    { "musicResponsiveListItemFlexColumnRenderer": { "text": { "runs": [{ "text": "Alpha Waves (Library)" }] } } },
                                    { "musicResponsiveListItemFlexColumnRenderer": { "text": { "runs": [{ "text": "14 songs" }] } } }
                                ]
                            }
                        },
                        {
                            "musicResponsiveListItemRenderer": {
                                "navigationEndpoint": {
                                    "browseEndpoint": {
                                        "browseId": "MPLAUCbetaalt999"
                                    }
                                },
                                "flexColumns": [
                                    { "musicResponsiveListItemFlexColumnRenderer": { "text": { "runs": [{ "text": "  beta pulse " }] } } },
                                    { "musicResponsiveListItemFlexColumnRenderer": { "text": { "runs": [{ "text": "5 songs" }] } } }
                                ]
                            }
                        },
                        {
                            "musicResponsiveListItemRenderer": {
                                "navigationEndpoint": {
                                    "browseEndpoint": {
                                        "browseId": "MPLAUCgammachannel03"
                                    }
                                },
                                "flexColumns": [
                                    { "musicResponsiveListItemFlexColumnRenderer": { "text": { "runs": [{ "text": "Gamma Echo" }] } } },
                                    { "musicResponsiveListItemFlexColumnRenderer": { "text": { "runs": [{ "text": "8 songs" }] } } }
                                ]
                            }
                        }
                    ]
                }
            }]
        });

        let subscribed = parse_library_artists(&subscribed_resp);
        let track_artists = parse_library_artists(&track_artists_resp);

        assert_eq!(subscribed.len(), 2);
        assert_eq!(track_artists.len(), 3);
        assert_eq!(track_artists[0].browse_id, "UCalphachannel01");
        assert_eq!(track_artists[2].browse_id, "UCgammachannel03");

        let merged = merge_library_artists(subscribed, track_artists);
        assert_eq!(merged.len(), 3);
        assert_eq!(merged[0].browse_id, "UCalphachannel01");
        assert_eq!(merged[0].title, "Alpha Waves");
        assert_eq!(merged[0].subtitle, "120K subscribers");
        assert_eq!(merged[1].browse_id, "UCbetachannel02");
        assert_eq!(merged[1].title, "Beta Pulse");
        assert_eq!(merged[2].browse_id, "UCgammachannel03");
        assert_eq!(merged[2].title, "Gamma Echo");
        for artist in &merged {
            assert_eq!(artist.kind, BrowseKind::Artist);
            assert_eq!(artist.artist_browse_id, None);
            assert_eq!(artist.artist_name, None);
        }
    }

    #[test]
    fn paginate_innertube_responses_stops_on_cycles_honors_cap_and_keeps_partial_on_error() {
        let make_cont_page = |vid: &str, next_tok: Option<&str>| {
            let mut items = vec![responsive_track_json(vid, vid, "Artist", "3:00")];
            if let Some(tok) = next_tok {
                items.push(json!({
                    "continuationItemRenderer": {
                        "continuationEndpoint": {
                            "continuationCommand": { "token": tok }
                        }
                    }
                }));
            }
            json!({
                "onResponseReceivedActions": [{
                    "appendContinuationItemsAction": { "continuationItems": items }
                }]
            })
        };

        // 1. Cycle termination: p1 -> t1 -> t2 -> t1 (stops before re-fetching t1)
        let first_cyclic = make_cont_page("v1", Some("t1"));
        let mut fetched_tokens = Vec::new();
        let mut tracks = Vec::new();
        let mut seen = HashSet::new();
        paginate_innertube_responses(
            &first_cyclic,
            10,
            |token| {
                fetched_tokens.push(token.to_string());
                match token {
                    "t1" => Ok(make_cont_page("v2", Some("t2"))),
                    "t2" => Ok(make_cont_page("v3", Some("t1"))),
                    other => Err(format!("unexpected token {other}")),
                }
            },
            |page| collect_browse_tracks(page, &mut tracks, &mut seen),
        );
        assert_eq!(fetched_tokens, vec!["t1", "t2"]);
        let ids: Vec<&str> = tracks.iter().map(|t| t.video_id.as_str()).collect();
        assert_eq!(ids, vec!["v1", "v2", "v3"]);

        // 2. Max pages cap honored (cap = 3 -> page 1 + 2 continuation pages)
        let first_capped = make_cont_page("c1", Some("n1"));
        let mut cap_tokens = Vec::new();
        let mut cap_tracks = Vec::new();
        let mut cap_seen = HashSet::new();
        paginate_innertube_responses(
            &first_capped,
            3,
            |token| {
                cap_tokens.push(token.to_string());
                match token {
                    "n1" => Ok(make_cont_page("c2", Some("n2"))),
                    "n2" => Ok(make_cont_page("c3", Some("n3"))),
                    "n3" => Ok(make_cont_page("c4", None)),
                    other => Err(format!("unexpected token {other}")),
                }
            },
            |page| collect_browse_tracks(page, &mut cap_tracks, &mut cap_seen),
        );
        assert_eq!(cap_tokens, vec!["n1", "n2"]);
        let cap_ids: Vec<&str> = cap_tracks.iter().map(|t| t.video_id.as_str()).collect();
        assert_eq!(cap_ids, vec!["c1", "c2", "c3"]);

        // 3. Transient continuation failure keeps already-collected pages
        let first_err = make_cont_page("e1", Some("ok1"));
        let mut err_tracks = Vec::new();
        let mut err_seen = HashSet::new();
        paginate_innertube_responses(
            &first_err,
            5,
            |token| match token {
                "ok1" => Ok(make_cont_page("e2", Some("fail2"))),
                _ => Err("transient network error".to_string()),
            },
            |page| collect_browse_tracks(page, &mut err_tracks, &mut err_seen),
        );
        let err_ids: Vec<&str> = err_tracks.iter().map(|t| t.video_id.as_str()).collect();
        assert_eq!(err_ids, vec!["e1", "e2"]);
    }

    #[test]
    fn is_response_logged_out_detects_logged_out_signals() {
        let logged_in_zero = json!({
            "responseContext": {
                "serviceTrackingParams": [
                    {
                        "service": "GFEEDBACK",
                        "params": [
                            { "key": "logged_in", "value": "0" }
                        ]
                    }
                ]
            }
        });
        assert!(is_response_logged_out(&logged_in_zero));

        let logged_in_one = json!({
            "responseContext": {
                "serviceTrackingParams": [
                    {
                        "service": "GFEEDBACK",
                        "params": [
                            { "key": "logged_in", "value": "1" }
                        ]
                    }
                ]
            }
        });
        assert!(!is_response_logged_out(&logged_in_one));

        let logged_out_true = json!({
            "responseContext": {
                "mainAppWebResponseContext": {
                    "loggedOut": true
                }
            }
        });
        assert!(is_response_logged_out(&logged_out_true));

        let logged_out_false = json!({
            "responseContext": {
                "mainAppWebResponseContext": {
                    "loggedOut": false
                }
            }
        });
        assert!(!is_response_logged_out(&logged_out_false));

        assert!(!is_response_logged_out(&json!({})));
        assert!(!is_response_logged_out(&json!({ "responseContext": {} })));
    }

    #[test]
    fn is_session_expired_error_recognizes_expired_and_auth_rejection_messages() {
        assert!(is_session_expired_error(YTM_SESSION_EXPIRED_ERROR));
        assert!(is_session_expired_error(
            "YouTube Music rejected authentication (browse, HTTP 401). Try re-copying your Cookie header from music.youtube.com."
        ));
        assert!(is_session_expired_error(
            "YouTube Music rejected authentication (player, HTTP 403). Try re-copying your Cookie header from music.youtube.com."
        ));
        assert!(!is_session_expired_error(
            "Network error calling YouTube Music (browse): connection reset"
        ));
    }

    #[test]
    fn ensure_authenticated_response_checks_logged_out_only_when_authenticated() {
        let auth_client = InnerTubeClient::new(Some(AuthCredentials {
            cookie: "SAPISID=test-sapisid-value".to_string(),
            account_label: None,
            auth_user: None,
        }));
        assert!(auth_client.is_authenticated());

        let guest_client = InnerTubeClient::new(None);
        assert!(!guest_client.is_authenticated());

        let logged_out_resp = json!({
            "responseContext": {
                "serviceTrackingParams": [{
                    "service": "GFEEDBACK",
                    "params": [{ "key": "logged_in", "value": "0" }]
                }]
            }
        });
        let logged_in_resp = json!({
            "responseContext": {
                "serviceTrackingParams": [{
                    "service": "GFEEDBACK",
                    "params": [{ "key": "logged_in", "value": "1" }]
                }]
            }
        });

        assert_eq!(
            auth_client.ensure_authenticated_response(&logged_out_resp),
            Err(YTM_SESSION_EXPIRED_ERROR.to_string())
        );
        assert_eq!(
            guest_client.ensure_authenticated_response(&logged_out_resp),
            Ok(())
        );
        assert_eq!(
            auth_client.ensure_authenticated_response(&logged_in_resp),
            Ok(())
        );
    }

    #[test]
    fn combine_library_results_propagates_session_expired_errors() {
        fn expired<T>() -> Result<T, String> {
            Err(YTM_SESSION_EXPIRED_ERROR.to_string())
        }

        assert_eq!(
            combine_library_results(expired(), Ok(vec![]), Ok(vec![]), Ok(vec![]), Ok(vec![])),
            Err(YTM_SESSION_EXPIRED_ERROR.to_string())
        );
        assert_eq!(
            combine_library_results(Ok(vec![]), expired(), Ok(vec![]), Ok(vec![]), Ok(vec![])),
            Err(YTM_SESSION_EXPIRED_ERROR.to_string())
        );
        assert_eq!(
            combine_library_results(Ok(vec![]), Ok(vec![]), expired(), Ok(vec![]), Ok(vec![])),
            Err(YTM_SESSION_EXPIRED_ERROR.to_string())
        );
        assert_eq!(
            combine_library_results(Ok(vec![]), Ok(vec![]), Ok(vec![]), expired(), Ok(vec![])),
            Err(YTM_SESSION_EXPIRED_ERROR.to_string())
        );
        assert_eq!(
            combine_library_results(Ok(vec![]), Ok(vec![]), Ok(vec![]), Ok(vec![]), expired()),
            Err(YTM_SESSION_EXPIRED_ERROR.to_string())
        );
    }
}
