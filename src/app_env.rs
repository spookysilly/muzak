#![forbid(unsafe_code)]

use std::path::Path;

pub fn is_dev_mode() -> bool {
    let muzak_env = std::env::var("MUZAK_DEV").ok();
    let legacy_env = std::env::var("YOUTUBE_RUNE_DEV").ok();
    let exe_path = std::env::current_exe().ok();
    detect_dev_mode(
        muzak_env.as_deref(),
        legacy_env.as_deref(),
        exe_path.as_deref(),
    )
}

pub fn window_title() -> &'static str {
    if is_dev_mode() {
        "Muzak Dev"
    } else {
        "Muzak"
    }
}

pub fn app_bundle_name() -> &'static str {
    if is_dev_mode() {
        "Muzak Dev.app"
    } else {
        "Muzak.app"
    }
}

pub fn ipc_socket_filename() -> &'static str {
    if is_dev_mode() {
        "control-dev.sock"
    } else {
        "control.sock"
    }
}

fn is_truthy_env(val: &str) -> bool {
    let trimmed = val.trim();
    trimmed == "1" || trimmed.eq_ignore_ascii_case("true") || trimmed.eq_ignore_ascii_case("yes")
}

fn detect_dev_mode(
    muzak_dev_env: Option<&str>,
    legacy_dev_env: Option<&str>,
    exe_path: Option<&Path>,
) -> bool {
    if muzak_dev_env.is_some_and(is_truthy_env) || legacy_dev_env.is_some_and(is_truthy_env) {
        return true;
    }

    if let Some(path) = exe_path {
        let has_dev_name = path
            .file_name()
            .and_then(|s| s.to_str())
            .is_some_and(|name| name.to_ascii_lowercase().ends_with("-dev"));
        let has_dev_stem = path
            .file_stem()
            .and_then(|s| s.to_str())
            .is_some_and(|stem| stem.to_ascii_lowercase().ends_with("-dev"));
        if has_dev_name || has_dev_stem {
            return true;
        }

        if path.components().any(|c| {
            let component = c.as_os_str().to_string_lossy();
            component.eq_ignore_ascii_case("Muzak Dev.app")
                || component.eq_ignore_ascii_case("YT Music Dev.app")
        }) {
            return true;
        }
    }

    false
}

#[cfg(test)]
mod tests {
    use super::detect_dev_mode;
    use std::path::Path;

    #[test]
    fn env_var_truthy_values_enable_dev_mode() {
        let prod_path = Path::new("/Applications/Muzak.app/Contents/MacOS/muzak");
        for val in ["1", " 1 ", "true", "TRUE", "True", " true\n", "yes", "YES", " Yes "] {
            assert!(
                detect_dev_mode(Some(val), None, Some(prod_path)),
                "expected MUZAK_DEV={val:?} to enable dev mode"
            );
            assert!(
                detect_dev_mode(None, Some(val), Some(prod_path)),
                "expected YOUTUBE_RUNE_DEV={val:?} to enable dev mode"
            );
            assert!(
                detect_dev_mode(Some("0"), Some(val), Some(prod_path)),
                "expected YOUTUBE_RUNE_DEV={val:?} with MUZAK_DEV=0 to enable dev mode"
            );
            assert!(
                detect_dev_mode(Some(val), Some("false"), Some(prod_path)),
                "expected MUZAK_DEV={val:?} with YOUTUBE_RUNE_DEV=false to enable dev mode"
            );
        }
    }

    #[test]
    fn env_var_falsy_values_do_not_enable_dev_mode() {
        let prod_path = Path::new("/Applications/Muzak.app/Contents/MacOS/muzak");
        for val in ["", "   ", "0", "false", "FALSE", "no", "NO", "2", "dev"] {
            assert!(
                !detect_dev_mode(Some(val), None, Some(prod_path)),
                "expected MUZAK_DEV={val:?} not to enable dev mode"
            );
            assert!(
                !detect_dev_mode(None, Some(val), Some(prod_path)),
                "expected YOUTUBE_RUNE_DEV={val:?} not to enable dev mode"
            );
            assert!(
                !detect_dev_mode(Some(val), Some(val), Some(prod_path)),
                "expected both env vars={val:?} not to enable dev mode"
            );
        }
    }

    #[test]
    fn dev_exe_suffix_enables_dev_mode() {
        for raw_path in [
            "/usr/local/bin/muzak-dev",
            "/Users/alex/Applications/Muzak Dev.app/Contents/MacOS/muzak-dev",
            "/Users/alex/target/debug/muzak-DEV",
            "/tmp/muzak-dev.exe",
            "muzak-dev",
            "/usr/local/bin/youtube-rune-dev",
            "/Users/alex/target/debug/youtube-rune-DEV",
            "/tmp/youtube-rune-dev.exe",
            "youtube-rune-dev",
        ] {
            assert!(
                detect_dev_mode(None, None, Some(Path::new(raw_path))),
                "expected exe path {raw_path:?} to enable dev mode"
            );
        }
    }

    #[test]
    fn dev_bundle_path_enables_dev_mode() {
        for raw_path in [
            "/Users/alex/Applications/Muzak Dev.app/Contents/MacOS/muzak",
            "/Users/alex/Applications/muzak dev.app/Contents/MacOS/muzak",
            "/Users/alex/Applications/MUZAK DEV.APP/Contents/MacOS/youtube-rune",
            "/Users/alex/Applications/YT Music Dev.app/Contents/MacOS/youtube-rune",
            "/Users/alex/Applications/yt music dev.app/Contents/MacOS/youtube-rune",
        ] {
            let dev_bundle_exe = Path::new(raw_path);
            assert!(
                detect_dev_mode(None, None, Some(dev_bundle_exe)),
                "expected bundle path {raw_path:?} to enable dev mode"
            );
            assert!(
                detect_dev_mode(Some("0"), Some("0"), Some(dev_bundle_exe)),
                "expected bundle path {raw_path:?} to override falsy env vars"
            );
        }
    }

    #[test]
    fn prod_paths_stay_in_prod_mode() {
        for raw_path in [
            "/Applications/Muzak.app/Contents/MacOS/muzak",
            "/Users/alex/Applications/Muzak.app/Contents/MacOS/muzak",
            "/Users/alex/Applications/Muzak Dev.app.backup/Contents/MacOS/muzak",
            "/Applications/YT Music.app/Contents/MacOS/youtube-rune",
            "/Users/alex/Applications/YT Music.app/Contents/MacOS/youtube-rune",
            "/Users/alex/Applications/YT Music Dev.app.backup/Contents/MacOS/youtube-rune",
            "/Users/alex/GitHub/youtube-rune/target/release/youtube-rune",
            "/Users/alex/GitHub/youtube-rune/target/debug/youtube-rune",
        ] {
            assert!(
                !detect_dev_mode(None, None, Some(Path::new(raw_path))),
                "expected prod path {raw_path:?} to stay in prod mode"
            );
        }
        assert!(!detect_dev_mode(None, None, None));
    }
}
