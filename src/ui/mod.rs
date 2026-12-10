pub mod clipboard_offer;
pub mod context_menu;
pub mod eq_panel;
pub mod player_bar;
pub mod playlist_modals;
pub mod sidebar;
pub mod speaker_picker;
pub mod theme_picker;
pub mod toast;
pub mod views;

use rune::{Anim, Cursor, Curve, Cx, Edge, El, ScrollSpec, TextStyle, Transition, col, el, icon, row, text};
use rune_kit::{
    Badge, BadgeVariant, Button, ButtonVariant, Callout, ControlSize, Dialog, Divider, IconButton,
    IconButtonVariant, Keybind, Kit, SegmentedControl, Spinner, TextArea, TextInput,
    TooltipAppearance, TooltipStyle,
};

use crate::models::{AudioQuality, MusicProvider, PlaybackStatus};
#[cfg(target_os = "macos")]
use crate::settings::YouTubePlaybackBackend;
use crate::state::AppState;
use crate::theme::{self, icons, rad, sp};

pub const SEARCH_INPUT_KEY: &str = "search-input";
pub const COOKIE_INPUT_KEY: &str = "cookie-input";

pub fn view(s: &AppState, cx: &mut Cx<AppState>) -> El {
    s.artwork.begin_render();
    let system_dark = cx.system_dark();
    let dark = s.effective_dark(system_dark);
    let k = theme::kit_for(&s.theme_id, dark);
    cx.help_look(TooltipStyle::from_kit(k, TooltipAppearance::Compact).help_look());

    let viewport = cx.window_size();
    let (vw, vh) = viewport;
    let is_mini = vh < 250.0 || (vw < 460.0 && vh < 360.0);
    let is_compact = !is_mini && vw < 720.0;

    let mut overlays = Vec::new();

    let mut app_shell = col()
        .key("app-root")
        .w_full()
        .h_full()
        .fill(k.c.bg_base)
        .hover_motion_within(Anim::INSTANT, theme::HOVER_EXIT)
        .on_hover_change(|s: &mut AppState, inside, tx| {
            tx.live_only();
            if inside {
                s.check_clipboard_on_hover_or_focus(tx);
            }
        });

    if is_mini {
        app_shell = app_shell.child(player_bar::mini_player(s, cx, k, viewport, &mut overlays));
    } else {
        let page_x = if is_compact { 16.0 } else { sp::PAGE_X };
        let sidebar_w = if is_compact { 0.0 } else { 224.0 };
        let content_w = (vw - sidebar_w - page_x * 2.0).max(0.0);

        let main_scroll = col()
            .key("main-scroll")
            .grow(1.0)
            .min_h(0.0)
            .min_w(0.0)
            .w_full()
            .scroll(ScrollSpec { stick_bottom: false })
            .scroll_edge_fade(12.0)
            .child(views::active_view(s, k, is_compact, content_w));

        let workspace = el()
            .key("main-scroll-frame")
            .grow(1.0)
            .min_h(0.0)
            .min_w(0.0)
            .h_full()
            .child(k.scroll_bar(main_scroll));

        let mut body = row()
            .key("app-body")
            .grow(1.0)
            .min_h(0.0)
            .w_full();
        if !is_compact {
            body = body.child(sidebar::sidebar(s, cx, k, false));
        }
        body = body.child(workspace);

        app_shell = app_shell
            .child(top_chrome(s, cx, k, is_compact, vw, dark, system_dark))
            .child(body)
            .child(player_bar::player_bar(s, k, viewport, &mut overlays));
    }

    if is_compact && s.compact_sidebar_open {
        compact_sidebar_drawer(s, cx, k, &mut overlays);
    }
    accounts_modal(s, k, &mut overlays);
    theme_picker::dialog(s, k, dark, &mut overlays);
    playlist_modals::create_playlist_dialog(s, k, &mut overlays);
    playlist_modals::add_to_playlist_dialog(s, k, &mut overlays);
    clipboard_offer::overlay(s, k, viewport, &mut overlays);
    context_menu::overlay(s, k, &mut overlays);
    toast::overlay(s, k, &mut overlays);

    rune_kit::root(app_shell, overlays)
}

fn compact_sidebar_drawer(s: &AppState, cx: &mut Cx<AppState>, k: &Kit, overlays: &mut Vec<El>) {
    let drawer_enter = Curve::tween(0.20, theme::STRONG_EASE_OUT);
    let drawer_exit = Curve::tween(0.15, theme::STRONG_EASE_OUT);

    overlays.push(
        el().key("compact-sidebar-scrim")
            .absolute(0.0, 0.0)
            .w_full()
            .h_full()
            .fill(k.c.scrim)
            .transition(Transition::opacity())
            .transition_motion(drawer_enter, drawer_exit)
            .a11y_hidden(),
    );

    let drawer_panel = k.elevate(
        el().key("compact-sidebar-drawer")
            .role("dialog")
            .label("Navigation")
            .w(232.0)
            .h_full()
            .fill(k.c.bg_deep)
            .transition(Transition::move_edge(Edge::Leading).fade_last(0.01))
            .transition_motion(drawer_enter, drawer_exit)
            .modal(true, |s: &mut AppState| s.close_compact_sidebar())
            .child(sidebar::sidebar(s, cx, k, true).w_full().h_full()),
        &k.elevation.overlay,
    );

    overlays.push(
        row()
            .key("compact-sidebar-layer")
            .absolute(0.0, 0.0)
            .w_full()
            .h_full()
            .items_start()
            .child(drawer_panel),
    );
}

fn top_chrome(
    s: &AppState,
    cx: &mut Cx<AppState>,
    k: &Kit,
    is_compact: bool,
    viewport_w: f32,
    dark: bool,
    system_dark: bool,
) -> El {
    let tl_left = (cx.titlebar_inset().max(cx.chrome_insets().leading) + 12.0).max(80.0);
    let has_query = !s.search_input.text.is_empty();
    let show_keybind = viewport_w >= 520.0;

    // Left zone: optional compact drawer toggle, Back/Forward, desktop Muzak mark
    let zone_gap = if is_compact { 4.0 } else { 6.0 };
    let mut left_zone = row()
        .key("chrome-left")
        .pl(tl_left)
        .center_y()
        .gap(zone_gap)
        .window_drag();
    if !is_compact {
        left_zone = left_zone.grow(1.0).min_w(0.0);
    }

    if is_compact {
        let sidebar_toggle = IconButton::new(&icons::SIDEBAR)
            .variant(IconButtonVariant::GhostMuted)
            .control_size(ControlSize::Small)
            .label("Toggle sidebar")
            .help("Toggle Sidebar")
            .pressed(s.compact_sidebar_open)
            .on_press(|s: &mut AppState| s.toggle_compact_sidebar())
            .build(k)
            .key("compact-sidebar-toggle")
            .press_scale(theme::PRESS_SCALE_CONTROL)
            .no_window_drag();
        left_zone = left_zone.child(sidebar_toggle);
    }

    let back_btn = IconButton::new(&icons::CHEVRON_LEFT)
        .variant(IconButtonVariant::GhostMuted)
        .control_size(ControlSize::Small)
        .label("Back")
        .help("Back")
        .shortcut("cmd+[")
        .disabled(!s.can_navigate_back())
        .on_press_tx(|s: &mut AppState, tx| {
            tx.instant();
            s.navigate_back();
        })
        .build(k)
        .key("chrome-nav-back")
        .press_scale(theme::PRESS_SCALE_CONTROL)
        .no_window_drag();

    let forward_btn = IconButton::new(&icons::CHEVRON_RIGHT)
        .variant(IconButtonVariant::GhostMuted)
        .control_size(ControlSize::Small)
        .label("Forward")
        .help("Forward")
        .shortcut("cmd+]")
        .disabled(!s.can_navigate_forward())
        .on_press_tx(|s: &mut AppState, tx| {
            tx.instant();
            s.navigate_forward();
        })
        .build(k)
        .key("chrome-nav-forward")
        .press_scale(theme::PRESS_SCALE_CONTROL)
        .no_window_drag();

    left_zone = left_zone
        .child(
            row()
                .key("chrome-nav-group")
                .center_y()
                .gap(2.0)
                .child(back_btn)
                .child(forward_btn),
        );

    if !is_compact {
        let brand_mark = {
            let base = el()
                .key("brand-badge")
                .size(18.0, 18.0)
                .radius(4.5)
                .clip_rounded(4.5);
            if let Some(px) = s.artwork.brand_icon_pixels() {
                base.pixels_fit(px, rune::SurfaceFit::Fill)
            } else {
                base.center()
                    .fill(k.c.layer_02)
                    .child(icon(&icons::MUSIC, 11.0).color(k.c.icon_base))
            }
        };

        let mut brand_row = row()
            .key("chrome-brand")
            .pl(2.0)
            .center_y()
            .gap(6.0)
            .window_drag()
            .child(brand_mark)
            .child(
                text("Muzak")
                    .key("brand-title")
                    .font(k.ty.ui_medium)
                    .color(k.c.text_base)
                    .single_line(),
            );

        if crate::app_env::is_dev_mode() && viewport_w >= 840.0 {
            let dev_style = TextStyle {
                family: k.ty.mono.family,
                ..TextStyle::new(9.5, 500.0).lh(12.0).tracking(0.4)
            };
            brand_row = brand_row.child(
                row()
                    .key("brand-dev-badge")
                    .center_y()
                    .gap(4.0)
                    .pl(2.0)
                    .child(
                        el().size(5.0, 5.0)
                            .radius(2.5)
                            .fill(theme::accent(k))
                            .a11y_hidden(),
                    )
                    .child(
                        text("DEV")
                            .font(dev_style)
                            .color(k.c.text_faint)
                            .single_line(),
                    ),
            );
        }

        left_zone = left_zone.child(brand_row);
    }

    // Center zone: borderless filled search bar
    let mut search_input = TextInput::new(&s.search_input)
        .plain()
        .label("Search")
        .placeholder("Search songs, albums, artists...")
        .leading_icon(&icons::SEARCH)
        .leading_icon_size(13.5)
        .height(28.0)
        .width(None)
        .caret_color(theme::accent_text(k))
        .selection_color(theme::accent_soft(k))
        .on_edit(|s: &mut AppState| &mut s.search_input)
        .on_submit(|s: &mut AppState, tx| {
            tx.instant();
            s.submit_search();
        });

    if has_query {
        search_input = search_input
            .clear_button()
            .clear_button_label("Clear search")
            .on_action(|s: &mut AppState, tx| {
                tx.instant();
                s.clear_search();
            });
    } else if show_keybind {
        search_input = search_input.trailing(Keybind::new(&["⌘", "K"]).build(k));
    }

    let search_bar = search_input
        .build(k)
        .key(SEARCH_INPUT_KEY)
        .no_window_drag();

    let search_slot = el()
        .key("search-bar-slot")
        .grow(1.0)
        .min_w(if is_compact { 60.0 } else { 160.0 })
        .max_w(if is_compact { 400.0 } else { 420.0 })
        .h(28.0)
        .radius(k.radius.md)
        .fill(if s.search_input.focused {
            k.c.layer_02
        } else {
            k.c.layer_01
        })
        .no_window_drag()
        .child(search_bar);

    let mut center_zone = row()
        .key("search-bar-drag-slot")
        .min_w(0.0)
        .h_full()
        .center()
        .window_drag();
    center_zone = if is_compact {
        center_zone.grow(1.0).clip_rounded(0.0).child(search_slot)
    } else {
        center_zone.grow(1.2).max_w(420.0).child(search_slot)
    };

    // Right zone: minimal ghost controls
    let mut right_zone = row()
        .key("chrome-right")
        .pr(12.0)
        .center_y()
        .justify_end()
        .gap(zone_gap)
        .window_drag();
    if !is_compact {
        right_zone = right_zone.grow(1.0).min_w(0.0);
    }

    if let Some(ref err) = s.playback.error {
        if viewport_w >= 580.0 {
            let err_max_w = if viewport_w < 860.0 {
                120.0
            } else if viewport_w < 1040.0 {
                180.0
            } else {
                240.0
            };
            right_zone = right_zone.child(
                el().key("header-playback-err")
                    .shrink()
                    .min_w(0.0)
                    .max_w(err_max_w)
                    .clip_rounded(k.radius.xs)
                    .no_window_drag()
                    .child(
                        Badge::new(err.clone())
                            .variant(BadgeVariant::Danger)
                            .standard()
                            .build(k),
                    ),
            );
        }
    } else if s.playback.status == PlaybackStatus::Buffering {
        right_zone = right_zone.child(
            row()
                .key("header-buffering-pill")
                .center_y()
                .px(4.0)
                .help("Buffering")
                .no_window_drag()
                .child(Spinner::new().size(13.0).color(k.c.icon_muted).build(k)),
        );
    }

    if s.has_any_connected_provider() || s.is_demo_scene {
        let display_provider = if s.has_multiple_connected_providers() || s.is_demo_scene {
            s.active_provider
        } else if s.spotify_authenticated {
            MusicProvider::Spotify
        } else {
            MusicProvider::YouTubeMusic
        };
        let is_expired = display_provider == MusicProvider::YouTubeMusic
            && s.auth.is_some()
            && s.ytm_session_expired;
        let dot_color = if is_expired {
            k.c.danger.icon
        } else {
            k.c.success.icon
        };
        let provider_label = display_provider.short_label();
        let tooltip = if is_expired {
            "YouTube Music session expired — Manage Accounts"
        } else {
            "Connected Services & Accounts"
        };

        let mut provider_inner = row()
            .key("chrome-provider-btn")
            .role("button")
            .label(format!("{provider_label} connected"))
            .help(tooltip)
            .focusable(true)
            .press_on_return()
            .h(26.0)
            .px(6.0)
            .gap(6.0)
            .center_y()
            .radius(k.radius.md)
            .cursor(Cursor::Pointer)
            .press_scale(theme::PRESS_SCALE_CONTROL)
            .no_window_drag()
            .child(
                el().size(6.0, 6.0)
                    .radius(3.0)
                    .fill(dot_color)
                    .a11y_hidden(),
            )
            .on_press_tx(|s: &mut AppState, tx| {
                tx.instant();
                s.open_accounts_modal();
            });

        if viewport_w >= 640.0 {
            provider_inner = provider_inner.child(
                text(provider_label)
                    .font(k.ty.small_medium)
                    .color(k.c.text_muted)
                    .single_line()
                    .a11y_hidden(),
            );
        }

        right_zone = right_zone.child(k.focus_ring(k.interactive(provider_inner), 2.0, 1.0));
    }

    let theme_toggle_label = if dark {
        "Switch to Light Mode"
    } else {
        "Switch to Dark Mode"
    };
    let theme_toggle = IconButton::new(if dark { &icons::SUN } else { &icons::MOON })
        .variant(IconButtonVariant::GhostMuted)
        .control_size(ControlSize::Small)
        .label(theme_toggle_label)
        .help(theme_toggle_label)
        .on_press_tx(move |s: &mut AppState, tx| {
            tx.instant();
            s.toggle_light_dark(system_dark, tx);
        })
        .build(k)
        .key("chrome-theme-toggle")
        .press_scale(theme::PRESS_SCALE_CONTROL)
        .no_window_drag();

    let avatar_content = if s.is_signing_in_spotify && !s.has_any_connected_provider() {
        Spinner::new().size(12.0).color(k.c.icon_muted).build(k)
    } else if let Some(initial) = s.profile_avatar_initial() {
        text(initial)
            .font(k.ty.small_medium)
            .color(k.c.text_base)
            .single_line()
    } else {
        icon(&icons::USER, 13.0).color(k.c.icon_muted)
    };

    let avatar_btn = k.focus_ring(
        k.interactive(
            el().key("chrome-avatar-btn")
                .role("button")
                .label(s.profile_footer_label())
                .help("Accounts & Settings")
                .focusable(true)
                .press_on_return()
                .size(24.0, 24.0)
                .radius(12.0)
                .center()
                .fill(k.c.layer_02)
                .cursor(Cursor::Pointer)
                .press_scale(theme::PRESS_SCALE_CONTROL)
                .no_window_drag()
                .child(avatar_content.a11y_hidden())
                .on_press_tx(|s: &mut AppState, tx| {
                    tx.instant();
                    s.open_accounts_modal();
                }),
        ),
        2.0,
        1.0,
    );

    right_zone = right_zone.child(theme_toggle).child(avatar_btn);

    row()
        .key("top-header")
        .w_full()
        .h(40.0)
        .gap(if is_compact { 4.0 } else { sp::SM })
        .center_y()
        .fill(k.c.bg_base)
        .border_sides([0.0, 0.0, 1.0, 0.0], k.alpha(k.c.border_muted, 0.5))
        .window_drag()
        .child(left_zone)
        .child(center_zone)
        .child(right_zone)
}

fn accounts_modal(s: &AppState, k: &Kit, overlays: &mut Vec<El>) {
    if !s.accounts_modal_open {
        return;
    }

    let ytm_connected = s.auth.is_some();
    let ytm_status = if ytm_connected && s.ytm_session_expired {
        "Session expired"
    } else if let Some(ref creds) = s.auth {
        creds
            .account_label
            .as_deref()
            .map(str::trim)
            .filter(|l| !l.is_empty() && !l.eq_ignore_ascii_case("YouTube Music"))
            .unwrap_or("Connected")
    } else {
        "Not connected"
    };

    let mut ytm_actions = row().key("accounts-ytm-actions").center_y().gap(6.0);
    if ytm_connected {
        if !s.ytm_cookie_editor_open {
            ytm_actions = ytm_actions.child(
                Button::new("Update")
                    .variant(ButtonVariant::Neutral)
                    .control_size(ControlSize::Regular)
                    .on_press_tx(|s: &mut AppState, tx| {
                        tx.instant();
                        s.open_ytm_cookie_editor(tx);
                    })
                    .build(k)
                    .key("accounts-ytm-update")
                    .press_scale(theme::PRESS_SCALE_CONTROL),
            );
        }
        ytm_actions = ytm_actions.child(
            Button::new("Sign Out")
                .variant(ButtonVariant::Danger)
                .control_size(ControlSize::Regular)
                .on_press(|s: &mut AppState| s.sign_out())
                .build(k)
                .key("accounts-ytm-sign-out")
                .press_scale(theme::PRESS_SCALE_CONTROL),
        );
    } else if !s.ytm_cookie_editor_open {
        ytm_actions = ytm_actions.child(
            Button::new("Connect")
                .variant(ButtonVariant::Neutral)
                .control_size(ControlSize::Regular)
                .on_press_tx(|s: &mut AppState, tx| {
                    tx.instant();
                    s.open_ytm_cookie_editor(tx);
                })
                .build(k)
                .key("accounts-ytm-connect")
                .press_scale(theme::PRESS_SCALE_CONTROL),
        );
    }

    let ytm_header = row()
        .key("accounts-ytm-row")
        .w_full()
        .justify_between()
        .center_y()
        .gap(12.0)
        .child(
            row()
                .grow(1.0)
                .min_w(0.0)
                .center_y()
                .gap(10.0)
                .child(
                    el().size(12.0, 12.0).center().child(
                        el().key("accounts-ytm-dot")
                            .size(8.0, 8.0)
                            .radius(4.0)
                            .fill(if ytm_connected && s.ytm_session_expired {
                                k.c.danger.icon
                            } else if ytm_connected {
                                k.c.success.icon
                            } else {
                                k.c.border_strong
                            })
                            .a11y_hidden(),
                    ),
                )
                .child(
                    col()
                        .grow(1.0)
                        .min_w(0.0)
                        .gap(1.0)
                        .child(
                            text("YouTube Music")
                                .font(k.ty.ui_medium)
                                .color(k.c.text_base)
                                .truncate(),
                        )
                        .child(
                            text(ytm_status)
                                .font(k.ty.text_xsmall)
                                .color(k.c.text_muted)
                                .truncate(),
                        ),
                ),
        )
        .child(ytm_actions);

    let mut ytm_card = col()
        .key("accounts-ytm-card")
        .w_full()
        .fill(k.c.bg_base)
        .border(1.0, k.c.border_muted)
        .radius(rad::LG)
        .px(14.0)
        .py(12.0)
        .gap(10.0)
        .child(ytm_header);

    if s.ytm_cookie_editor_open {
        let cookie_area = TextArea::new(&s.cookie_input)
            .label("YouTube Music Cookie header")
            .placeholder("SAPISID=...; __Secure-3PAPISID=...;")
            .width(None)
            .rows(3)
            .max_height(104.0)
            .wrap_anywhere()
            .autofocus()
            .invalid(s.auth_error.is_some())
            .caret_color(theme::accent_text(k))
            .selection_color(theme::accent_soft(k))
            .on_edit(|s: &mut AppState| &mut s.cookie_input)
            .on_submit(|s: &mut AppState, _tx| s.save_auth_cookie())
            .build(k)
            .key(COOKIE_INPUT_KEY);

        ytm_card = ytm_card
            .child(Divider::horizontal().build(k))
            .child(
                text("Copy the Cookie header from music.youtube.com in DevTools Network.")
                    .w_full()
                    .font(k.ty.text_xsmall)
                    .color(k.c.text_muted)
                    .wrap(),
            )
            .child(cookie_area);

        if let Some(ref err) = s.auth_error {
            ytm_card = ytm_card.child(
                Callout::danger()
                    .role("alert")
                    .description(err.clone())
                    .build(k)
                    .key("auth-error"),
            );
        } else if let Some(ref notice) = s.auth_status_notice {
            ytm_card = ytm_card.child(
                Callout::info()
                    .role("status")
                    .description(notice.clone())
                    .build(k)
                    .key("auth-notice"),
            );
        }

        let editor_actions = row()
            .key("accounts-ytm-editor-actions")
            .w_full()
            .justify_end()
            .center_y()
            .gap(6.0)
            .child(
                Button::new("Cancel")
                    .variant(ButtonVariant::Neutral)
                    .control_size(ControlSize::Regular)
                    .on_press_tx(|s: &mut AppState, tx| {
                        tx.instant();
                        s.close_ytm_cookie_editor();
                    })
                    .build(k)
                    .key("auth-cancel")
                    .press_scale(theme::PRESS_SCALE_CONTROL),
            )
            .child(
                Button::new("Save Cookie")
                    .variant(ButtonVariant::Submit)
                    .control_size(ControlSize::Regular)
                    .on_press(|s: &mut AppState| s.save_auth_cookie())
                    .build(k)
                    .key("auth-save")
                    .press_scale(theme::PRESS_SCALE_CONTROL),
            );

        ytm_card = ytm_card.child(editor_actions);
    } else if let Some(ref notice) = s.auth_status_notice {
        ytm_card = ytm_card.child(
            Callout::info()
                .role("status")
                .description(notice.clone())
                .build(k)
                .key("auth-notice"),
        );
    }

    let spotify_indicator = el().size(12.0, 12.0).center().child(
        if s.is_signing_in_spotify {
            Spinner::new()
                .size(12.0)
                .color(theme::accent_icon(k))
                .build(k)
        } else {
            el().key("accounts-spotify-dot")
                .size(8.0, 8.0)
                .radius(4.0)
                .fill(if s.spotify_authenticated {
                    k.c.success.icon
                } else {
                    k.c.border_strong
                })
                .a11y_hidden()
        },
    );

    let spotify_status = if s.spotify_authenticated {
        s.spotify_account_label
            .as_deref()
            .map(str::trim)
            .filter(|l| !l.is_empty() && !l.eq_ignore_ascii_case("Spotify"))
            .unwrap_or("Connected")
    } else if s.is_signing_in_spotify {
        "Waiting for browser sign-in..."
    } else {
        "Not connected"
    };

    let spotify_action = if s.spotify_authenticated {
        Button::new("Sign Out")
            .variant(ButtonVariant::Danger)
            .control_size(ControlSize::Regular)
            .on_press(|s: &mut AppState| s.sign_out_spotify())
            .build(k)
            .key("accounts-spotify-sign-out")
            .press_scale(theme::PRESS_SCALE_CONTROL)
    } else if s.is_signing_in_spotify {
        Button::new("Cancel")
            .variant(ButtonVariant::Neutral)
            .control_size(ControlSize::Regular)
            .on_press(|s: &mut AppState| s.cancel_spotify_sign_in())
            .build(k)
            .key("accounts-spotify-cancel")
            .press_scale(theme::PRESS_SCALE_CONTROL)
    } else {
        Button::new("Sign In")
            .variant(ButtonVariant::Submit)
            .control_size(ControlSize::Regular)
            .on_press(|s: &mut AppState| s.start_spotify_sign_in())
            .build(k)
            .key("accounts-spotify-sign-in")
            .press_scale(theme::PRESS_SCALE_CONTROL)
    };

    let spotify_header = row()
        .key("accounts-spotify-row")
        .w_full()
        .justify_between()
        .center_y()
        .gap(12.0)
        .child(
            row()
                .grow(1.0)
                .min_w(0.0)
                .center_y()
                .gap(10.0)
                .child(spotify_indicator)
                .child(
                    col()
                        .grow(1.0)
                        .min_w(0.0)
                        .gap(1.0)
                        .child(
                            text("Spotify")
                                .font(k.ty.ui_medium)
                                .color(k.c.text_base)
                                .truncate(),
                        )
                        .child(
                            text(spotify_status)
                                .font(k.ty.text_xsmall)
                                .color(k.c.text_muted)
                                .truncate(),
                        ),
                ),
        )
        .child(spotify_action);

    let mut spotify_card = col()
        .key("accounts-spotify-card")
        .w_full()
        .fill(k.c.bg_base)
        .border(1.0, k.c.border_muted)
        .radius(rad::LG)
        .px(14.0)
        .py(12.0)
        .gap(10.0)
        .child(spotify_header);

    if let Some(ref err) = s.spotify_auth_error {
        spotify_card = spotify_card.child(
            Callout::danger()
                .role("alert")
                .description(err.clone())
                .build(k)
                .key("accounts-spotify-error"),
        );
    }

    #[cfg(target_os = "macos")]
    let youtube_backend_card = {
        let backend_labels: [&str; 2] =
            YouTubePlaybackBackend::ALL.map(YouTubePlaybackBackend::label);
        let backend_control =
            SegmentedControl::new(&backend_labels, Some(s.youtube_backend.index()))
                .width(None)
                .label("YouTube playback backend")
                .on_pick(|s: &mut AppState, idx, tx| {
                    if let Some(b) = YouTubePlaybackBackend::from_index(idx) {
                        s.set_youtube_backend(b, tx);
                    }
                })
                .build(k)
                .key("accounts-youtube-backend");

        let backend_header = row()
            .key("accounts-youtube-backend-header")
            .w_full()
            .justify_between()
            .center_y()
            .gap(12.0)
            .child(
                col()
                    .grow(1.0)
                    .min_w(0.0)
                    .gap(1.0)
                    .child(
                        text("YouTube Playback")
                            .font(k.ty.ui_medium)
                            .color(k.c.text_base)
                            .truncate(),
                    )
                    .child(
                        text(s.youtube_backend.detail_label())
                            .font(k.ty.text_xsmall)
                            .color(k.c.text_muted)
                            .truncate(),
                    ),
            )
            .child(
                Button::new("Sign in via WebKit")
                    .variant(ButtonVariant::Neutral)
                    .control_size(ControlSize::Regular)
                    .on_press(|s: &mut AppState| s.open_webkit_login_window())
                    .build(k)
                    .key("accounts-ytm-webkit-signin")
                    .press_scale(theme::PRESS_SCALE_CONTROL),
            );

        col()
            .key("accounts-youtube-backend-card")
            .w_full()
            .fill(k.c.bg_base)
            .border(1.0, k.c.border_muted)
            .radius(rad::LG)
            .px(14.0)
            .py(12.0)
            .gap(8.0)
            .child(backend_header)
            .child(backend_control)
    };

    let quality_labels: [&str; 3] = AudioQuality::ALL.map(AudioQuality::label);
    let quality_control = SegmentedControl::new(&quality_labels, Some(s.audio_quality.index()))
        .fit()
        .label("Audio quality")
        .on_pick(|s: &mut AppState, idx, tx| {
            if let Some(quality) = AudioQuality::from_index(idx) {
                s.set_audio_quality(quality, tx);
            }
        })
        .build(k)
        .key("accounts-audio-quality");

    let quality_row = row()
        .key("accounts-quality-row")
        .w_full()
        .justify_between()
        .center_y()
        .gap(12.0)
        .child(
            col()
                .grow(1.0)
                .min_w(0.0)
                .gap(1.0)
                .child(
                    text("Audio Quality")
                        .font(k.ty.ui_medium)
                        .color(k.c.text_base)
                        .truncate(),
                )
                .child(
                    text(s.audio_quality.detail_label())
                        .font(k.ty.text_xsmall)
                        .color(k.c.text_muted)
                        .truncate(),
                ),
        )
        .child(quality_control);

    let quality_card = col()
        .key("accounts-quality-card")
        .w_full()
        .fill(k.c.bg_base)
        .border(1.0, k.c.border_muted)
        .radius(rad::LG)
        .px(14.0)
        .py(12.0)
        .child(quality_row);

    let body = col()
        .key("accounts-modal-body")
        .w_full()
        .px(20.0)
        .pb(16.0)
        .gap(10.0)
        .child(ytm_card)
        .child(spotify_card);
    #[cfg(target_os = "macos")]
    let body = body.child(youtube_backend_card);
    let body = body.child(quality_card);

    let footer_left = row()
        .key("accounts-footer-left")
        .center_y()
        .gap(6.0)
        .child(
            Button::new("Appearance")
                .variant(ButtonVariant::GhostMuted)
                .control_size(ControlSize::Regular)
                .on_press_tx(|s: &mut AppState, tx| {
                    tx.instant();
                    s.open_theme_picker(tx);
                })
                .build(k)
                .key("accounts-appearance")
                .press_scale(theme::PRESS_SCALE_CONTROL),
        )
        .child(Keybind::new(&["⌘", ","]).build(k));

    let done_variant = if s.ytm_cookie_editor_open
        || (!s.spotify_authenticated && !s.is_signing_in_spotify)
    {
        ButtonVariant::Neutral
    } else {
        ButtonVariant::Submit
    };

    let done_btn = Button::new("Done")
        .variant(done_variant)
        .control_size(ControlSize::Regular)
        .on_press_tx(|s: &mut AppState, tx| {
            tx.instant();
            s.close_accounts_modal();
            tx.blur();
        })
        .build(k)
        .key("accounts-done")
        .press_scale(theme::PRESS_SCALE_CONTROL);

    let footer = row()
        .key("accounts-modal-footer")
        .w_full()
        .justify_between()
        .center_y()
        .child(footer_left)
        .child(done_btn);

    Dialog::new("accounts", "Accounts")
        .open(s.accounts_modal_open)
        .width(520.0)
        .fit()
        .on_close(|s: &mut AppState| s.close_accounts_modal())
        .child(body)
        .footer(footer)
        .footer_fill(k.c.layer_02)
        .build(k, overlays);
}
