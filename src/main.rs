#![deny(unsafe_code)]

mod app_env;
mod artwork;
mod audio;
mod clipboard_offer;
mod ipc;
mod mcp;
mod models;
mod now_playing;
mod session_signals;
mod settings;
mod state;
mod theme;
mod ui;

pub use muzak_core::auth;
pub use muzak_core::history;
pub use muzak_core::innertube;
pub use muzak_core::spotify;

use std::process::ExitCode;

use rune::{App, AppSpec, Key, KeyEvent, MediaKey, Titlebar, Tx, WindowOptions};

use crate::innertube::InnerTubeClient;
use crate::models::{BrowseKind, NavTab, PlaylistPrivacy, SearchFilter, ShelfItem};
use crate::state::AppState;
use crate::theme::ThemeMode;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a == "--mcp") {
        return mcp::run_stdio_server();
    }
    if let Some(code) = maybe_run_smoke_cli(&args) {
        return code;
    }

    let (theme_override, mode_override, rune_args) = parse_cli_theme_overrides(&args);
    let parsed_rune_args = rune::tooling::Args::parse_from(rune_args.clone());
    let is_interactive_gui = !parsed_rune_args.headless() && parsed_rune_args.scene.is_none();

    let saved_settings = settings::load_settings();
    let initial_scheme = mode_override.unwrap_or(saved_settings.mode).color_scheme();
    state::set_cli_theme_overrides(theme_override, mode_override);
    state::set_cli_in_memory_signals(!is_interactive_gui);
    state::set_cli_allow_webkit(is_interactive_gui);

    rune::prewarm_gpu();

    let spec = AppSpec::<AppState> {
        fonts: rune_theme_opencode::FONTS,
        families: rune_theme_opencode::FAMILIES,
        setup: Some(|s, waker| s.setup(waker)),
        poll: Some(|s, _, tx| s.poll(tx)),
        scenes: &[
            ("home", |s| s.load_demo_home()),
            ("accounts", |s| s.open_accounts_modal_demo()),
            ("unified-home", |s| s.load_demo_unified_home()),
            ("spotify-home", |s| s.load_demo_spotify_home()),
            ("search", |s| s.load_demo_search()),
            ("queue", |s| {
                s.load_demo_home();
                s.select_tab(NavTab::Queue);
            }),
            ("library", |s| {
                s.load_demo_home();
                s.select_tab(NavTab::LikedSongs);
            }),
            ("library-sidebar-hidden", |s| {
                s.load_demo_home();
                s.select_tab(NavTab::LikedSongs);
                s.sidebar_hidden = true;
            }),
            ("home-sidebar-hidden", |s| {
                s.load_demo_home();
                s.sidebar_hidden = true;
            }),
            ("history", |s| s.load_demo_history()),
            ("artist", |s| s.load_demo_artist()),
            ("theme-picker", |s| {
                s.load_demo_home();
                s.open_theme_picker_demo();
            }),
            ("theme-catppuccin", |s| {
                s.load_demo_home();
                s.apply_demo_theme("catppuccin", ThemeMode::Dark);
            }),
            ("theme-tokyonight", |s| {
                s.load_demo_home();
                s.apply_demo_theme("tokyonight", ThemeMode::Dark);
            }),
            ("theme-light", |s| {
                s.load_demo_home();
                s.apply_demo_theme("catppuccin", ThemeMode::Light);
            }),
            ("context-menu", |s| s.open_context_menu_demo()),
            ("eq-panel", |s| s.open_eq_panel_demo()),
            ("speaker-picker", |s| s.open_speaker_picker_demo()),
            ("clipboard-offer", |s| s.open_clipboard_offer_demo()),
            ("create-playlist", |s| s.open_create_playlist_modal_demo()),
            ("add-to-playlist", |s| s.open_add_to_playlist_modal_demo()),
        ],
        ..AppSpec::new(app_env::window_title(), (1240.0, 800.0), AppState::new, ui::view)
    };

    let mut app = App::new(spec).args(rune_args);
    let handle = app.handle();
    let _ipc_guard = if is_interactive_gui {
        ipc::start_server(handle.clone())
    } else {
        None
    };
    let now_playing_ctrl = if is_interactive_gui {
        now_playing::NowPlayingController::start(handle.clone())
    } else {
        None
    };
    let has_native_now_playing = now_playing_ctrl.is_some();
    let pending_now_playing = std::sync::Mutex::new(now_playing_ctrl);

    app = app
        .color_scheme(initial_scheme)
        .titlebar(Titlebar::new(44.0).traffic_lights(16.0, 16.0))
        .window_options(WindowOptions {
            min_size: Some((300.0, 124.0)),
            ..Default::default()
        });
    if is_interactive_gui && (!cfg!(target_os = "macos") || !has_native_now_playing) {
        app = app.media_keys();
    }
    app.on_focus(|s: &mut AppState, focused, tx| {
        s.window_focused = focused;
        if focused {
            s.check_clipboard_on_hover_or_focus(tx);
        } else {
            s.set_hovered_track_row(None);
            if s.clear_inline_nav_hover_with_tx(tx) {
                tx.instant();
            }
        }
    })
    .on_key_capture(on_key_capture)
    .on_ready(move |_| {
        let now_playing_ctrl = pending_now_playing
            .lock()
            .ok()
            .and_then(|mut guard| guard.take());
        handle.update(move |s, tx| {
            tx.instant();
            tx.set_color_scheme(s.theme_mode.color_scheme());
            if is_interactive_gui {
                if let Some(ctrl) = now_playing_ctrl {
                    s.attach_now_playing(ctrl);
                }
                s.enable_audio_route_monitor();
            }
            s.on_ready_load();
        });
    })
    .on_quit(|s, _| {
        s.cancel_spotify_sign_in();
        s.clear_now_playing();
        s.audio.shutdown();
        ipc::cleanup_socket();
    })
    .run();

    ExitCode::SUCCESS
}

fn on_key_capture(s: &mut AppState, ev: &KeyEvent, tx: &mut Tx) -> bool {
    // Hardware media keys work regardless of text focus.
    if let Key::Media(media) = ev.key {
        match media {
            MediaKey::PlayPause => {
                tx.instant();
                s.toggle_play_pause();
            }
            MediaKey::Play => {
                tx.instant();
                s.play();
            }
            MediaKey::Pause => {
                tx.instant();
                s.pause();
            }
            MediaKey::Stop => {
                tx.instant();
                s.stop();
            }
            MediaKey::Next => {
                tx.instant();
                s.next_track();
            }
            MediaKey::Previous => {
                tx.instant();
                s.prev_track();
            }
            MediaKey::FastForward => {
                tx.instant();
                s.seek_relative(10.0);
            }
            MediaKey::Rewind => {
                tx.instant();
                s.seek_relative(-10.0);
            }
            _ => return false,
        }
        return true;
    }

    let any_auth_modal = s.accounts_modal_open;
    let any_playlist_modal =
        s.create_playlist_modal.is_some() || s.add_to_playlist_modal.is_some();
    let is_playlist_submitting = s
        .create_playlist_modal
        .as_ref()
        .is_some_and(|m| m.is_submitting)
        || s.add_to_playlist_modal
            .as_ref()
            .is_some_and(|m| m.submitting_playlist_id.is_some());

    // ⇧⌘N opens the Create Playlist modal (unless an auth modal is open or signed out).
    if !tx.key_repeat()
        && ev.is_command('n')
        && ev.mods.shift
        && !ev.mods.alt
        && !any_auth_modal
        && (s.has_any_connected_provider() || s.is_demo_scene)
    {
        if s.create_playlist_modal.is_some() || is_playlist_submitting {
            return true;
        }
        tx.instant();
        s.close_context_menu();
        if s.theme_picker_open {
            s.close_theme_picker();
        }
        if s.eq_panel_open {
            s.close_eq_panel();
        }
        if s.speaker_picker_open {
            s.close_speaker_picker();
        }
        if s.clipboard_offer.is_some() {
            s.dismiss_clipboard_offer();
        }
        if s.compact_sidebar_open {
            s.close_compact_sidebar();
        }
        if s.add_to_playlist_modal.is_some() {
            s.close_add_to_playlist_modal();
        }
        s.open_create_playlist_modal(None, tx);
        return true;
    }

    // ⇧⌘C copies the hovered item's or current track's share link.
    let is_copy_link = !tx.key_repeat()
        && ev.is_command('c')
        && ev.mods.shift
        && !ev.mods.alt
        && if cfg!(target_os = "macos") {
            !ev.mods.ctrl
        } else {
            !ev.mods.logo
        };
    if is_copy_link
        && !any_auth_modal
        && !any_playlist_modal
        && !s.theme_picker_open
        && !s.eq_panel_open
        && !s.speaker_picker_open
        && s.clipboard_offer.is_none()
        && (!tx.text_focused() || s.context_menu.is_some())
        && s.copy_quick_link(tx)
    {
        return true;
    }

    // ⌘V pastes a YouTube or Spotify URL from the clipboard when no text input or modal is active.
    if !tx.key_repeat()
        && ev.is_command('v')
        && !ev.mods.shift
        && !ev.mods.alt
        && !tx.text_focused()
        && !any_auth_modal
        && !any_playlist_modal
        && !s.theme_picker_open
        && !s.eq_panel_open
        && !s.speaker_picker_open
        && s.clipboard_offer.is_none()
        && s.context_menu.is_none()
    {
        s.paste_clipboard_shortcut(tx);
        return true;
    }

    // ⌘[ navigates back in the collection / view history stack.
    if !tx.key_repeat()
        && ev.is_command('[')
        && !ev.mods.shift
        && !ev.mods.alt
        && !tx.text_focused()
        && !any_auth_modal
        && !any_playlist_modal
        && !s.theme_picker_open
        && !s.eq_panel_open
        && !s.speaker_picker_open
        && s.clipboard_offer.is_none()
        && s.context_menu.is_none()
        && s.can_navigate_back()
    {
        tx.instant();
        s.navigate_back();
        return true;
    }

    // ⌘] navigates forward in the collection / view history stack.
    if !tx.key_repeat()
        && ev.is_command(']')
        && !ev.mods.shift
        && !ev.mods.alt
        && !tx.text_focused()
        && !any_auth_modal
        && !any_playlist_modal
        && !s.theme_picker_open
        && !s.eq_panel_open
        && !s.speaker_picker_open
        && s.clipboard_offer.is_none()
        && s.context_menu.is_none()
        && s.can_navigate_forward()
    {
        tx.instant();
        s.navigate_forward();
        return true;
    }

    // ⌘E toggles the equalizer panel (unless an auth modal or submitting playlist modal is open).
    if !tx.key_repeat()
        && ev.is_command('e')
        && !ev.mods.shift
        && !ev.mods.alt
        && !any_auth_modal
        && !is_playlist_submitting
    {
        tx.instant();
        s.close_context_menu();
        if s.theme_picker_open {
            s.close_theme_picker();
            tx.blur();
        }
        if s.speaker_picker_open {
            s.close_speaker_picker();
        }
        if s.create_playlist_modal.is_some() {
            s.close_create_playlist_modal();
            tx.blur();
        }
        if s.add_to_playlist_modal.is_some() {
            s.close_add_to_playlist_modal();
            tx.blur();
        }
        if s.clipboard_offer.is_some() {
            s.dismiss_clipboard_offer();
        }
        if s.compact_sidebar_open {
            s.close_compact_sidebar();
        }
        s.toggle_eq_panel(tx);
        return true;
    }

    // ⌘, or ⌘T toggles the theme picker (also works inside Accounts unless a text input is focused).
    if (ev.is_command(',') || ev.is_command('t'))
        && (!any_auth_modal || !tx.text_focused())
        && !is_playlist_submitting
    {
        tx.instant();
        s.close_context_menu();
        if s.eq_panel_open {
            s.close_eq_panel();
        }
        if s.speaker_picker_open {
            s.close_speaker_picker();
        }
        if s.create_playlist_modal.is_some() {
            s.close_create_playlist_modal();
            tx.blur();
        }
        if s.add_to_playlist_modal.is_some() {
            s.close_add_to_playlist_modal();
            tx.blur();
        }
        if s.clipboard_offer.is_some() {
            s.dismiss_clipboard_offer();
        }
        if s.compact_sidebar_open {
            s.close_compact_sidebar();
        }
        s.toggle_theme_picker(tx);
        return true;
    }

    // ⌘\ toggles the sidebar (the drawer in the compact layout).
    if !tx.key_repeat()
        && ev.is_command('\\')
        && !ev.mods.shift
        && !ev.mods.alt
        && !any_auth_modal
        && !any_playlist_modal
        && !s.theme_picker_open
    {
        tx.instant();
        s.close_context_menu();
        s.toggle_sidebar();
        return true;
    }

    // ⌘K focuses the search bar (unless an auth modal or submitting playlist modal is open).
    if ev.is_command('k') && !any_auth_modal && !is_playlist_submitting {
        tx.instant();
        s.close_context_menu();
        if s.theme_picker_open {
            s.close_theme_picker();
        }
        if s.eq_panel_open {
            s.close_eq_panel();
        }
        if s.speaker_picker_open {
            s.close_speaker_picker();
        }
        if s.create_playlist_modal.is_some() {
            s.close_create_playlist_modal();
        }
        if s.add_to_playlist_modal.is_some() {
            s.close_add_to_playlist_modal();
        }
        if s.clipboard_offer.is_some() {
            s.dismiss_clipboard_offer();
        }
        if s.compact_sidebar_open {
            s.close_compact_sidebar();
        }
        tx.focus(ui::SEARCH_INPUT_KEY, false);
        return true;
    }

    // ⌘Enter submits the Create Playlist modal from any field.
    if s.create_playlist_modal.is_some()
        && !tx.key_repeat()
        && ev.key == Key::Enter
        && (ev.mods.cmd || (!cfg!(target_os = "macos") && ev.mods.ctrl))
        && !ev.mods.alt
        && !ev.mods.shift
    {
        tx.instant();
        s.submit_create_playlist(tx);
        return true;
    }

    // Keyboard navigation while the theme picker is open.
    if s.theme_picker_open {
        let no_mods = !ev.mods.cmd && !ev.mods.ctrl && !ev.mods.alt && !ev.mods.shift;
        match ev.key {
            Key::Escape => {
                tx.instant();
                s.close_theme_picker();
                tx.blur();
                return true;
            }
            Key::Enter if no_mods && tx.text_focused() => {
                tx.instant();
                let ids = s.filtered_theme_ids();
                if !ids.is_empty() && !ids.contains(&s.theme_id.as_str()) {
                    s.select_theme(ids[0], tx);
                }
                s.close_theme_picker();
                tx.blur();
                return true;
            }
            Key::Down if no_mods => {
                let step = if s.filtered_theme_ids().len() <= 2 { 1 } else { 2 };
                tx.instant();
                s.step_theme_selection(step, tx);
                return true;
            }
            Key::Up if no_mods => {
                let step = if s.filtered_theme_ids().len() <= 2 { -1 } else { -2 };
                tx.instant();
                s.step_theme_selection(step, tx);
                return true;
            }
            Key::Right if no_mods && tx.text_focused() && s.theme_search_input.text.is_empty() => {
                tx.instant();
                s.step_theme_selection(1, tx);
                return true;
            }
            Key::Left if no_mods && tx.text_focused() && s.theme_search_input.text.is_empty() => {
                tx.instant();
                s.step_theme_selection(-1, tx);
                return true;
            }
            _ => {}
        }
    }

    // Escape dismisses the clipboard offer prompt while focused buttons handle Return natively.
    if s.clipboard_offer.is_some() && ev.key == Key::Escape {
        tx.instant();
        s.dismiss_clipboard_offer();
        return true;
    }

    // Escape closes the equalizer panel when open.
    if s.eq_panel_open && ev.key == Key::Escape {
        tx.instant();
        s.close_eq_panel();
        return true;
    }

    // Escape closes the speaker picker when open.
    if s.speaker_picker_open && ev.key == Key::Escape {
        tx.instant();
        s.close_speaker_picker();
        return true;
    }

    // Escape closes context menu, playlist modals, auth modal, compact sidebar, blurs text input, or navigates back from a collection.
    if ev.key == Key::Escape {
        if s.context_menu.is_some() {
            tx.instant();
            s.close_context_menu();
            return true;
        }
        if let Some(ref modal) = s.create_playlist_modal {
            if !modal.is_submitting {
                tx.instant();
                s.close_create_playlist_modal();
                tx.blur();
            }
            return true;
        }
        if let Some(ref modal) = s.add_to_playlist_modal {
            if modal.submitting_playlist_id.is_none() {
                tx.instant();
                s.close_add_to_playlist_modal();
                tx.blur();
            }
            return true;
        }
        if s.accounts_modal_open {
            tx.instant();
            s.close_accounts_modal();
            tx.blur();
            return true;
        }
        if s.compact_sidebar_open {
            tx.instant();
            s.close_compact_sidebar();
            return true;
        }
        if tx.text_focused() {
            tx.instant();
            tx.blur();
            return true;
        }
        if s.active_tab == NavTab::Collection {
            tx.instant();
            s.navigate_back();
            return true;
        }
        return false;
    }

    // Do not intercept typing/navigation keys when an editor, modal, popover, or context menu is active.
    if tx.text_focused()
        || any_auth_modal
        || any_playlist_modal
        || s.theme_picker_open
        || s.eq_panel_open
        || s.speaker_picker_open
        || s.clipboard_offer.is_some()
        || s.context_menu.is_some()
    {
        return false;
    }

    match &ev.key {
        Key::Text(t) if t == "/" && !ev.mods.cmd && !ev.mods.ctrl && !ev.mods.alt => {
            tx.instant();
            tx.focus(ui::SEARCH_INPUT_KEY, false);
            true
        }
        Key::Text(t) if t == " " && !ev.mods.cmd && !ev.mods.ctrl && !ev.mods.alt => {
            tx.instant();
            s.toggle_play_pause();
            true
        }
        Key::Text(t)
            if t.eq_ignore_ascii_case("m") && !ev.mods.cmd && !ev.mods.ctrl && !ev.mods.alt =>
        {
            tx.instant();
            s.toggle_mute();
            true
        }
        Key::Left if ev.mods.cmd => {
            tx.instant();
            s.prev_track();
            true
        }
        Key::Right if ev.mods.cmd => {
            tx.instant();
            s.next_track();
            true
        }
        Key::Left if !ev.mods.ctrl && !ev.mods.alt => {
            tx.instant();
            s.seek_relative(-5.0);
            true
        }
        Key::Right if !ev.mods.ctrl && !ev.mods.alt => {
            tx.instant();
            s.seek_relative(5.0);
            true
        }
        _ => false,
    }
}

fn parse_cli_theme_overrides(
    args: &[String],
) -> (Option<String>, Option<ThemeMode>, Vec<String>) {
    let mut theme_override = None;
    let mut mode_override = None;
    let mut passthrough = Vec::with_capacity(args.len());
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--theme" => {
                if let Some(val) = args.get(i + 1) {
                    apply_theme_arg(val, &mut theme_override, &mut mode_override);
                    i += 1;
                }
            }
            "--palette" => {
                if let Some(val) = args.get(i + 1) {
                    if theme::find_theme(val).is_some() {
                        theme_override = Some(val.clone());
                    }
                    i += 1;
                }
            }
            "--light" => {
                mode_override = Some(ThemeMode::Light);
            }
            "--dark" => {
                mode_override = Some(ThemeMode::Dark);
            }
            other => {
                if let Some(val) = other.strip_prefix("--theme=") {
                    apply_theme_arg(val, &mut theme_override, &mut mode_override);
                } else if let Some(val) = other.strip_prefix("--palette=") {
                    if theme::find_theme(val).is_some() {
                        theme_override = Some(val.to_string());
                    }
                } else {
                    passthrough.push(args[i].clone());
                }
            }
        }
        i += 1;
    }
    (theme_override, mode_override, passthrough)
}

fn apply_theme_arg(
    val: &str,
    theme_override: &mut Option<String>,
    mode_override: &mut Option<ThemeMode>,
) {
    if val.eq_ignore_ascii_case("light") {
        *mode_override = Some(ThemeMode::Light);
    } else if val.eq_ignore_ascii_case("dark") {
        *mode_override = Some(ThemeMode::Dark);
    } else if val.eq_ignore_ascii_case("system") {
        *mode_override = Some(ThemeMode::System);
    } else if theme::find_theme(val).is_some() {
        *theme_override = Some(val.to_string());
    }
}

fn maybe_run_smoke_cli(args: &[String]) -> Option<ExitCode> {
    if args.iter().any(|a| a == "--list-outputs") {
        return Some(run_list_outputs_cli());
    }
    if let Some(pos) = args
        .iter()
        .position(|a| a == "--probe-airplay" || a.starts_with("--probe-airplay="))
    {
        let target = args[pos]
            .strip_prefix("--probe-airplay=")
            .or_else(|| args.get(pos + 1).map(String::as_str).filter(|s| !s.starts_with("--")));
        return Some(run_probe_airplay_cli(target));
    }
    if args.iter().any(|a| a == "--smoke-test-innertube") {
        return Some(run_innertube_smoke_test());
    }
    if args.iter().any(|a| a == "--smoke-test-playlists") {
        return Some(run_playlists_smoke_test());
    }
    if let Some(pos) = args.iter().position(|a| a == "--smoke-test-audio") {
        let video_id = args[pos + 1..]
            .iter()
            .find(|s| !s.starts_with("--"))
            .map(String::as_str)
            .unwrap_or("dQw4w9WgXcQ");
        let prewarm_first = args.iter().any(|a| a == "--prewarm");
        return Some(run_audio_smoke_test(video_id, prewarm_first));
    }
    None
}

fn run_list_outputs_cli() -> ExitCode {
    let local = audio::outputs::enumerate_local_outputs();
    let airplay = audio::outputs::discover_airplay_outputs(std::time::Duration::from_secs(4));
    let payload = serde_json::json!({
        "local": local,
        "airplay": airplay,
    });
    match serde_json::to_string_pretty(&payload) {
        Ok(json) => {
            println!("{json}");
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("Failed to serialize outputs: {err}");
            ExitCode::FAILURE
        }
    }
}

fn parse_airplay_host_port(raw: &str) -> Result<(&str, u16), String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("missing host".to_string());
    }
    if let Some(rest) = trimmed.strip_prefix('[') {
        let Some((host, tail)) = rest.split_once(']') else {
            return Err(format!("invalid bracketed host '{trimmed}'"));
        };
        if host.is_empty() {
            return Err("empty host".to_string());
        }
        if tail.is_empty() {
            return Ok((host, 7000));
        }
        let Some(port_str) = tail.strip_prefix(':') else {
            return Err(format!("invalid host:port '{trimmed}'"));
        };
        let port = port_str
            .parse::<u16>()
            .map_err(|_| format!("invalid port '{port_str}'"))?;
        return Ok((host, port));
    }
    if let Some((host, port_str)) = trimmed.rsplit_once(':')
        && !host.contains(':')
    {
        if host.is_empty() {
            return Err("empty host".to_string());
        }
        let port = port_str
            .parse::<u16>()
            .map_err(|_| format!("invalid port '{port_str}'"))?;
        return Ok((host, port));
    }
    Ok((trimmed, 7000))
}

fn run_probe_airplay_cli(target: Option<&str>) -> ExitCode {
    let Some(raw) = target else {
        let err_json = serde_json::json!({
            "error": "missing <host[:port]> argument for --probe-airplay",
        });
        if let Ok(json) = serde_json::to_string_pretty(&err_json) {
            println!("{json}");
        }
        return ExitCode::FAILURE;
    };

    let (host, port) = match parse_airplay_host_port(raw) {
        Ok(parsed) => parsed,
        Err(err) => {
            let err_json = serde_json::json!({
                "target": raw,
                "error": err,
            });
            if let Ok(json) = serde_json::to_string_pretty(&err_json) {
                println!("{json}");
            }
            return ExitCode::FAILURE;
        }
    };

    match audio::airplay_worker::probe_airplay_speaker_silent(
        host,
        port,
        std::time::Duration::from_secs(8),
    ) {
        Ok(result) => match serde_json::to_string_pretty(&result) {
            Ok(json) => {
                println!("{json}");
                ExitCode::SUCCESS
            }
            Err(err) => {
                eprintln!("Failed to serialize AirPlay probe result: {err}");
                ExitCode::FAILURE
            }
        },
        Err(err) => {
            let err_json = serde_json::json!({
                "host": host,
                "port": port,
                "error": err,
            });
            if let Ok(json) = serde_json::to_string_pretty(&err_json) {
                println!("{json}");
            }
            ExitCode::FAILURE
        }
    }
}

fn run_innertube_smoke_test() -> ExitCode {
    let client = InnerTubeClient::new(None);
    println!("Running live InnerTube smoke test...");

    let shelves = match client.fetch_home() {
        Ok(s) => s,
        Err(err) => {
            eprintln!("FAIL fetch_home: {err}");
            return ExitCode::FAILURE;
        }
    };
    println!("OK fetch_home: {} shelves", shelves.len());
    for shelf in shelves.iter().take(4) {
        println!("  - {} ({:?}, {} items)", shelf.title, shelf.layout, shelf.items.len());
    }
    if shelves.is_empty() {
        eprintln!("FAIL fetch_home returned 0 shelves");
        return ExitCode::FAILURE;
    }

    let search = match client.search("daft punk", SearchFilter::All) {
        Ok(r) => r,
        Err(err) => {
            eprintln!("FAIL search(All): {err}");
            return ExitCode::FAILURE;
        }
    };
    println!(
        "OK search('daft punk', All): top={:?}, songs={}, albums={}, artists={}, playlists={}",
        search.top_result.as_ref().map(|x| x.title()),
        search.songs.len(),
        search.albums.len(),
        search.artists.len(),
        search.playlists.len(),
    );

    let songs = match client.search("daft punk", SearchFilter::Songs) {
        Ok(r) => r,
        Err(err) => {
            eprintln!("FAIL search(Songs): {err}");
            return ExitCode::FAILURE;
        }
    };
    println!("OK search('daft punk', Songs): {} songs", songs.songs.len());
    let first_song = match songs.songs.first() {
        Some(t) => t,
        None => {
            eprintln!("FAIL search(Songs) returned 0 songs");
            return ExitCode::FAILURE;
        }
    };
    println!(
        "  first song: [{}] {} — {} ({})",
        first_song.video_id,
        first_song.title,
        first_song.artist,
        first_song.display_duration(),
    );

    let artist_id_from_songs = songs.songs.iter().find_map(|t| {
        t.artist_browse_id
            .as_deref()
            .map(str::trim)
            .filter(|id| id.starts_with("UC"))
            .map(|id| (id.to_string(), t.title.as_str(), t.artist.as_str()))
    });
    let album_id_from_songs = songs.songs.iter().find_map(|t| {
        t.album_browse_id
            .as_deref()
            .map(str::trim)
            .filter(|id| id.starts_with("MPREb_"))
            .map(|id| {
                (
                    id.to_string(),
                    t.title.as_str(),
                    t.album.as_deref().unwrap_or(""),
                )
            })
    });

    match &artist_id_from_songs {
        Some((id, title, artist)) => {
            println!("OK song artist_browse_id: {id} ({artist} on '{title}')");
        }
        None => {
            eprintln!("FAIL search(Songs) returned no song with artist_browse_id starting with 'UC'");
            return ExitCode::FAILURE;
        }
    }
    match &album_id_from_songs {
        Some((id, title, album)) => {
            println!("OK song album_browse_id: {id} ({album} on '{title}')");
        }
        None => {
            eprintln!(
                "FAIL search(Songs) returned no song with album_browse_id starting with 'MPREb_'"
            );
            return ExitCode::FAILURE;
        }
    }

    match client.fetch_up_next(&first_song.video_id, first_song.playlist_id.as_deref()) {
        Ok(queue) if !queue.is_empty() => {
            println!("OK fetch_up_next({}): {} radio tracks", first_song.video_id, queue.len());
        }
        Ok(_) => {
            eprintln!("FAIL fetch_up_next returned 0 tracks");
            return ExitCode::FAILURE;
        }
        Err(err) => {
            eprintln!("FAIL fetch_up_next: {err}");
            return ExitCode::FAILURE;
        }
    }

    let artist_browse_id = artist_id_from_songs
        .as_ref()
        .map(|(id, _, _)| id.clone())
        .or_else(|| search.artists.first().map(|a| a.browse_id.clone()));
    let Some(artist_browse_id) = artist_browse_id else {
        eprintln!("FAIL no artist browse_id available for browse_collection");
        return ExitCode::FAILURE;
    };
    match client.browse_collection(&artist_browse_id) {
        Ok(detail) => {
            println!(
                "OK browse_collection(Artist {}): '{}' ({:?}, {} tracks, {} albums, more_tracks_browse_id={:?})",
                detail.browse_id,
                detail.title,
                detail.kind,
                detail.tracks.len(),
                detail.albums.len(),
                detail.more_tracks_browse_id,
            );
            for track in detail.tracks.iter().take(3) {
                println!(
                    "  top song: [{}] {} — {}",
                    track.video_id, track.title, track.artist
                );
            }
            for album in detail.albums.iter().take(3) {
                println!(
                    "  discography: [{}] {} ({})",
                    album.browse_id, album.title, album.subtitle
                );
            }
            if detail.tracks.is_empty() || detail.albums.is_empty() {
                eprintln!(
                    "FAIL artist browse_collection({}) missing sections (tracks={}, albums={})",
                    artist_browse_id,
                    detail.tracks.len(),
                    detail.albums.len(),
                );
                return ExitCode::FAILURE;
            }
            if let Some(ref more_id) = detail.more_tracks_browse_id {
                match client.browse_collection(more_id) {
                    Ok(more_detail) => {
                        println!(
                            "OK browse_collection(Artist more_tracks {}): {} full tracks",
                            more_id,
                            more_detail.tracks.len(),
                        );
                        if more_detail.tracks.is_empty() {
                            eprintln!(
                                "FAIL artist more_tracks browse_collection({more_id}) returned 0 tracks"
                            );
                            return ExitCode::FAILURE;
                        }
                    }
                    Err(err) => {
                        eprintln!("FAIL browse_collection(Artist more_tracks {more_id}): {err}");
                        return ExitCode::FAILURE;
                    }
                }
            }
        }
        Err(err) => {
            eprintln!("FAIL browse_collection(Artist {artist_browse_id}): {err}");
            return ExitCode::FAILURE;
        }
    }

    let album_browse_id = album_id_from_songs
        .as_ref()
        .map(|(id, _, _)| id.clone())
        .or_else(|| search.albums.first().map(|a| a.browse_id.clone()));
    let Some(album_browse_id) = album_browse_id else {
        eprintln!("FAIL no album browse_id available for browse_collection");
        return ExitCode::FAILURE;
    };
    match client.browse_collection(&album_browse_id) {
        Ok(detail) => {
            println!(
                "OK browse_collection(Album {}): '{}' ({:?}, {} tracks, artist={:?}, artist_browse_id={:?})",
                detail.browse_id,
                detail.title,
                detail.kind,
                detail.tracks.len(),
                detail.artist_name,
                detail.artist_browse_id,
            );
            if detail.tracks.is_empty() {
                eprintln!("FAIL album browse_collection({album_browse_id}) returned 0 tracks");
                return ExitCode::FAILURE;
            }
            if detail
                .artist_browse_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .is_none()
            {
                eprintln!(
                    "FAIL album browse_collection({album_browse_id}) returned no artist_browse_id"
                );
                return ExitCode::FAILURE;
            }
        }
        Err(err) => {
            eprintln!("FAIL browse_collection(Album {album_browse_id}): {err}");
            return ExitCode::FAILURE;
        }
    }

    for query in ["Teebs", "Aceii"] {
        let artist_search = match client.search(query, SearchFilter::All) {
            Ok(r) => r,
            Err(err) => {
                eprintln!("FAIL search('{query}', All): {err}");
                return ExitCode::FAILURE;
            }
        };
        let first_artist = artist_search
            .artists
            .first()
            .map(|a| format!("{} ({})", a.title, a.browse_id));
        println!(
            "OK search('{query}', All): top={:?}, songs={}, artists={} (first={:?})",
            artist_search.top_result.as_ref().map(|x| x.title()),
            artist_search.songs.len(),
            artist_search.artists.len(),
            first_artist,
        );
        if let Some(ShelfItem::Browse(ref top_artist)) = artist_search.top_result
            && top_artist.kind == BrowseKind::Artist
        {
            match artist_search.artists.first() {
                Some(first) if first.browse_id == top_artist.browse_id => {}
                other => {
                    eprintln!(
                        "FAIL search('{query}', All): top_result artist '{}' ({}) is not at artists[0] (got {:?})",
                        top_artist.title,
                        top_artist.browse_id,
                        other.map(|a| (&a.title, &a.browse_id)),
                    );
                    return ExitCode::FAILURE;
                }
            }
        }
        if let Some(bad_song) = artist_search
            .songs
            .iter()
            .find(|t| t.artist.trim().is_empty())
        {
            eprintln!(
                "FAIL search('{query}', All): song [{}] '{}' has empty artist",
                bad_song.video_id, bad_song.title
            );
            return ExitCode::FAILURE;
        }
    }

    if let Some(mut creds) = auth::load_credentials() {
        println!("Testing authenticated InnerTube session...");
        if creds.auth_user.is_none() {
            match InnerTubeClient::new(Some(creds.clone())).resolve_auth_user() {
                Some(user) => {
                    println!("OK resolved X-Goog-AuthUser: {user}");
                    creds.auth_user = Some(user);
                    if let Err(err) = auth::save_credentials(&creds) {
                        eprintln!("FAIL save_credentials: {err}");
                        return ExitCode::FAILURE;
                    }
                }
                None => {
                    println!(
                        "WARN could not resolve non-empty X-Goog-AuthUser; falling back to default 0"
                    );
                }
            }
        } else {
            println!(
                "Using saved X-Goog-AuthUser: {}",
                creds.auth_user.as_deref().unwrap_or("0")
            );
        }

        let auth_client = InnerTubeClient::new(Some(creds));

        let auth_shelves = match auth_client.fetch_home() {
            Ok(s) => s,
            Err(err) => {
                eprintln!("FAIL auth fetch_home: {err}");
                return ExitCode::FAILURE;
            }
        };
        println!("OK auth fetch_home: {} shelves", auth_shelves.len());
        for shelf in auth_shelves.iter().take(4) {
            println!(
                "  - {} ({:?}, {} items)",
                shelf.title,
                shelf.layout,
                shelf.items.len()
            );
        }
        if auth_shelves.is_empty() {
            eprintln!("FAIL auth fetch_home returned 0 shelves");
            return ExitCode::FAILURE;
        }

        let library = match auth_client.fetch_library() {
            Ok(lib) => lib,
            Err(err) => {
                eprintln!("FAIL auth fetch_library: {err}");
                return ExitCode::FAILURE;
            }
        };
        println!(
            "OK auth fetch_library: {} liked songs, {} playlists, {} albums, {} artists",
            library.liked_songs.len(),
            library.playlists.len(),
            library.albums.len(),
            library.artists.len(),
        );
        for track in library.liked_songs.iter().take(3) {
            println!(
                "  liked: [{}] {} — {} ({}, thumbnail={})",
                track.video_id,
                track.title,
                track.artist,
                track.display_duration(),
                track.thumbnail_url.is_some(),
            );
        }
        for playlist in library.playlists.iter().take(5) {
            println!(
                "  playlist: [{}] {} — {}",
                playlist.browse_id, playlist.title, playlist.subtitle,
            );
        }
        if library.liked_songs.is_empty() || library.playlists.is_empty() {
            eprintln!(
                "FAIL auth fetch_library returned empty section (liked_songs={}, playlists={}, albums={}, artists={})",
                library.liked_songs.len(),
                library.playlists.len(),
                library.albums.len(),
                library.artists.len(),
            );
            return ExitCode::FAILURE;
        }

        let history = match auth_client.fetch_history() {
            Ok(sections) => sections,
            Err(err) => {
                eprintln!("FAIL auth fetch_history: {err}");
                return ExitCode::FAILURE;
            }
        };
        let total_history_tracks: usize = history.iter().map(|s| s.tracks.len()).sum();
        println!(
            "OK auth fetch_history: {} sections, {} total tracks",
            history.len(),
            total_history_tracks,
        );
        for section in &history {
            println!("  - {} ({} tracks)", section.title, section.tracks.len());
        }
        if let Some(first_section) = history.first() {
            for track in first_section.tracks.iter().take(2) {
                println!(
                    "    sample: [{}] {} — {} ({}, thumbnail={})",
                    track.video_id,
                    track.title,
                    track.artist,
                    track.display_duration(),
                    track.thumbnail_url.is_some(),
                );
            }
        }
        if history.is_empty() || total_history_tracks == 0 {
            eprintln!("FAIL auth fetch_history returned 0 tracks");
            return ExitCode::FAILURE;
        }
    } else {
        println!("Skipping authenticated smoke test (no saved credentials).");
    }

    println!("InnerTube smoke test PASSED.");
    ExitCode::SUCCESS
}

fn run_audio_smoke_test(video_id: &str, prewarm_first: bool) -> ExitCode {
    println!(
        "Running live audio stream resolution + decode smoke test for {video_id} (prewarm={prewarm_first})..."
    );
    match audio::verify_audio_decode_with_options(video_id, prewarm_first) {
        Ok(report) => {
            println!("OK audio decode verified:");
            println!("  video_id:               {}", report.video_id);
            println!("  ext / acodec:           {} / {}", report.ext, report.acodec);
            println!(
                "  format_id / bitrate:    {:?} / {:?} kbps",
                report.format_id, report.bitrate_kbps
            );
            println!("  was_cached:             {}", report.was_cached);
            println!("  used_prewarmed_head:    {}", report.used_prewarmed_head);
            println!("  stage_a_used:           {}", report.stage_a_used);
            println!("  seamless_continuation:  {}", report.seamless_continuation);
            println!("  handoff_performed:      {}", report.handoff_performed);
            println!(
                "  time_to_first_frame_ms: {} ms",
                report.time_to_first_frame_ms
            );
            println!("  total_decode_ms:        {} ms", report.total_decode_ms);
            println!("  bytes_downloaded:       {} bytes", report.bytes_downloaded);
            println!("  cache_path:             {}", report.cache_path.display());
            println!(
                "  sample_rate / channels: {} Hz / {}",
                report.sample_rate, report.channels
            );
            println!(
                "  decoded_frames / secs:  {} frames ({:.2}s)",
                report.decoded_frames, report.decoded_secs
            );
            println!("  peak_abs_sample:        {:.5}", report.peak_abs_sample);
            println!("  duration_secs:          {:?}", report.duration_secs);
            println!(
                "  seek_check:             target={:?}s actual={:?}s decoded_frames={}",
                report.seek_target_secs, report.seek_actual_secs, report.seek_decoded_frames
            );
            println!("Audio smoke test PASSED.");
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("FAIL audio decode smoke test: {err}");
            ExitCode::FAILURE
        }
    }
}

fn run_playlists_smoke_test() -> ExitCode {
    println!("Running live YouTube Music playlists smoke test...");
    let Some(creds) = auth::load_credentials() else {
        eprintln!("FAIL no saved YouTube Music credentials found.");
        return ExitCode::FAILURE;
    };
    let client = InnerTubeClient::new(Some(creds));

    let created = match client.create_playlist(
        "__muzak_smoke_test__",
        "Automated smoke test",
        PlaylistPrivacy::Private,
        &[],
    ) {
        Ok(summary) => summary,
        Err(err) => {
            eprintln!("FAIL create_playlist: {err}");
            return ExitCode::FAILURE;
        }
    };

    let browse_id = created.browse_id.clone();
    let created_id = created
        .playlist_id
        .clone()
        .filter(|id| !id.trim().is_empty())
        .unwrap_or_else(|| {
            browse_id
                .strip_prefix("VL")
                .unwrap_or(&browse_id)
                .to_string()
        });
    println!(
        "OK create_playlist: browse_id={}, playlist_id={}",
        browse_id, created_id
    );

    const TEST_VIDEO_ID: &str = "lYBUbBu4W08";

    let step_result: Result<(), String> = (|| {
        let added = client
            .add_to_playlist(&created_id, &[TEST_VIDEO_ID.to_string()])
            .map_err(|err| format!("add_to_playlist: {err}"))?;
        println!("OK add_to_playlist: added {added} track(s)");

        let mut found = None;
        let mut last_track_count = 0usize;
        for attempt in 1..=4 {
            let detail = client
                .browse_collection(&browse_id)
                .map_err(|err| format!("browse_collection({browse_id}): {err}"))?;
            last_track_count = detail.tracks.len();
            if let Some(track) = detail
                .tracks
                .into_iter()
                .find(|t| t.video_id == TEST_VIDEO_ID)
            {
                found = Some(track);
                break;
            }
            if attempt < 4 {
                std::thread::sleep(std::time::Duration::from_millis(600));
            }
        }
        let found = found.ok_or_else(|| {
            format!(
                "browse_collection({browse_id}): expected track {TEST_VIDEO_ID} not found after 4 attempts (last got {last_track_count} tracks)"
            )
        })?;
        println!(
            "OK browse_collection: found track [{}] '{}' (set_video_id extracted: {})",
            found.video_id,
            found.title,
            found.set_video_id.is_some()
        );

        let svid = found.set_video_id.clone().ok_or_else(|| {
            format!(
                "browse_collection({browse_id}): track {TEST_VIDEO_ID} missing required set_video_id"
            )
        })?;
        let removed = client
            .remove_from_playlist(&created_id, &[(TEST_VIDEO_ID.to_string(), svid)])
            .map_err(|err| format!("remove_from_playlist: {err}"))?;
        println!("OK remove_from_playlist: removed {removed} track(s)");

        Ok(())
    })();

    let delete_result = client.delete_playlist(&created_id);
    match &delete_result {
        Ok(()) => println!("OK delete_playlist: cleaned up {created_id}"),
        Err(err) => eprintln!("FAIL delete_playlist({created_id}): {err}"),
    }

    if let Err(err) = step_result {
        eprintln!("FAIL {err}");
        return ExitCode::FAILURE;
    }
    if delete_result.is_err() {
        return ExitCode::FAILURE;
    }

    println!("Playlists smoke test PASSED.");
    ExitCode::SUCCESS
}
