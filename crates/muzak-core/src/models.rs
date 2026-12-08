use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MusicProvider {
    #[default]
    #[serde(rename = "youtube_music", alias = "you_tube_music")]
    YouTubeMusic,
    Spotify,
}

#[allow(dead_code)]
impl MusicProvider {
    pub fn id(self) -> &'static str {
        match self {
            Self::YouTubeMusic => "youtube_music",
            Self::Spotify => "spotify",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::YouTubeMusic => "YouTube Music",
            Self::Spotify => "Spotify",
        }
    }

    pub fn short_label(self) -> &'static str {
        match self {
            Self::YouTubeMusic => "YT Music",
            Self::Spotify => "Spotify",
        }
    }

    pub fn index(self) -> usize {
        match self {
            Self::YouTubeMusic => 0,
            Self::Spotify => 1,
        }
    }

    pub fn from_index(idx: usize) -> Self {
        match idx {
            1 => Self::Spotify,
            _ => Self::YouTubeMusic,
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "youtube_music" | "youtube" | "ytm" | "yt_music" | "yt" => Some(Self::YouTubeMusic),
            "spotify" | "sp" => Some(Self::Spotify),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AudioQuality {
    #[default]
    Best,
    High,
    Standard,
}

impl AudioQuality {
    pub const ALL: [Self; 3] = [Self::Best, Self::High, Self::Standard];

    pub fn id(self) -> &'static str {
        match self {
            Self::Best => "best",
            Self::High => "high",
            Self::Standard => "standard",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Best => "Best",
            Self::High => "High",
            Self::Standard => "Standard",
        }
    }

    pub fn detail_label(self) -> &'static str {
        match self {
            Self::Best => "Up to 256k Opus · 320k Spotify",
            Self::High => "Up to 256k AAC · 160k Spotify",
            Self::Standard => "128k AAC · 96k Spotify",
        }
    }

    pub fn cache_tier(self) -> &'static str {
        match self {
            Self::Best => "best",
            Self::High => "high",
            Self::Standard => "std",
        }
    }

    pub fn ytdlp_format(self) -> &'static str {
        match self {
            Self::Best => "774/141/251/140/bestaudio",
            Self::High => "141/251/140/bestaudio",
            Self::Standard => "140/bestaudio[ext=m4a]/bestaudio",
        }
    }

    pub fn index(self) -> usize {
        match self {
            Self::Best => 0,
            Self::High => 1,
            Self::Standard => 2,
        }
    }

    pub fn from_index(idx: usize) -> Option<Self> {
        match idx {
            0 => Some(Self::Best),
            1 => Some(Self::High),
            2 => Some(Self::Standard),
            _ => None,
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "best" => Some(Self::Best),
            "high" => Some(Self::High),
            "standard" | "std" => Some(Self::Standard),
            _ => None,
        }
    }
}

pub fn format_codec_label(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("unknown")
        || trimmed.eq_ignore_ascii_case("none")
    {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.contains("opus") {
        Some("Opus".to_string())
    } else if lower.contains("mp3") || lower.contains("mp4a.6b") {
        Some("MP3".to_string())
    } else if lower.contains("aac") || lower.starts_with("mp4a") {
        Some("AAC".to_string())
    } else if lower.contains("vorbis") {
        Some("Vorbis".to_string())
    } else if lower.contains("flac") {
        Some("FLAC".to_string())
    } else if lower.contains("alac") {
        Some("ALAC".to_string())
    } else if lower.contains("pcm") {
        Some("PCM".to_string())
    } else {
        Some(trimmed.to_string())
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlaylistPrivacy {
    #[default]
    Private,
    Unlisted,
    Public,
}

impl PlaylistPrivacy {
    pub const ALL: [Self; 3] = [Self::Private, Self::Unlisted, Self::Public];

    pub fn id(self) -> &'static str {
        match self {
            Self::Private => "private",
            Self::Unlisted => "unlisted",
            Self::Public => "public",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Private => "Private",
            Self::Unlisted => "Unlisted",
            Self::Public => "Public",
        }
    }

    pub fn innertube_status(self) -> &'static str {
        match self {
            Self::Private => "PRIVATE",
            Self::Unlisted => "UNLISTED",
            Self::Public => "PUBLIC",
        }
    }

    pub fn is_spotify_public(self) -> bool {
        matches!(self, Self::Public)
    }

    pub fn index(self) -> usize {
        match self {
            Self::Private => 0,
            Self::Unlisted => 1,
            Self::Public => 2,
        }
    }

    pub fn from_index(idx: usize) -> Option<Self> {
        Self::ALL.get(idx).copied()
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "private" => Some(Self::Private),
            "unlisted" => Some(Self::Unlisted),
            "public" => Some(Self::Public),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Track {
    #[serde(default)]
    pub provider: MusicProvider,
    pub video_id: String,
    pub title: String,
    pub artist: String,
    #[serde(default)]
    pub artist_browse_id: Option<String>,
    pub album: Option<String>,
    #[serde(default)]
    pub album_browse_id: Option<String>,
    pub duration_text: Option<String>,
    pub duration_secs: Option<f64>,
    pub thumbnail_url: Option<String>,
    pub playlist_id: Option<String>,
    #[serde(default)]
    pub set_video_id: Option<String>,
    pub is_liked: bool,
}

impl Track {
    pub fn display_duration(&self) -> String {
        if let Some(ref text) = self.duration_text
            && !text.is_empty()
        {
            return text.clone();
        }
        if let Some(secs) = self.duration_secs {
            return format_seconds(secs);
        }
        "--:--".to_string()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrowseSummary {
    #[serde(default)]
    pub provider: MusicProvider,
    pub browse_id: String,
    pub title: String,
    pub subtitle: String,
    pub kind: BrowseKind,
    pub thumbnail_url: Option<String>,
    pub playlist_id: Option<String>,
    #[serde(default)]
    pub artist_browse_id: Option<String>,
    #[serde(default)]
    pub artist_name: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum BrowseKind {
    Album,
    Artist,
    Playlist,
}

impl BrowseKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Album => "Album",
            Self::Artist => "Artist",
            Self::Playlist => "Playlist",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum ShelfItem {
    Track(Track),
    Browse(BrowseSummary),
}

impl ShelfItem {
    pub fn title(&self) -> &str {
        match self {
            Self::Track(t) => &t.title,
            Self::Browse(b) => &b.title,
        }
    }

    pub fn subtitle(&self) -> &str {
        match self {
            Self::Track(t) => &t.artist,
            Self::Browse(b) => &b.subtitle,
        }
    }

    pub fn thumbnail_url(&self) -> Option<&str> {
        match self {
            Self::Track(t) => t.thumbnail_url.as_deref(),
            Self::Browse(b) => b.thumbnail_url.as_deref(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ShelfLayout {
    TrackList,
    CardGrid,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HomeShelf {
    pub title: String,
    pub layout: ShelfLayout,
    pub items: Vec<ShelfItem>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum SearchFilter {
    #[default]
    All,
    Songs,
    Albums,
    Artists,
    Playlists,
}

impl SearchFilter {
    pub const ALL: [Self; 5] = [
        Self::All,
        Self::Songs,
        Self::Albums,
        Self::Artists,
        Self::Playlists,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::All => "All",
            Self::Songs => "Songs",
            Self::Albums => "Albums",
            Self::Artists => "Artists",
            Self::Playlists => "Playlists",
        }
    }

    pub fn innertube_params(self) -> Option<&'static str> {
        match self {
            Self::All => None,
            Self::Songs => Some("EgWKAQIIAWoKEAMQBBAJEAoQBQ%3D%3D"),
            Self::Albums => Some("EgWKAQIYAWoKEAMQBBAJEAoQBQ%3D%3D"),
            Self::Artists => Some("EgWKAQIgAWoKEAMQBBAJEAoQBQ%3D%3D"),
            Self::Playlists => Some("EgeKAQQoAEABagoQAxAEEAkQChAF"),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct SearchResults {
    pub query: String,
    pub filter: SearchFilter,
    pub top_result: Option<ShelfItem>,
    pub songs: Vec<Track>,
    pub albums: Vec<BrowseSummary>,
    pub artists: Vec<BrowseSummary>,
    pub playlists: Vec<BrowseSummary>,
}

impl SearchResults {
    pub fn is_empty(&self) -> bool {
        self.top_result.is_none()
            && self.songs.is_empty()
            && self.albums.is_empty()
            && self.artists.is_empty()
            && self.playlists.is_empty()
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CollectionDetail {
    pub provider: MusicProvider,
    pub browse_id: String,
    pub title: String,
    pub subtitle: String,
    pub kind: BrowseKind,
    pub thumbnail_url: Option<String>,
    #[serde(default)]
    pub artist_browse_id: Option<String>,
    #[serde(default)]
    pub artist_name: Option<String>,
    pub tracks: Vec<Track>,
    #[serde(default)]
    pub albums: Vec<BrowseSummary>,
    #[serde(default)]
    pub more_tracks_browse_id: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct LibraryData {
    pub liked_songs: Vec<Track>,
    pub playlists: Vec<BrowseSummary>,
    pub albums: Vec<BrowseSummary>,
    pub artists: Vec<BrowseSummary>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HistorySection {
    pub title: String,
    pub tracks: Vec<Track>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum NavTab {
    #[default]
    Home,
    Search,
    LikedSongs,
    Playlists,
    Albums,
    Artists,
    History,
    Queue,
    Collection,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthCredentials {
    pub cookie: String,
    pub account_label: Option<String>,
    #[serde(default)]
    pub auth_user: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PlaybackStatus {
    #[default]
    Stopped,
    Buffering,
    Playing,
    Paused,
    Ended,
    Error,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct PlaybackSnapshot {
    pub provider: MusicProvider,
    pub track_id: Option<String>,
    pub status: PlaybackStatus,
    pub position_secs: f64,
    pub duration_secs: f64,
    pub volume: f32,
    pub is_muted: bool,
    pub error: Option<String>,
    pub codec: Option<String>,
    pub bitrate_kbps: Option<u32>,
}

pub fn format_seconds(secs: f64) -> String {
    if !secs.is_finite() || secs < 0.0 {
        return "0:00".to_string();
    }
    let total = secs.floor() as u64;
    let hours = total / 3600;
    let minutes = (total % 3600) / 60;
    let seconds = total % 60;
    if hours > 0 {
        format!("{hours}:{minutes:02}:{seconds:02}")
    } else {
        format!("{minutes}:{seconds:02}")
    }
}

pub fn parse_duration_secs(text: &str) -> Option<f64> {
    let trimmed = text.trim();
    if trimmed.is_empty() || !trimmed.contains(':') {
        return None;
    }
    let parts: Vec<u64> = trimmed
        .split(':')
        .map(|part| part.trim().parse::<u64>().ok())
        .collect::<Option<Vec<_>>>()?;
    let total_secs = match parts.as_slice() {
        [m, s] if *s < 60 => m.checked_mul(60)?.checked_add(*s)?,
        [h, m, s] if *m < 60 && *s < 60 => h
            .checked_mul(3600)?
            .checked_add(m.checked_mul(60)?)?
            .checked_add(*s)?,
        _ => return None,
    };
    Some(total_secs as f64)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ShareTarget {
    Track {
        provider: MusicProvider,
        video_id: String,
        title: String,
    },
    Browse {
        provider: MusicProvider,
        browse_id: String,
        playlist_id: Option<String>,
        kind: BrowseKind,
        title: String,
    },
}

impl ShareTarget {
    pub fn from_track(track: &Track) -> Self {
        Self::Track {
            provider: track.provider,
            video_id: track.video_id.clone(),
            title: track.title.clone(),
        }
    }

    pub fn from_browse(browse: &BrowseSummary) -> Self {
        Self::Browse {
            provider: browse.provider,
            browse_id: browse.browse_id.clone(),
            playlist_id: browse.playlist_id.clone(),
            kind: browse.kind,
            title: browse.title.clone(),
        }
    }

    #[allow(dead_code)]
    pub fn from_shelf_item(item: &ShelfItem) -> Self {
        match item {
            ShelfItem::Track(track) => Self::from_track(track),
            ShelfItem::Browse(browse) => Self::from_browse(browse),
        }
    }

    #[allow(dead_code)]
    pub fn provider(&self) -> MusicProvider {
        match self {
            Self::Track { provider, .. } | Self::Browse { provider, .. } => *provider,
        }
    }

    pub fn title(&self) -> &str {
        match self {
            Self::Track { title, .. } | Self::Browse { title, .. } => title,
        }
    }

    pub fn share_url(&self) -> Option<String> {
        match self {
            Self::Track {
                provider: MusicProvider::YouTubeMusic,
                video_id,
                ..
            } => {
                let id = video_id.trim();
                (!id.is_empty()).then(|| format!("https://music.youtube.com/watch?v={id}"))
            }
            Self::Browse {
                provider: MusicProvider::YouTubeMusic,
                browse_id,
                playlist_id,
                kind,
                ..
            } => {
                let bid = browse_id.trim();
                let pid = playlist_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty());

                if *kind == BrowseKind::Artist && bid.starts_with("UC") && bid.len() > 2 {
                    Some(format!("https://music.youtube.com/channel/{bid}"))
                } else if let Some(pl) = pid {
                    Some(format!("https://music.youtube.com/playlist?list={pl}"))
                } else if let Some(pl) = bid.strip_prefix("VL") {
                    (!pl.is_empty()).then(|| format!("https://music.youtube.com/playlist?list={pl}"))
                } else if bid.starts_with("UC") {
                    (bid.len() > 2).then(|| format!("https://music.youtube.com/channel/{bid}"))
                } else if !bid.is_empty() {
                    Some(format!("https://music.youtube.com/browse/{bid}"))
                } else {
                    None
                }
            }
            Self::Track {
                provider: MusicProvider::Spotify,
                video_id,
                ..
            } => {
                let trimmed = video_id.trim();
                let id = strip_ascii_prefix(trimmed, "spotify:track:")
                    .map(str::trim)
                    .unwrap_or(trimmed);
                (!id.is_empty()).then(|| format!("https://open.spotify.com/track/{id}"))
            }
            Self::Browse {
                provider: MusicProvider::Spotify,
                browse_id,
                playlist_id,
                kind,
                ..
            } => {
                let raw = {
                    let bid = browse_id.trim();
                    if !bid.is_empty() {
                        bid
                    } else {
                        playlist_id
                            .as_deref()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())?
                    }
                };
                let id = strip_spotify_browse_prefix(raw);
                if id.is_empty() {
                    return None;
                }
                let kind_segment = match kind {
                    BrowseKind::Album => "album",
                    BrowseKind::Playlist => "playlist",
                    BrowseKind::Artist => "artist",
                };
                Some(format!("https://open.spotify.com/{kind_segment}/{id}"))
            }
        }
    }

    #[allow(dead_code)]
    pub fn youtube_music_url(&self) -> Option<String> {
        self.share_url()
    }
}

fn strip_ascii_prefix<'a>(input: &'a str, prefix: &str) -> Option<&'a str> {
    if input.len() >= prefix.len()
        && input.is_char_boundary(prefix.len())
        && input[..prefix.len()].eq_ignore_ascii_case(prefix)
    {
        Some(&input[prefix.len()..])
    } else {
        None
    }
}

fn strip_spotify_browse_prefix(raw: &str) -> &str {
    let trimmed = raw.trim();
    if let Some(rest) = strip_ascii_prefix(trimmed, "spotify:album:")
        .or_else(|| strip_ascii_prefix(trimmed, "spotify:playlist:"))
        .or_else(|| strip_ascii_prefix(trimmed, "spotify:artist:"))
    {
        return rest.trim();
    }
    if let Some(after_user) = strip_ascii_prefix(trimmed, "spotify:user:")
        && let Some((user, rest)) = after_user.split_once(':')
        && !user.is_empty()
        && let Some(id) = strip_ascii_prefix(rest, "playlist:")
    {
        return id.trim();
    }
    trimmed
}

#[derive(Clone, Debug, PartialEq)]
pub enum ContextMenuTarget {
    Track {
        track: Track,
        queue_index: Option<usize>,
        playlist_browse_id: Option<String>,
    },
    Browse(BrowseSummary),
}

impl ContextMenuTarget {
    pub fn share_target(&self) -> ShareTarget {
        match self {
            Self::Track { track, .. } => ShareTarget::from_track(track),
            Self::Browse(browse) => ShareTarget::from_browse(browse),
        }
    }

    #[allow(dead_code)]
    pub fn title(&self) -> &str {
        match self {
            Self::Track { track, .. } => &track.title,
            Self::Browse(browse) => &browse.title,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToastTone {
    Neutral,
    Success,
    Danger,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToastMessage {
    pub title: String,
    pub subtitle: Option<String>,
    pub tone: ToastTone,
}

pub const SYNC_OFFSET_MIN_MS: i32 = -500;
pub const SYNC_OFFSET_MAX_MS: i32 = 500;
pub const DEFAULT_AIRPLAY_SYNC_DELAY_MS: u32 = 1900;

pub fn clamp_sync_offset_ms(offset_ms: i32) -> i32 {
    offset_ms.clamp(SYNC_OFFSET_MIN_MS, SYNC_OFFSET_MAX_MS)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AudioOutputKind {
    BuiltIn,
    AirPods,
    Bluetooth,
    External,
    HomePod,
    AirPlay,
}

#[allow(dead_code)]
impl AudioOutputKind {
    pub fn id(self) -> &'static str {
        match self {
            Self::BuiltIn => "built_in",
            Self::AirPods => "air_pods",
            Self::Bluetooth => "bluetooth",
            Self::External => "external",
            Self::HomePod => "home_pod",
            Self::AirPlay => "air_play",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::BuiltIn => "Built-in",
            Self::AirPods => "AirPods",
            Self::Bluetooth => "Bluetooth",
            Self::External => "External",
            Self::HomePod => "HomePod",
            Self::AirPlay => "AirPlay",
        }
    }

    pub fn is_local(self) -> bool {
        matches!(
            self,
            Self::BuiltIn | Self::AirPods | Self::Bluetooth | Self::External
        )
    }

    pub fn is_airplay(self) -> bool {
        matches!(self, Self::HomePod | Self::AirPlay)
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AudioOutputDevice {
    pub id: String,
    pub name: String,
    pub kind: AudioOutputKind,
    #[serde(default)]
    pub is_active: bool,
    #[serde(default = "default_output_volume")]
    pub volume: f32,
    #[serde(default)]
    pub is_default: bool,
    #[serde(default)]
    pub is_stereo_pair: bool,
    #[serde(default)]
    pub requires_home_access: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_uid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_error: Option<String>,
}

fn default_output_volume() -> f32 {
    1.0
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct AudioOutputsSnapshot {
    #[serde(default)]
    pub devices: Vec<AudioOutputDevice>,
    #[serde(default)]
    pub sync_offset_ms: i32,
    #[serde(default)]
    pub is_discovering: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn music_provider_helpers_and_serde_defaults() {
        assert_eq!(MusicProvider::default(), MusicProvider::YouTubeMusic);
        assert_eq!(MusicProvider::YouTubeMusic.id(), "youtube_music");
        assert_eq!(MusicProvider::Spotify.id(), "spotify");
        assert_eq!(MusicProvider::YouTubeMusic.label(), "YouTube Music");
        assert_eq!(MusicProvider::Spotify.label(), "Spotify");
        assert_eq!(MusicProvider::YouTubeMusic.short_label(), "YT Music");
        assert_eq!(MusicProvider::Spotify.short_label(), "Spotify");
        assert_eq!(MusicProvider::YouTubeMusic.index(), 0);
        assert_eq!(MusicProvider::Spotify.index(), 1);
        assert_eq!(MusicProvider::from_index(0), MusicProvider::YouTubeMusic);
        assert_eq!(MusicProvider::from_index(1), MusicProvider::Spotify);
        assert_eq!(MusicProvider::from_index(99), MusicProvider::YouTubeMusic);

        assert_eq!(
            MusicProvider::parse("youtube_music"),
            Some(MusicProvider::YouTubeMusic)
        );
        assert_eq!(
            MusicProvider::parse(" YTM "),
            Some(MusicProvider::YouTubeMusic)
        );
        assert_eq!(MusicProvider::parse("yt"), Some(MusicProvider::YouTubeMusic));
        assert_eq!(
            MusicProvider::parse("Spotify"),
            Some(MusicProvider::Spotify)
        );
        assert_eq!(MusicProvider::parse("sp"), Some(MusicProvider::Spotify));
        assert_eq!(MusicProvider::parse("tidal"), None);

        let ytm_json =
            serde_json::to_string(&MusicProvider::YouTubeMusic).expect("serialize youtube_music");
        assert_eq!(ytm_json, "\"youtube_music\"");
        assert_eq!(
            serde_json::from_str::<MusicProvider>(&ytm_json).expect("deserialize youtube_music"),
            MusicProvider::YouTubeMusic
        );

        let sp_json = serde_json::to_string(&MusicProvider::Spotify).expect("serialize spotify");
        assert_eq!(sp_json, "\"spotify\"");
        assert_eq!(
            serde_json::from_str::<MusicProvider>(&sp_json).expect("deserialize spotify"),
            MusicProvider::Spotify
        );

        let legacy_track_json = r#"{
            "video_id": "dQw4w9WgXcQ",
            "title": "Song",
            "artist": "Artist",
            "album": null,
            "duration_text": "3:33",
            "duration_secs": 213.0,
            "thumbnail_url": null,
            "playlist_id": null,
            "is_liked": false
        }"#;
        let legacy_track: Track =
            serde_json::from_str(legacy_track_json).expect("legacy Track should deserialize");
        assert_eq!(legacy_track.provider, MusicProvider::YouTubeMusic);

        let spotify_track = Track {
            provider: MusicProvider::Spotify,
            ..legacy_track.clone()
        };
        let spotify_track_json =
            serde_json::to_string(&spotify_track).expect("serialize Spotify Track");
        assert!(spotify_track_json.contains("\"provider\":\"spotify\""));
        let round_tripped_track: Track =
            serde_json::from_str(&spotify_track_json).expect("deserialize Spotify Track");
        assert_eq!(round_tripped_track, spotify_track);

        let legacy_browse_json = r#"{
            "browse_id": "MPREb_123",
            "title": "Album",
            "subtitle": "Artist",
            "kind": "Album",
            "thumbnail_url": null,
            "playlist_id": null
        }"#;
        let legacy_browse: BrowseSummary = serde_json::from_str(legacy_browse_json)
            .expect("legacy BrowseSummary should deserialize");
        assert_eq!(legacy_browse.provider, MusicProvider::YouTubeMusic);

        let spotify_browse = BrowseSummary {
            provider: MusicProvider::Spotify,
            ..legacy_browse.clone()
        };
        let spotify_browse_json =
            serde_json::to_string(&spotify_browse).expect("serialize Spotify BrowseSummary");
        assert!(spotify_browse_json.contains("\"provider\":\"spotify\""));
        let round_tripped_browse: BrowseSummary =
            serde_json::from_str(&spotify_browse_json).expect("deserialize Spotify BrowseSummary");
        assert_eq!(round_tripped_browse, spotify_browse);

        assert_eq!(
            PlaybackSnapshot::default().provider,
            MusicProvider::YouTubeMusic
        );
    }

    #[test]
    fn share_target_urls_cover_tracks_and_browse_kinds() {
        let track = ShareTarget::Track {
            provider: MusicProvider::YouTubeMusic,
            video_id: " dQw4w9WgXcQ ".to_string(),
            title: "Track".to_string(),
        };
        assert_eq!(track.provider(), MusicProvider::YouTubeMusic);
        assert_eq!(
            track.share_url().as_deref(),
            Some("https://music.youtube.com/watch?v=dQw4w9WgXcQ")
        );
        assert_eq!(track.youtube_music_url(), track.share_url());

        let with_playlist_id = ShareTarget::Browse {
            provider: MusicProvider::YouTubeMusic,
            browse_id: "MPREb_album123".to_string(),
            playlist_id: Some(" OLAK5uy_abc123 ".to_string()),
            kind: BrowseKind::Album,
            title: "Album".to_string(),
        };
        assert_eq!(
            with_playlist_id.youtube_music_url().as_deref(),
            Some("https://music.youtube.com/playlist?list=OLAK5uy_abc123")
        );

        let vl_playlist = ShareTarget::Browse {
            provider: MusicProvider::YouTubeMusic,
            browse_id: "VLPL_late_night".to_string(),
            playlist_id: None,
            kind: BrowseKind::Playlist,
            title: "Playlist".to_string(),
        };
        assert_eq!(
            vl_playlist.youtube_music_url().as_deref(),
            Some("https://music.youtube.com/playlist?list=PL_late_night")
        );

        let artist = ShareTarget::Browse {
            provider: MusicProvider::YouTubeMusic,
            browse_id: "UC_daft_punk".to_string(),
            playlist_id: None,
            kind: BrowseKind::Artist,
            title: "Daft Punk".to_string(),
        };
        assert_eq!(
            artist.youtube_music_url().as_deref(),
            Some("https://music.youtube.com/channel/UC_daft_punk")
        );

        let artist_with_radio = ShareTarget::Browse {
            provider: MusicProvider::YouTubeMusic,
            browse_id: "UC_daft_punk".to_string(),
            playlist_id: Some("RDAMPL_daft_punk_radio".to_string()),
            kind: BrowseKind::Artist,
            title: "Daft Punk".to_string(),
        };
        assert_eq!(
            artist_with_radio.youtube_music_url().as_deref(),
            Some("https://music.youtube.com/channel/UC_daft_punk")
        );

        let album = ShareTarget::Browse {
            provider: MusicProvider::YouTubeMusic,
            browse_id: "MPREb_ram".to_string(),
            playlist_id: None,
            kind: BrowseKind::Album,
            title: "Random Access Memories".to_string(),
        };
        assert_eq!(
            album.youtube_music_url().as_deref(),
            Some("https://music.youtube.com/browse/MPREb_ram")
        );
    }

    #[test]
    fn share_target_spotify_urls_and_uri_stripping() {
        let track = ShareTarget::Track {
            provider: MusicProvider::Spotify,
            video_id: " 4cOdK2wGLETKBW3PvgPWqT ".to_string(),
            title: "Never Gonna Give You Up".to_string(),
        };
        assert_eq!(track.provider(), MusicProvider::Spotify);
        assert_eq!(
            track.share_url().as_deref(),
            Some("https://open.spotify.com/track/4cOdK2wGLETKBW3PvgPWqT")
        );
        assert_eq!(track.youtube_music_url(), track.share_url());

        let track_uri = ShareTarget::Track {
            provider: MusicProvider::Spotify,
            video_id: " spotify:track:4cOdK2wGLETKBW3PvgPWqT ".to_string(),
            title: "URI Track".to_string(),
        };
        assert_eq!(
            track_uri.share_url().as_deref(),
            Some("https://open.spotify.com/track/4cOdK2wGLETKBW3PvgPWqT")
        );

        let album = ShareTarget::Browse {
            provider: MusicProvider::Spotify,
            browse_id: "spotify:album:4aawyAB9vmqN3uQ7FjRGTy".to_string(),
            playlist_id: None,
            kind: BrowseKind::Album,
            title: "Album".to_string(),
        };
        assert_eq!(
            album.share_url().as_deref(),
            Some("https://open.spotify.com/album/4aawyAB9vmqN3uQ7FjRGTy")
        );

        let playlist = ShareTarget::Browse {
            provider: MusicProvider::Spotify,
            browse_id: "   ".to_string(),
            playlist_id: Some("spotify:playlist:37i9dQZF1DXcBWIGoYBM5M".to_string()),
            kind: BrowseKind::Playlist,
            title: "Today's Top Hits".to_string(),
        };
        assert_eq!(
            playlist.share_url().as_deref(),
            Some("https://open.spotify.com/playlist/37i9dQZF1DXcBWIGoYBM5M")
        );

        let user_playlist = ShareTarget::Browse {
            provider: MusicProvider::Spotify,
            browse_id: "spotify:user:alice:playlist:37i9dQZF1DXcBWIGoYBM5M".to_string(),
            playlist_id: None,
            kind: BrowseKind::Playlist,
            title: "Alice Playlist".to_string(),
        };
        assert_eq!(
            user_playlist.share_url().as_deref(),
            Some("https://open.spotify.com/playlist/37i9dQZF1DXcBWIGoYBM5M")
        );

        let artist = ShareTarget::Browse {
            provider: MusicProvider::Spotify,
            browse_id: "spotify:artist:0OdUWJ0sBjDrqHygGUXeCF".to_string(),
            playlist_id: None,
            kind: BrowseKind::Artist,
            title: "Band of Horses".to_string(),
        };
        assert_eq!(
            artist.share_url().as_deref(),
            Some("https://open.spotify.com/artist/0OdUWJ0sBjDrqHygGUXeCF")
        );

        let from_track = ShareTarget::from_track(&Track {
            provider: MusicProvider::Spotify,
            video_id: "4cOdK2wGLETKBW3PvgPWqT".to_string(),
            title: "Track".to_string(),
            artist: "Artist".to_string(),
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
        assert_eq!(from_track.provider(), MusicProvider::Spotify);
        assert_eq!(
            from_track.share_url().as_deref(),
            Some("https://open.spotify.com/track/4cOdK2wGLETKBW3PvgPWqT")
        );

        let from_browse = ShareTarget::from_browse(&BrowseSummary {
            provider: MusicProvider::Spotify,
            browse_id: "4aawyAB9vmqN3uQ7FjRGTy".to_string(),
            title: "Album".to_string(),
            subtitle: "Artist".to_string(),
            kind: BrowseKind::Album,
            thumbnail_url: None,
            playlist_id: None,
            artist_browse_id: None,
            artist_name: None,
        });
        assert_eq!(from_browse.provider(), MusicProvider::Spotify);
        assert_eq!(
            from_browse.share_url().as_deref(),
            Some("https://open.spotify.com/album/4aawyAB9vmqN3uQ7FjRGTy")
        );
    }

    #[test]
    fn share_target_urls_reject_empty_whitespace_and_bare_uc() {
        let empty_track = ShareTarget::Track {
            provider: MusicProvider::YouTubeMusic,
            video_id: "   ".to_string(),
            title: "Empty".to_string(),
        };
        assert_eq!(empty_track.youtube_music_url(), None);

        let empty_browse = ShareTarget::Browse {
            provider: MusicProvider::YouTubeMusic,
            browse_id: "  ".to_string(),
            playlist_id: Some("   ".to_string()),
            kind: BrowseKind::Album,
            title: "Empty".to_string(),
        };
        assert_eq!(empty_browse.youtube_music_url(), None);

        let bare_uc_artist = ShareTarget::Browse {
            provider: MusicProvider::YouTubeMusic,
            browse_id: "UC".to_string(),
            playlist_id: None,
            kind: BrowseKind::Artist,
            title: "Bare UC".to_string(),
        };
        assert_eq!(bare_uc_artist.youtube_music_url(), None);

        let bare_uc_browse = ShareTarget::Browse {
            provider: MusicProvider::YouTubeMusic,
            browse_id: " UC ".to_string(),
            playlist_id: None,
            kind: BrowseKind::Playlist,
            title: "Bare UC".to_string(),
        };
        assert_eq!(bare_uc_browse.youtube_music_url(), None);

        let empty_spotify_track = ShareTarget::Track {
            provider: MusicProvider::Spotify,
            video_id: "   ".to_string(),
            title: "Empty Spotify".to_string(),
        };
        assert_eq!(empty_spotify_track.share_url(), None);

        let bare_spotify_track_uri = ShareTarget::Track {
            provider: MusicProvider::Spotify,
            video_id: "spotify:track:  ".to_string(),
            title: "Bare Spotify Track URI".to_string(),
        };
        assert_eq!(bare_spotify_track_uri.share_url(), None);

        let empty_spotify_browse = ShareTarget::Browse {
            provider: MusicProvider::Spotify,
            browse_id: "  ".to_string(),
            playlist_id: Some("   ".to_string()),
            kind: BrowseKind::Playlist,
            title: "Empty Spotify Browse".to_string(),
        };
        assert_eq!(empty_spotify_browse.share_url(), None);

        let bare_spotify_playlist_uri = ShareTarget::Browse {
            provider: MusicProvider::Spotify,
            browse_id: "spotify:user:alice:playlist:  ".to_string(),
            playlist_id: None,
            kind: BrowseKind::Playlist,
            title: "Bare Spotify Playlist URI".to_string(),
        };
        assert_eq!(bare_spotify_playlist_uri.share_url(), None);
    }
}
