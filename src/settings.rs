use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

use crate::audio::eq::EqSettings;
use crate::models::{AudioQuality, MusicProvider};
use crate::theme::{DEFAULT_THEME_ID, ThemeMode, normalize_theme_id};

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
    // Removed settings that older files may still contain are ignored on
    // load (serde skips unknown keys) and dropped on the next save:
    // - `youtube_backend` ("webkit", "direct", "yt-dlp", ...): YouTube always
    //   plays through WebKit now.
    // - `sync_offset_ms`: Muzak no longer sends audio to AirPlay itself.
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            theme_id: DEFAULT_THEME_ID.to_string(),
            mode: ThemeMode::Dark,
            eq: EqSettings::default(),
            active_provider: MusicProvider::YouTubeMusic,
            audio_quality: AudioQuality::Best,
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

        let mut eq = EqSettings::default();
        eq.apply_preset(EqPreset::Electronic);
        eq.preamp_db = -1.5;
        let original = AppSettings {
            theme_id: "tokyonight".to_string(),
            mode: ThemeMode::Dark,
            eq: eq.normalized(),
            active_provider: MusicProvider::Spotify,
            audio_quality: AudioQuality::High,
        };

        let serialized =
            serde_json::to_string_pretty(&original).expect("settings with eq should serialize");
        assert!(serialized.contains("\"active_provider\": \"spotify\""));
        assert!(serialized.contains("\"audio_quality\": \"high\""));
        assert!(!serialized.contains("youtube_backend"));
        assert!(!serialized.contains("sync_offset_ms"));
        let round_tripped: AppSettings = serde_json::from_str(&serialized)
            .expect("settings with eq should deserialize");
        assert_eq!(round_tripped, original);
    }

    #[test]
    fn settings_with_removed_fields_still_load() {
        // Every playback-backend value older builds wrote or accepted, in the
        // casings seen, plus the AirPlay sync offset. None may fail the load
        // (which would silently reset theme/EQ/quality to defaults).
        for legacy_backend in [
            "webkit", "web_kit", "WebKit", "safari", "direct", "Direct", "DIRECT", "yt-dlp",
            "YT-DLP", "ytdlp", "",
        ] {
            let raw = format!(
                r#"{{"theme_id":"catppuccin","mode":"light","audio_quality":"high","active_provider":"spotify","sync_offset_ms":-120,"youtube_backend":"{legacy_backend}"}}"#
            );
            let loaded: AppSettings = serde_json::from_str(&raw)
                .unwrap_or_else(|e| panic!("{legacy_backend:?} must still load: {e}"));
            assert_eq!(loaded.theme_id, "catppuccin");
            assert_eq!(loaded.mode, ThemeMode::Light);
            assert_eq!(loaded.audio_quality, AudioQuality::High);
            assert_eq!(loaded.active_provider, MusicProvider::Spotify);
            let saved = serde_json::to_string(&loaded).expect("serialize");
            assert!(!saved.contains("youtube_backend"), "{saved}");
            assert!(!saved.contains("sync_offset_ms"), "{saved}");
        }

        // Odd value types in the removed keys must not reset the rest either.
        let loaded: AppSettings = serde_json::from_str(
            r#"{"theme_id":"catppuccin","youtube_backend":7,"sync_offset_ms":"loud"}"#,
        )
        .expect("non-string legacy values must still load");
        assert_eq!(loaded.theme_id, "catppuccin");
    }
}
