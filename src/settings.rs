use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

use crate::audio::eq::EqSettings;
use crate::models::{AudioQuality, MusicProvider, clamp_sync_offset_ms};
use crate::theme::{DEFAULT_THEME_ID, ThemeMode, normalize_theme_id};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum YouTubePlaybackBackend {
    #[cfg_attr(target_os = "macos", default)]
    #[serde(rename = "webkit", alias = "web_kit")]
    WebKit,
    #[cfg_attr(not(target_os = "macos"), default)]
    Direct,
}

impl YouTubePlaybackBackend {
    pub const ALL: [Self; 2] = [Self::WebKit, Self::Direct];

    pub fn id(self) -> &'static str {
        match self {
            Self::WebKit => "webkit",
            Self::Direct => "direct",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::WebKit => "WebKit (Safari Engine)",
            Self::Direct => "Direct (yt-dlp)",
        }
    }

    pub fn detail_label(self) -> &'static str {
        match self {
            Self::WebKit => "Safari WebKit engine · zero yt-dlp",
            Self::Direct => "Direct yt-dlp + Rust audio pipeline",
        }
    }

    pub fn index(self) -> usize {
        match self {
            Self::WebKit => 0,
            Self::Direct => 1,
        }
    }

    pub fn from_index(idx: usize) -> Option<Self> {
        match idx {
            0 => Some(Self::WebKit),
            1 => Some(Self::Direct),
            _ => None,
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "webkit" | "safari" => Some(Self::WebKit),
            "direct" | "yt-dlp" | "ytdlp" => Some(Self::Direct),
            _ => None,
        }
    }
}

fn default_theme_id() -> String {
    DEFAULT_THEME_ID.to_string()
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AppSettings {
    #[serde(default = "default_theme_id")]
    pub theme_id: String,
    #[serde(default)]
    pub mode: ThemeMode,
    #[serde(default)]
    pub eq: EqSettings,
    #[serde(default)]
    pub active_provider: MusicProvider,
    #[serde(default)]
    pub audio_quality: AudioQuality,
    #[serde(default)]
    pub sync_offset_ms: i32,
    #[serde(default)]
    pub youtube_backend: YouTubePlaybackBackend,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            theme_id: DEFAULT_THEME_ID.to_string(),
            mode: ThemeMode::Dark,
            eq: EqSettings::default(),
            active_provider: MusicProvider::YouTubeMusic,
            audio_quality: AudioQuality::Best,
            sync_offset_ms: 0,
            youtube_backend: YouTubePlaybackBackend::default(),
        }
    }
}

pub fn settings_path() -> PathBuf {
    let home = std::env::var_os("HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    home.join(".config")
        .join("youtube-rune")
        .join("settings.json")
}

pub fn load_settings() -> AppSettings {
    let path = settings_path();
    let Ok(raw) = fs::read_to_string(path) else {
        return AppSettings::default();
    };
    let Ok(mut settings) = serde_json::from_str::<AppSettings>(&raw) else {
        return AppSettings::default();
    };
    settings.theme_id = normalize_theme_id(&settings.theme_id).to_string();
    settings.eq = settings.eq.normalized();
    settings.sync_offset_ms = clamp_sync_offset_ms(settings.sync_offset_ms);
    settings
}

pub fn save_settings(settings: &AppSettings) -> Result<(), String> {
    let path = settings_path();
    if let Some(parent) = path.parent() {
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

    let normalized = AppSettings {
        theme_id: normalize_theme_id(&settings.theme_id).to_string(),
        mode: settings.mode,
        eq: settings.eq.normalized(),
        active_provider: settings.active_provider,
        audio_quality: settings.audio_quality,
        sync_offset_ms: clamp_sync_offset_ms(settings.sync_offset_ms),
        youtube_backend: settings.youtube_backend,
    };
    let json = serde_json::to_string_pretty(&normalized)
        .map_err(|err| format!("Failed to serialize settings: {err}"))?;

    static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);
    let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp_path = path.with_extension(format!("tmp.{}.{seq}", std::process::id()));

    #[cfg(unix)]
    {
        use std::io::Write as _;
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp_path)
            .map_err(|err| format!("Failed to open {}: {err}", tmp_path.display()))?;
        file.set_permissions(fs::Permissions::from_mode(0o600))
            .map_err(|err| {
                let _ = fs::remove_file(&tmp_path);
                format!(
                    "Failed to set permissions on {}: {err}",
                    tmp_path.display()
                )
            })?;
        if let Err(err) = file
            .write_all(json.as_bytes())
            .and_then(|()| file.sync_all())
        {
            let _ = fs::remove_file(&tmp_path);
            return Err(format!("Failed to write {}: {err}", tmp_path.display()));
        }
    }

    #[cfg(not(unix))]
    {
        use std::io::Write as _;

        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)
            .map_err(|err| format!("Failed to open {}: {err}", tmp_path.display()))?;
        if let Err(err) = file
            .write_all(json.as_bytes())
            .and_then(|()| file.sync_all())
        {
            let _ = fs::remove_file(&tmp_path);
            return Err(format!("Failed to write {}: {err}", tmp_path.display()));
        }
    }

    if let Err(err) = fs::rename(&tmp_path, &path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!("Failed to commit {}: {err}", path.display()));
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::eq::EqPreset;

    #[test]
    fn settings_json_backward_compat_and_eq_round_trip() {
        let legacy_json = r#"{"theme_id":"catppuccin","mode":"light"}"#;
        let legacy: AppSettings =
            serde_json::from_str(legacy_json).expect("legacy settings.json should deserialize");
        assert_eq!(legacy.theme_id, "catppuccin");
        assert_eq!(legacy.mode, ThemeMode::Light);
        assert_eq!(legacy.eq, EqSettings::default());
        assert_eq!(legacy.active_provider, MusicProvider::YouTubeMusic);
        assert_eq!(legacy.audio_quality, AudioQuality::Best);
        assert_eq!(legacy.youtube_backend, YouTubePlaybackBackend::default());

        let mut eq = EqSettings::default();
        eq.apply_preset(EqPreset::Electronic);
        eq.preamp_db = -1.5;
        let original = AppSettings {
            theme_id: "tokyonight".to_string(),
            mode: ThemeMode::Dark,
            eq: eq.normalized(),
            active_provider: MusicProvider::Spotify,
            audio_quality: AudioQuality::High,
            sync_offset_ms: 75,
            youtube_backend: YouTubePlaybackBackend::Direct,
        };

        let serialized =
            serde_json::to_string_pretty(&original).expect("settings with eq should serialize");
        assert!(serialized.contains("\"active_provider\": \"spotify\""));
        assert!(serialized.contains("\"audio_quality\": \"high\""));
        assert!(serialized.contains("\"youtube_backend\": \"direct\""));
        let round_tripped: AppSettings = serde_json::from_str(&serialized)
            .expect("settings with eq should deserialize");
        assert_eq!(round_tripped, original);
    }

    #[test]
    fn youtube_backend_serde_defaults_and_explicit_values() {
        let legacy: AppSettings =
            serde_json::from_str(r#"{"theme_id":"tokyonight"}"#).expect("legacy settings");
        #[cfg(target_os = "macos")]
        assert_eq!(legacy.youtube_backend, YouTubePlaybackBackend::WebKit);
        #[cfg(not(target_os = "macos"))]
        assert_eq!(legacy.youtube_backend, YouTubePlaybackBackend::Direct);

        let webkit_settings = AppSettings {
            youtube_backend: YouTubePlaybackBackend::WebKit,
            ..AppSettings::default()
        };
        let webkit_json =
            serde_json::to_string(&webkit_settings).expect("webkit settings should serialize");
        assert!(webkit_json.contains("\"youtube_backend\":\"webkit\""));
        let webkit_decoded: AppSettings =
            serde_json::from_str(&webkit_json).expect("webkit settings should deserialize");
        assert_eq!(webkit_decoded.youtube_backend, YouTubePlaybackBackend::WebKit);

        let direct_settings = AppSettings {
            youtube_backend: YouTubePlaybackBackend::Direct,
            ..AppSettings::default()
        };
        let direct_json =
            serde_json::to_string(&direct_settings).expect("direct settings should serialize");
        assert!(direct_json.contains("\"youtube_backend\":\"direct\""));
        let direct_decoded: AppSettings =
            serde_json::from_str(&direct_json).expect("direct settings should deserialize");
        assert_eq!(direct_decoded.youtube_backend, YouTubePlaybackBackend::Direct);
    }

    #[test]
    fn youtube_backend_parse_id_index_round_trip() {
        assert_eq!(YouTubePlaybackBackend::ALL.len(), 2);
        for (expected_idx, backend) in YouTubePlaybackBackend::ALL.into_iter().enumerate() {
            assert_eq!(backend.index(), expected_idx);
            assert_eq!(YouTubePlaybackBackend::from_index(expected_idx), Some(backend));
            assert_eq!(YouTubePlaybackBackend::parse(backend.id()), Some(backend));
        }
        assert_eq!(YouTubePlaybackBackend::from_index(2), None);

        assert_eq!(
            YouTubePlaybackBackend::parse("  WebKit "),
            Some(YouTubePlaybackBackend::WebKit)
        );
        assert_eq!(
            YouTubePlaybackBackend::parse("SAFARI"),
            Some(YouTubePlaybackBackend::WebKit)
        );
        assert_eq!(
            YouTubePlaybackBackend::parse(" direct "),
            Some(YouTubePlaybackBackend::Direct)
        );
        assert_eq!(
            YouTubePlaybackBackend::parse("YT-DLP"),
            Some(YouTubePlaybackBackend::Direct)
        );
        assert_eq!(
            YouTubePlaybackBackend::parse("ytdlp"),
            Some(YouTubePlaybackBackend::Direct)
        );
        assert_eq!(YouTubePlaybackBackend::parse("chromium"), None);
        assert_eq!(YouTubePlaybackBackend::parse(""), None);
    }
}
