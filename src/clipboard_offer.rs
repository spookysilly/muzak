use crate::models::{BrowseKind, CollectionDetail, MusicProvider, Track};

const MAX_URL_CHARS: usize = 2048;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClipboardMediaTarget {
    Track {
        provider: MusicProvider,
        video_id: String,
        playlist_id: Option<String>,
        raw_url: String,
    },
    Playlist {
        provider: MusicProvider,
        playlist_id: String,
        kind: BrowseKind,
        raw_url: String,
    },
}

impl ClipboardMediaTarget {
    #[cfg(test)]
    pub fn raw_url(&self) -> &str {
        match self {
            Self::Track { raw_url, .. } | Self::Playlist { raw_url, .. } => raw_url,
        }
    }

    #[allow(dead_code)]
    pub fn provider(&self) -> MusicProvider {
        match self {
            Self::Track { provider, .. } | Self::Playlist { provider, .. } => *provider,
        }
    }

    #[allow(dead_code)]
    pub fn kind(&self) -> Option<BrowseKind> {
        match self {
            Self::Track { .. } => None,
            Self::Playlist { kind, .. } => Some(*kind),
        }
    }

    pub fn dedupe_key(&self) -> String {
        match self {
            Self::Track {
                provider: MusicProvider::YouTubeMusic,
                video_id,
                ..
            } => format!("track:{video_id}"),
            Self::Playlist {
                provider: MusicProvider::YouTubeMusic,
                playlist_id,
                ..
            } => format!("playlist:{playlist_id}"),
            Self::Track {
                provider: MusicProvider::Spotify,
                video_id,
                ..
            } => format!("spotify:track:{video_id}"),
            Self::Playlist {
                provider: MusicProvider::Spotify,
                playlist_id,
                kind,
                ..
            } => {
                let kind_str = match kind {
                    BrowseKind::Album => "album",
                    BrowseKind::Playlist => "playlist",
                    BrowseKind::Artist => "artist",
                };
                format!("spotify:{kind_str}:{playlist_id}")
            }
        }
    }

    pub fn video_id(&self) -> Option<&str> {
        match self {
            Self::Track { video_id, .. } => Some(video_id),
            Self::Playlist { .. } => None,
        }
    }

    pub fn playlist_id(&self) -> Option<&str> {
        match self {
            Self::Track { playlist_id, .. } => playlist_id.as_deref(),
            Self::Playlist { playlist_id, .. } => Some(playlist_id),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClipboardOfferStatus {
    Loading,
    Ready,
    Error(String),
}

#[derive(Clone, Debug)]
pub struct ClipboardOfferState {
    pub target: ClipboardMediaTarget,
    pub status: ClipboardOfferStatus,
    pub track: Option<Track>,
    pub playlist: Option<CollectionDetail>,
    pub seq: u64,
}

pub fn parse_youtube_url(input: &str) -> Option<ClipboardMediaTarget> {
    if input.len() > MAX_URL_CHARS * 4 {
        return None;
    }

    let cleaned = unwrap_url_token(input);
    if cleaned.is_empty()
        || cleaned.chars().count() > MAX_URL_CHARS
        || cleaned.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return None;
    }

    let after_scheme = strip_supported_scheme(cleaned)?;
    let (authority, rest) = split_authority(after_scheme);
    if authority.is_empty() || authority.contains('@') {
        return None;
    }

    let host = parse_allowed_host(authority)?;
    let path_and_query = rest.split('#').next().unwrap_or("");
    let (path, query) = match path_and_query.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (path_and_query, None),
    };

    let segments: Vec<&str> = path.split('/').filter(|seg| !seg.is_empty()).collect();
    let v_param = query.and_then(|q| find_query_param(q, "v"));
    let list_param = query.and_then(|q| find_query_param(q, "list"));
    let optional_playlist = list_param
        .as_deref()
        .filter(|id| is_valid_playlist_id(id))
        .map(str::to_string);

    if host == "youtu.be" {
        let [video_id] = segments.as_slice() else {
            return None;
        };
        if !is_valid_video_id(video_id) {
            return None;
        }
        return Some(ClipboardMediaTarget::Track {
            provider: MusicProvider::YouTubeMusic,
            video_id: (*video_id).to_string(),
            playlist_id: optional_playlist,
            raw_url: cleaned.to_string(),
        });
    }

    match segments.as_slice() {
        ["watch"] => {
            let video_id = v_param?;
            if !is_valid_video_id(&video_id) {
                return None;
            }
            Some(ClipboardMediaTarget::Track {
                provider: MusicProvider::YouTubeMusic,
                video_id,
                playlist_id: optional_playlist,
                raw_url: cleaned.to_string(),
            })
        }
        ["shorts", video_id] | ["live", video_id] => {
            if !is_valid_video_id(video_id) {
                return None;
            }
            Some(ClipboardMediaTarget::Track {
                provider: MusicProvider::YouTubeMusic,
                video_id: (*video_id).to_string(),
                playlist_id: optional_playlist,
                raw_url: cleaned.to_string(),
            })
        }
        ["playlist"] => {
            let playlist_id = list_param?;
            if !is_valid_playlist_id(&playlist_id) {
                return None;
            }
            Some(ClipboardMediaTarget::Playlist {
                provider: MusicProvider::YouTubeMusic,
                playlist_id,
                kind: BrowseKind::Playlist,
                raw_url: cleaned.to_string(),
            })
        }
        _ => None,
    }
}

#[allow(dead_code)]
pub fn parse_spotify_url(input: &str) -> Option<ClipboardMediaTarget> {
    if input.len() > MAX_URL_CHARS * 4 {
        return None;
    }

    let cleaned = unwrap_url_token(input);
    if cleaned.is_empty()
        || cleaned.chars().count() > MAX_URL_CHARS
        || cleaned.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return None;
    }

    if cleaned.len() >= 8
        && cleaned.is_char_boundary(8)
        && cleaned[..8].eq_ignore_ascii_case("spotify:")
    {
        let parts: Vec<&str> = cleaned.split(':').collect();
        return match parts.as_slice() {
            [_, kind, id] if is_valid_spotify_id(id) => {
                if kind.eq_ignore_ascii_case("track") {
                    Some(ClipboardMediaTarget::Track {
                        provider: MusicProvider::Spotify,
                        video_id: (*id).to_string(),
                        playlist_id: None,
                        raw_url: cleaned.to_string(),
                    })
                } else {
                    let browse_kind = parse_spotify_browse_kind(kind)?;
                    Some(ClipboardMediaTarget::Playlist {
                        provider: MusicProvider::Spotify,
                        playlist_id: (*id).to_string(),
                        kind: browse_kind,
                        raw_url: cleaned.to_string(),
                    })
                }
            }
            [_, user_kw, user, playlist_kw, id]
                if user_kw.eq_ignore_ascii_case("user")
                    && !user.is_empty()
                    && playlist_kw.eq_ignore_ascii_case("playlist")
                    && is_valid_spotify_id(id) =>
            {
                Some(ClipboardMediaTarget::Playlist {
                    provider: MusicProvider::Spotify,
                    playlist_id: (*id).to_string(),
                    kind: BrowseKind::Playlist,
                    raw_url: cleaned.to_string(),
                })
            }
            _ => None,
        };
    }

    let after_scheme = strip_supported_scheme(cleaned)?;
    let (authority, rest) = split_authority(after_scheme);
    if authority.is_empty() || authority.contains('@') {
        return None;
    }

    if !is_allowed_spotify_host(authority) {
        return None;
    }
    let path_and_query = rest.split('#').next().unwrap_or("");
    let path = path_and_query.split('?').next().unwrap_or("");
    let segments: Vec<&str> = path.split('/').filter(|seg| !seg.is_empty()).collect();

    let mut slice = segments.as_slice();
    if let Some(first) = slice.first()
        && is_spotify_intl_segment(first)
    {
        slice = &slice[1..];
    }
    if let Some(first) = slice.first()
        && first.eq_ignore_ascii_case("embed")
    {
        slice = &slice[1..];
    }

    match slice {
        [kind, id] if is_valid_spotify_id(id) => {
            if kind.eq_ignore_ascii_case("track") {
                Some(ClipboardMediaTarget::Track {
                    provider: MusicProvider::Spotify,
                    video_id: (*id).to_string(),
                    playlist_id: None,
                    raw_url: cleaned.to_string(),
                })
            } else {
                let browse_kind = parse_spotify_browse_kind(kind)?;
                Some(ClipboardMediaTarget::Playlist {
                    provider: MusicProvider::Spotify,
                    playlist_id: (*id).to_string(),
                    kind: browse_kind,
                    raw_url: cleaned.to_string(),
                })
            }
        }
        [user_kw, user, playlist_kw, id]
            if user_kw.eq_ignore_ascii_case("user")
                && !user.is_empty()
                && playlist_kw.eq_ignore_ascii_case("playlist")
                && is_valid_spotify_id(id) =>
        {
            Some(ClipboardMediaTarget::Playlist {
                provider: MusicProvider::Spotify,
                playlist_id: (*id).to_string(),
                kind: BrowseKind::Playlist,
                raw_url: cleaned.to_string(),
            })
        }
        _ => None,
    }
}

#[allow(dead_code)]
pub fn parse_media_url(input: &str) -> Option<ClipboardMediaTarget> {
    parse_youtube_url(input).or_else(|| parse_spotify_url(input))
}

fn unwrap_url_token(input: &str) -> &str {
    let mut s = input.trim();
    loop {
        if let Some(inner) = s.strip_prefix('<').and_then(|t| t.strip_suffix('>')) {
            s = inner.trim();
        } else if let Some(inner) = s.strip_prefix('"').and_then(|t| t.strip_suffix('"')) {
            s = inner.trim();
        } else if let Some(inner) = s.strip_prefix('\'').and_then(|t| t.strip_suffix('\'')) {
            s = inner.trim();
        } else {
            break;
        }
    }
    s
}

fn strip_supported_scheme(s: &str) -> Option<&str> {
    let authority_end = s.find(['/', '?', '#']).unwrap_or(s.len());
    if let Some(scheme_end) = s.find("://")
        && scheme_end < authority_end
    {
        let scheme = &s[..scheme_end];
        let rest = &s[scheme_end + 3..];
        if scheme.eq_ignore_ascii_case("https") || scheme.eq_ignore_ascii_case("http") {
            return Some(rest);
        }
        return None;
    }
    Some(s)
}

fn split_authority(s: &str) -> (&str, &str) {
    match s.find(['/', '?', '#']) {
        Some(idx) => (&s[..idx], &s[idx..]),
        None => (s, ""),
    }
}

fn parse_allowed_host(authority: &str) -> Option<&'static str> {
    let host = match authority.split_once(':') {
        Some((h, port)) => {
            if port.is_empty()
                || !port.bytes().all(|b| b.is_ascii_digit())
                || port.parse::<u16>().is_err()
            {
                return None;
            }
            h
        }
        None => authority,
    };

    if host.eq_ignore_ascii_case("music.youtube.com") {
        Some("music.youtube.com")
    } else if host.eq_ignore_ascii_case("www.youtube.com") {
        Some("www.youtube.com")
    } else if host.eq_ignore_ascii_case("youtube.com") {
        Some("youtube.com")
    } else if host.eq_ignore_ascii_case("m.youtube.com") {
        Some("m.youtube.com")
    } else if host.eq_ignore_ascii_case("youtu.be") {
        Some("youtu.be")
    } else {
        None
    }
}

fn strip_html_amp_prefix(mut s: &str) -> &str {
    while s.len() >= 4 && s[..4].eq_ignore_ascii_case("amp;") {
        s = &s[4..];
    }
    s
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn percent_decode_ascii(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return None;
            }
            let hi = hex_val(bytes[i + 1])?;
            let lo = hex_val(bytes[i + 2])?;
            let decoded = (hi << 4) | lo;
            if !decoded.is_ascii() {
                return None;
            }
            out.push(decoded as char);
            i += 3;
        } else {
            let b = bytes[i];
            if !b.is_ascii() {
                return None;
            }
            out.push(b as char);
            i += 1;
        }
    }
    Some(out)
}

fn find_query_param(query: &str, name: &str) -> Option<String> {
    for (idx, raw_pair) in query.split('&').enumerate() {
        let pair = if idx > 0 {
            strip_html_amp_prefix(raw_pair)
        } else {
            raw_pair
        };
        if let Some((key, value)) = pair.split_once('=')
            && key == name
            && !value.is_empty()
        {
            return percent_decode_ascii(value);
        }
    }
    None
}

fn is_allowed_spotify_host(authority: &str) -> bool {
    let host = match authority.split_once(':') {
        Some((h, port)) => {
            if port.is_empty()
                || !port.bytes().all(|b| b.is_ascii_digit())
                || port.parse::<u16>().is_err()
            {
                return false;
            }
            h
        }
        None => authority,
    };

    host.eq_ignore_ascii_case("open.spotify.com") || host.eq_ignore_ascii_case("play.spotify.com")
}

fn parse_spotify_browse_kind(segment: &str) -> Option<BrowseKind> {
    if segment.eq_ignore_ascii_case("album") {
        Some(BrowseKind::Album)
    } else if segment.eq_ignore_ascii_case("playlist") {
        Some(BrowseKind::Playlist)
    } else if segment.eq_ignore_ascii_case("artist") {
        Some(BrowseKind::Artist)
    } else {
        None
    }
}

fn is_spotify_intl_segment(segment: &str) -> bool {
    segment.len() > 5
        && segment.is_char_boundary(5)
        && segment[..5].eq_ignore_ascii_case("intl-")
        && segment[5..]
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

fn is_valid_spotify_id(id: &str) -> bool {
    id.len() == 22 && id.bytes().all(|b| b.is_ascii_alphanumeric())
}

fn is_valid_video_id(id: &str) -> bool {
    id.len() == 11
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn is_valid_playlist_id(id: &str) -> bool {
    (2..=128).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_standard_watch_urls_across_hosts_and_schemes() {
        let cases = [
            "https://music.youtube.com/watch?v=dQw4w9WgXcQ",
            "http://www.youtube.com/watch?v=dQw4w9WgXcQ",
            "https://youtube.com/watch?v=dQw4w9WgXcQ",
            "https://m.youtube.com/watch?v=dQw4w9WgXcQ",
            "HTTPS://MUSIC.YOUTUBE.COM:443/watch?v=dQw4w9WgXcQ",
            "music.youtube.com/watch?v=dQw4w9WgXcQ",
            "www.youtube.com/watch?v=dQw4w9WgXcQ",
            "youtube.com/watch?v=dQw4w9WgXcQ",
            "m.youtube.com/watch?v=dQw4w9WgXcQ",
        ];

        for raw in cases {
            let parsed = parse_youtube_url(raw).unwrap_or_else(|| panic!("expected parse for {raw}"));
            assert_eq!(
                parsed,
                ClipboardMediaTarget::Track {
                    provider: MusicProvider::YouTubeMusic,
                    video_id: "dQw4w9WgXcQ".to_string(),
                    playlist_id: None,
                    raw_url: raw.to_string(),
                }
            );
            assert_eq!(parsed.provider(), MusicProvider::YouTubeMusic);
            assert_eq!(parsed.kind(), None);
            assert_eq!(parsed.raw_url(), raw);
            assert_eq!(parsed.dedupe_key(), "track:dQw4w9WgXcQ");
            assert_eq!(parsed.video_id(), Some("dQw4w9WgXcQ"));
            assert_eq!(parsed.playlist_id(), None);
        }
    }

    #[test]
    fn parses_watch_url_with_reordered_query_params_and_playlist() {
        let raw = "https://music.youtube.com/watch?si=abc123&list=OLAK5uy_k9aB_123-xyz&v=a1B2c3D4-_9&t=42#section";
        let parsed = parse_youtube_url(raw).expect("should parse track with list");
        assert_eq!(
            parsed,
            ClipboardMediaTarget::Track {
                provider: MusicProvider::YouTubeMusic,
                video_id: "a1B2c3D4-_9".to_string(),
                playlist_id: Some("OLAK5uy_k9aB_123-xyz".to_string()),
                raw_url: raw.to_string(),
            }
        );
        assert_eq!(parsed.dedupe_key(), "track:a1B2c3D4-_9");
        assert_eq!(parsed.video_id(), Some("a1B2c3D4-_9"));
        assert_eq!(parsed.playlist_id(), Some("OLAK5uy_k9aB_123-xyz"));
    }

    #[test]
    fn parses_youtu_be_short_links() {
        let raw = "https://youtu.be/dQw4w9WgXcQ?si=xyz789&list=PL_12345-abc&t=15";
        let parsed = parse_youtube_url(raw).expect("should parse youtu.be link");
        assert_eq!(
            parsed,
            ClipboardMediaTarget::Track {
                provider: MusicProvider::YouTubeMusic,
                video_id: "dQw4w9WgXcQ".to_string(),
                playlist_id: Some("PL_12345-abc".to_string()),
                raw_url: raw.to_string(),
            }
        );

        let bare = "youtu.be/9bZkp7q19f0";
        let parsed_bare = parse_youtube_url(bare).expect("should parse bare youtu.be");
        assert_eq!(parsed_bare.video_id(), Some("9bZkp7q19f0"));
        assert_eq!(parsed_bare.playlist_id(), None);
    }

    #[test]
    fn parses_shorts_and_live_urls() {
        let shorts = "https://www.youtube.com/shorts/dQw4w9WgXcQ?feature=share";
        let parsed_shorts = parse_youtube_url(shorts).expect("should parse shorts");
        assert_eq!(parsed_shorts.video_id(), Some("dQw4w9WgXcQ"));
        assert_eq!(parsed_shorts.dedupe_key(), "track:dQw4w9WgXcQ");

        let live = "https://youtube.com/live/jfKfPfyJRdk?si=abc&list=RDCLAK5uy_abc";
        let parsed_live = parse_youtube_url(live).expect("should parse live");
        assert_eq!(parsed_live.video_id(), Some("jfKfPfyJRdk"));
        assert_eq!(parsed_live.playlist_id(), Some("RDCLAK5uy_abc"));
    }

    #[test]
    fn parses_playlist_urls() {
        let raw = "https://music.youtube.com/playlist?si=foo&list=PLFgquLnL59alCl_2TQvOiD5Vgm1hCaGSI";
        let parsed = parse_youtube_url(raw).expect("should parse playlist");
        assert_eq!(
            parsed,
            ClipboardMediaTarget::Playlist {
                provider: MusicProvider::YouTubeMusic,
                playlist_id: "PLFgquLnL59alCl_2TQvOiD5Vgm1hCaGSI".to_string(),
                kind: BrowseKind::Playlist,
                raw_url: raw.to_string(),
            }
        );
        assert_eq!(parsed.provider(), MusicProvider::YouTubeMusic);
        assert_eq!(parsed.kind(), Some(BrowseKind::Playlist));
        assert_eq!(parsed.raw_url(), raw);
        assert_eq!(parsed.dedupe_key(), "playlist:PLFgquLnL59alCl_2TQvOiD5Vgm1hCaGSI");
        assert_eq!(parsed.video_id(), None);
        assert_eq!(parsed.playlist_id(), Some("PLFgquLnL59alCl_2TQvOiD5Vgm1hCaGSI"));
    }

    #[test]
    fn trims_whitespace_and_surrounding_wrappers() {
        let bracketed = "  <https://music.youtube.com/watch?v=dQw4w9WgXcQ> \n";
        let parsed = parse_youtube_url(bracketed).expect("should unwrap angle brackets");
        assert_eq!(parsed.raw_url(), "https://music.youtube.com/watch?v=dQw4w9WgXcQ");
        assert_eq!(parsed.video_id(), Some("dQw4w9WgXcQ"));

        let double_quoted = "\t\"https://youtu.be/dQw4w9WgXcQ\" ";
        let parsed_dq = parse_youtube_url(double_quoted).expect("should unwrap double quotes");
        assert_eq!(parsed_dq.raw_url(), "https://youtu.be/dQw4w9WgXcQ");

        let single_quoted = "'music.youtube.com/playlist?list=OLAK5uy_test123'";
        let parsed_sq = parse_youtube_url(single_quoted).expect("should unwrap single quotes");
        assert_eq!(parsed_sq.playlist_id(), Some("OLAK5uy_test123"));
        assert_eq!(parsed_sq.raw_url(), "music.youtube.com/playlist?list=OLAK5uy_test123");
    }

    #[test]
    fn ignores_invalid_optional_playlist_on_track_urls() {
        let raw = "https://music.youtube.com/watch?v=dQw4w9WgXcQ&list=x";
        let parsed = parse_youtube_url(raw).expect("track should still parse");
        assert_eq!(parsed.video_id(), Some("dQw4w9WgXcQ"));
        assert_eq!(parsed.playlist_id(), None);
    }

    #[test]
    fn rejects_non_youtube_hosts_and_bad_schemes() {
        let rejected = [
            "https://open.spotify.com/track/4cOdK2wGLETKBW3PvgPWqT",
            "https://example.com/watch?v=dQw4w9WgXcQ",
            "https://notyoutube.com/watch?v=dQw4w9WgXcQ",
            "https://youtube.com.evil.com/watch?v=dQw4w9WgXcQ",
            "https://youtube.com@evil.com/watch?v=dQw4w9WgXcQ",
            "ftp://youtube.com/watch?v=dQw4w9WgXcQ",
            "javascript:youtube.com/watch?v=dQw4w9WgXcQ",
            "mailto:youtube.com/watch?v=dQw4w9WgXcQ",
            "https://youtube.com:notaport/watch?v=dQw4w9WgXcQ",
            "https://youtube.com:99999/watch?v=dQw4w9WgXcQ",
            "//youtube.com/watch?v=dQw4w9WgXcQ",
        ];

        for raw in rejected {
            assert_eq!(parse_youtube_url(raw), None, "should reject {raw}");
        }
    }

    #[test]
    fn rejects_malformed_ids_paths_paragraphs_and_oversized_inputs() {
        let long_query = format!(
            "https://music.youtube.com/watch?v=dQw4w9WgXcQ&pad={}",
            "a".repeat(2048)
        );
        let too_long_playlist = format!(
            "https://music.youtube.com/playlist?list={}",
            "P".repeat(129)
        );
        let rejected = [
            "",
            "   \n\t  ",
            "hello world",
            "check this out https://youtu.be/dQw4w9WgXcQ",
            "https://youtu.be/dQw4w9WgXcQ\nhttps://youtu.be/9bZkp7q19f0",
            "<https://youtu.be/dQw4w9WgXcQ",
            "https://music.youtube.com/",
            "https://music.youtube.com/channel/UC1234567890",
            "https://music.youtube.com/watch",
            "https://music.youtube.com/watch?v=short",
            "https://music.youtube.com/watch?v=too_long_123",
            "https://music.youtube.com/watch?v=dQw4w9WgXc!",
            "https://youtu.be/dQw4w9WgXcQ/extra",
            "https://www.youtube.com/shorts/short",
            "https://www.youtube.com/live/dQw4w9WgXcQ/extra",
            "https://music.youtube.com/playlist",
            "https://music.youtube.com/playlist?list=a",
            "https://music.youtube.com/playlist?list=PL!invalid",
            &long_query,
            &too_long_playlist,
        ];

        for raw in rejected {
            assert_eq!(parse_youtube_url(raw), None, "should reject {raw}");
        }
    }

    #[test]
    fn parses_html_entities_duplicate_empty_params_percent_encoded_ids_and_schemeless_query_urls() {
        let html_amp =
            "https://music.youtube.com/watch?si=abc&amp;v=dQw4w9WgXcQ&amp;list=PL_123-abc";
        let parsed_amp = parse_youtube_url(html_amp).expect("should parse &amp; query params");
        assert_eq!(parsed_amp.video_id(), Some("dQw4w9WgXcQ"));
        assert_eq!(parsed_amp.playlist_id(), Some("PL_123-abc"));

        let dup_empty = "https://music.youtube.com/watch?v=&v=dQw4w9WgXcQ&list=&list=OLAK5uy_abc";
        let parsed_dup = parse_youtube_url(dup_empty).expect("should skip empty duplicate params");
        assert_eq!(parsed_dup.video_id(), Some("dQw4w9WgXcQ"));
        assert_eq!(parsed_dup.playlist_id(), Some("OLAK5uy_abc"));

        let encoded =
            "https://music.youtube.com/watch?v=a1B2c3D4%2D%5F9&list=OLAK5uy%5Fk9aB%2dxyz";
        let parsed_enc = parse_youtube_url(encoded).expect("should percent-decode - and _ in IDs");
        assert_eq!(parsed_enc.video_id(), Some("a1B2c3D4-_9"));
        assert_eq!(parsed_enc.playlist_id(), Some("OLAK5uy_k9aB-xyz"));

        let schemeless_with_next =
            "music.youtube.com/watch?v=dQw4w9WgXcQ&next=https://example.com/callback";
        let parsed_schemeless = parse_youtube_url(schemeless_with_next)
            .expect("should not misparse :// inside query param as a scheme");
        assert_eq!(parsed_schemeless.video_id(), Some("dQw4w9WgXcQ"));

        assert_eq!(
            parse_youtube_url("https://music.youtube.com/watch?v=a1B2c3D4%ZZ9"),
            None
        );
        assert_eq!(
            parse_youtube_url("https://music.youtube.com/watch?v=a1B2c3D4%2"),
            None
        );
    }

    #[test]
    fn parses_spotify_urls_across_variants_and_wrappers() {
        let track_cases = [
            "https://open.spotify.com/track/4cOdK2wGLETKBW3PvgPWqT",
            "https://open.spotify.com/track/4cOdK2wGLETKBW3PvgPWqT?si=abc123#section",
            "http://play.spotify.com/track/4cOdK2wGLETKBW3PvgPWqT",
            "open.spotify.com/track/4cOdK2wGLETKBW3PvgPWqT",
            "HTTPS://OPEN.SPOTIFY.COM:443/track/4cOdK2wGLETKBW3PvgPWqT?si=xyz",
            "  <https://open.spotify.com/track/4cOdK2wGLETKBW3PvgPWqT> ",
            "\"open.spotify.com/track/4cOdK2wGLETKBW3PvgPWqT\"",
            "'https://open.spotify.com/intl-es/track/4cOdK2wGLETKBW3PvgPWqT?si=123'",
            "https://open.spotify.com/embed/track/4cOdK2wGLETKBW3PvgPWqT",
            "https://open.spotify.com/intl-pt-br/embed/track/4cOdK2wGLETKBW3PvgPWqT?utm_source=generator",
        ];

        for raw in track_cases {
            let parsed =
                parse_spotify_url(raw).unwrap_or_else(|| panic!("expected Spotify track for {raw}"));
            assert_eq!(parsed.provider(), MusicProvider::Spotify);
            assert_eq!(parsed.kind(), None);
            assert_eq!(parsed.video_id(), Some("4cOdK2wGLETKBW3PvgPWqT"));
            assert_eq!(parsed.playlist_id(), None);
            assert_eq!(parsed.dedupe_key(), "spotify:track:4cOdK2wGLETKBW3PvgPWqT");
        }

        let album = parse_spotify_url(
            "https://open.spotify.com/intl-ja/album/4aawyAB9vmqN3uQ7FjRGTy?si=def",
        )
        .expect("should parse Spotify album");
        assert_eq!(
            album,
            ClipboardMediaTarget::Playlist {
                provider: MusicProvider::Spotify,
                playlist_id: "4aawyAB9vmqN3uQ7FjRGTy".to_string(),
                kind: BrowseKind::Album,
                raw_url: "https://open.spotify.com/intl-ja/album/4aawyAB9vmqN3uQ7FjRGTy?si=def"
                    .to_string(),
            }
        );
        assert_eq!(album.provider(), MusicProvider::Spotify);
        assert_eq!(album.kind(), Some(BrowseKind::Album));
        assert_eq!(album.dedupe_key(), "spotify:album:4aawyAB9vmqN3uQ7FjRGTy");

        let playlist = parse_spotify_url(
            "https://open.spotify.com/playlist/37i9dQZF1DXcBWIGoYBM5M?si=xyz#top",
        )
        .expect("should parse Spotify playlist");
        assert_eq!(playlist.kind(), Some(BrowseKind::Playlist));
        assert_eq!(playlist.playlist_id(), Some("37i9dQZF1DXcBWIGoYBM5M"));
        assert_eq!(
            playlist.dedupe_key(),
            "spotify:playlist:37i9dQZF1DXcBWIGoYBM5M"
        );

        let user_playlist = parse_spotify_url(
            "https://open.spotify.com/user/spotify/playlist/37i9dQZF1DXcBWIGoYBM5M",
        )
        .expect("should parse Spotify user playlist");
        assert_eq!(user_playlist.kind(), Some(BrowseKind::Playlist));
        assert_eq!(user_playlist.playlist_id(), Some("37i9dQZF1DXcBWIGoYBM5M"));
        assert_eq!(
            user_playlist.dedupe_key(),
            "spotify:playlist:37i9dQZF1DXcBWIGoYBM5M"
        );

        let artist = parse_spotify_url(
            "https://open.spotify.com/artist/0OdUWJ0sBjDrqHygGUXeCF?si=artist",
        )
        .expect("should parse Spotify artist");
        assert_eq!(artist.kind(), Some(BrowseKind::Artist));
        assert_eq!(artist.playlist_id(), Some("0OdUWJ0sBjDrqHygGUXeCF"));
        assert_eq!(artist.dedupe_key(), "spotify:artist:0OdUWJ0sBjDrqHygGUXeCF");
    }

    #[test]
    fn parses_spotify_uris() {
        let track = parse_spotify_url("spotify:track:4cOdK2wGLETKBW3PvgPWqT")
            .expect("should parse spotify:track URI");
        assert_eq!(
            track,
            ClipboardMediaTarget::Track {
                provider: MusicProvider::Spotify,
                video_id: "4cOdK2wGLETKBW3PvgPWqT".to_string(),
                playlist_id: None,
                raw_url: "spotify:track:4cOdK2wGLETKBW3PvgPWqT".to_string(),
            }
        );

        let album = parse_spotify_url("SPOTIFY:album:4aawyAB9vmqN3uQ7FjRGTy")
            .expect("should parse spotify:album URI");
        assert_eq!(album.kind(), Some(BrowseKind::Album));
        assert_eq!(album.playlist_id(), Some("4aawyAB9vmqN3uQ7FjRGTy"));
        assert_eq!(album.dedupe_key(), "spotify:album:4aawyAB9vmqN3uQ7FjRGTy");

        let playlist = parse_spotify_url("spotify:playlist:37i9dQZF1DXcBWIGoYBM5M")
            .expect("should parse spotify:playlist URI");
        assert_eq!(playlist.kind(), Some(BrowseKind::Playlist));
        assert_eq!(playlist.playlist_id(), Some("37i9dQZF1DXcBWIGoYBM5M"));

        let artist = parse_spotify_url("spotify:artist:0OdUWJ0sBjDrqHygGUXeCF")
            .expect("should parse spotify:artist URI");
        assert_eq!(artist.kind(), Some(BrowseKind::Artist));
        assert_eq!(artist.playlist_id(), Some("0OdUWJ0sBjDrqHygGUXeCF"));

        let user_playlist = parse_spotify_url("  <spotify:user:alice:playlist:37i9dQZF1DXcBWIGoYBM5M> ")
            .expect("should parse spotify:user:playlist URI");
        assert_eq!(user_playlist.kind(), Some(BrowseKind::Playlist));
        assert_eq!(user_playlist.playlist_id(), Some("37i9dQZF1DXcBWIGoYBM5M"));
        assert_eq!(
            user_playlist.raw_url(),
            "spotify:user:alice:playlist:37i9dQZF1DXcBWIGoYBM5M"
        );
    }

    #[test]
    fn rejects_invalid_spotify_inputs() {
        let long_spotify = format!(
            "https://open.spotify.com/track/4cOdK2wGLETKBW3PvgPWqT?pad={}",
            "a".repeat(2048)
        );
        let rejected = [
            "",
            "   ",
            "https://open.spotify.com/track/shortid",
            "https://open.spotify.com/track/4cOdK2wGLETKBW3PvgPWqT123",
            "https://open.spotify.com/track/4cOdK2wGLETKBW3PvgPWq-",
            "https://open.spotify.com/track/4cOdK2wGLETKBW3PvgPWq_",
            "https://open.spotify.com/episode/4cOdK2wGLETKBW3PvgPWqT",
            "https://open.spotify.com/show/4cOdK2wGLETKBW3PvgPWqT",
            "https://open.spotify.com/track/4cOdK2wGLETKBW3PvgPWqT/extra",
            "https://open.spotify.com/intl-/track/4cOdK2wGLETKBW3PvgPWqT",
            "https://spotify.com/track/4cOdK2wGLETKBW3PvgPWqT",
            "https://open.spotify.com.evil.com/track/4cOdK2wGLETKBW3PvgPWqT",
            "https://open.spotify.com@evil.com/track/4cOdK2wGLETKBW3PvgPWqT",
            "ftp://open.spotify.com/track/4cOdK2wGLETKBW3PvgPWqT",
            "https://open.spotify.com:99999/track/4cOdK2wGLETKBW3PvgPWqT",
            "spotify:track:short",
            "spotify:track:4cOdK2wGLETKBW3PvgPWq!",
            "spotify:episode:4cOdK2wGLETKBW3PvgPWqT",
            "spotify:user::playlist:37i9dQZF1DXcBWIGoYBM5M",
            "https://music.youtube.com/watch?v=dQw4w9WgXcQ",
            "check https://open.spotify.com/track/4cOdK2wGLETKBW3PvgPWqT",
            &long_spotify,
        ];

        for raw in rejected {
            assert_eq!(parse_spotify_url(raw), None, "should reject {raw}");
        }
    }

    #[test]
    fn parse_media_url_dispatches_youtube_and_spotify() {
        let yt = parse_media_url("https://music.youtube.com/watch?v=dQw4w9WgXcQ")
            .expect("parse_media_url should parse YouTube");
        assert_eq!(yt.provider(), MusicProvider::YouTubeMusic);
        assert_eq!(yt.video_id(), Some("dQw4w9WgXcQ"));

        let sp_url = parse_media_url("https://open.spotify.com/track/4cOdK2wGLETKBW3PvgPWqT")
            .expect("parse_media_url should parse Spotify URL");
        assert_eq!(sp_url.provider(), MusicProvider::Spotify);
        assert_eq!(sp_url.video_id(), Some("4cOdK2wGLETKBW3PvgPWqT"));

        let sp_uri = parse_media_url("spotify:album:4aawyAB9vmqN3uQ7FjRGTy")
            .expect("parse_media_url should parse Spotify URI");
        assert_eq!(sp_uri.provider(), MusicProvider::Spotify);
        assert_eq!(sp_uri.kind(), Some(BrowseKind::Album));
        assert_eq!(sp_uri.playlist_id(), Some("4aawyAB9vmqN3uQ7FjRGTy"));

        assert_eq!(parse_media_url("https://example.com/music"), None);
    }
}
