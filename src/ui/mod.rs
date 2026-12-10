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

use rune::{
    Anim, Cursor, Curve, Cx, Edge, El, ScrollFade, ScrollSpec, Transition, col, el, icon, row, text,
};
use rune_kit::{
    Badge, BadgeVariant, Button, ButtonVariant, Callout, ControlSize, Dialog, Divider, IconButton,
    IconButtonVariant, Keybind, KeybindVariant, Kit, SegmentedControl, Spinner, TextArea,
    TextInput, TooltipAppearance, TooltipStyle,
};

use crate::models::{AudioQuality, MusicProvider, PlaybackStatus};
#[cfg(target_os = "macos")]
use crate::settings::YouTubePlaybackBackend;
use crate::state::AppState;
use crate::theme::{self, icons, rad, sp};

pub const SEARCH_INPUT_KEY: &str = "search-input";
pub const COOKIE_INPUT_KEY: &str = "cookie-input";

/// Desktop shell geometry (V5 "narrow centered capsule").
///
/// Layer 0 (`bg_deep`) is the titlebar and the sidebar; Layer 1 is the stage, inset
/// [`STAGE_INSET`] from the window's right and bottom edges (and from its left edge while the
/// sidebar is hidden); Layer 2 is the floating player capsule inside the bottom of the stage.
pub const CHROME_H: f32 = 44.0;
pub const SIDEBAR_W: f32 = 224.0;
/// Sidebar rows inset their right edge this far from the sidebar's edge.
pub const SIDEBAR_ROW_INSET: f32 = 8.0;
pub const STAGE_INSET: f32 = 8.0;

/// Floating player capsule. Concentric radii: the art's 4pt corners sit [`DOCK_PAD`] in from the
/// capsule edge, so the capsule radius is 4 + 8 = 12.
pub const DOCK_W: f32 = 660.0;
pub const DOCK_PAD: f32 = 8.0;
pub const DOCK_ART: f32 = 40.0;
pub const DOCK_ART_R: f32 = 4.0;
pub const DOCK_R: f32 = DOCK_ART_R + DOCK_PAD;
pub const DOCK_H: f32 = DOCK_ART + DOCK_PAD * 2.0;
/// Gap between the capsule and the stage's bottom (and, when it grows, its sides).
pub const DOCK_INSET: f32 = 12.0;
/// Below this window width the capsule grows to the stage width minus its insets so the title
/// isn't squeezed.
pub const DOCK_GROW_BELOW_VW: f32 = 900.0;
/// The capsule's zone below the page viewport: the capsule plus one inset above and below it.
pub const DOCK_ZONE_H: f32 = DOCK_H + DOCK_INSET * 2.0;
/// Height of the page viewport's bottom fade above the capsule zone. OpenCode's composer fades
/// chat over ~80pt; ours starts a little higher because album art is far busier than text.
pub const DOCK_FADE_H: f32 = 96.0;
/// `(position from the edge, alpha)` stops for that fade: eased in toward the edge so the last
/// ~20pt are nearly clear, and bright artwork never ends on a visible cut line.
const DOCK_FADE_STOPS: [(f32, f32); 3] = [(0.2, 0.03), (0.45, 0.22), (0.75, 0.64)];

/// Titlebar search field, centered on the stage.
pub const SEARCH_W: f32 = 300.0;
pub const SEARCH_H: f32 = 28.0;
/// Ghost icon buttons in the titlebar (`ControlSize::Regular`).
const CHROME_BTN: f32 = 24.0;
const CHROME_NAV_GAP: f32 = 2.0;
const CHROME_NAV_W: f32 = CHROME_BTN * 2.0 + CHROME_NAV_GAP;
/// Leftmost x of the sidebar toggle; the same in both sidebar states.
const CHROME_TOGGLE_MIN_X: f32 = 90.0;

/// Capsule width for a window `vw` wide whose stage is `stage_w` wide.
pub fn dock_width(vw: f32, stage_w: f32) -> f32 {
    let fill = (stage_w - DOCK_INSET * 2.0).max(0.0);
    let w = if vw < DOCK_GROW_BELOW_VW {
        fill
    } else {
        DOCK_W.min(fill)
    };
    // Keep the centred capsule on whole points: an odd slack would put both edges on half points.
    let slack = (stage_w - w).max(0.0);
    (stage_w - (slack * 0.5).floor() * 2.0).max(0.0).min(w + 1.0)
}

/// Horizontal lanes shared by the titlebar and the stage below it.
#[derive(Clone, Copy)]
struct Lanes {
    sidebar_open: bool,
    stage_x: f32,
    stage_w: f32,
}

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
    s.compact_layout.set(is_compact);

    let mut overlays = Vec::new();

    let mut app_shell = col()
        .key("app-root")
        .w_full()
        .h_full()
        .fill(k.c.bg_deep)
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
        let sidebar_open = !is_compact && !s.sidebar_hidden;
        let sidebar_w = if sidebar_open { SIDEBAR_W } else { 0.0 };
        let (inset_l, inset_r) = if is_compact {
            (0.0, 0.0)
        } else if sidebar_open {
            (0.0, STAGE_INSET)
        } else {
            (STAGE_INSET, STAGE_INSET)
        };
        let stage_x = sidebar_w + inset_l;
        let stage_w = (vw - stage_x - inset_r).max(0.0);
        let content_w = (stage_w - page_x * 2.0).max(0.0);
        let lanes = Lanes {
            sidebar_open,
            stage_x,
            stage_w,
        };

        // Desktop: the page scrolls in a viewport that ends one inset above the capsule, so a
        // solid stage-coloured band surrounds the capsule's whole perimeter, and the viewport's
        // own bottom mask fades rows out over `DOCK_FADE_H` (OpenCode's composer zone: content
        // reaches the stage colour by the time it meets the box's edge). At the scroll end the
        // fade lifts, so the last row is fully readable.
        let scroll_fade = if is_compact {
            ScrollFade::strength(24.0)
        } else {
            ScrollFade::strength(24.0)
                .with_end(ScrollFade::strength(DOCK_FADE_H).stops(&DOCK_FADE_STOPS))
        };
        let main_scroll = col()
            .key("main-scroll")
            .grow(1.0)
            .min_h(0.0)
            .min_w(0.0)
            .w_full()
            .scroll(ScrollSpec { stick_bottom: false })
            .scroll_fade(scroll_fade)
            .child(
                col()
                    .key("main-scroll-content")
                    .w_full()
                    .child(views::active_view(s, k, is_compact, content_w)),
            );

        let workspace = if is_compact {
            el().key("main-scroll-frame")
                .grow(1.0)
                .min_h(0.0)
                .min_w(0.0)
                .h_full()
                .fill(theme::stage_fill(k))
                .child(k.scroll_bar(main_scroll))
        } else {
            let dock_w = dock_width(vw, stage_w);
            let dock = row()
                .key("player-dock")
                .pin(Some(0.0), None, Some(0.0), Some(DOCK_INSET))
                .justify_center()
                .child(player_bar::floating_player(s, k, viewport, dock_w, &mut overlays));
            let clipped = col()
                .key("main-scroll-clip")
                .w_full()
                .h_full()
                .radius(k.radius.lg)
                .clip_rounded(k.radius.lg)
                .child(
                    el().key("main-scroll-viewport")
                        .w_full()
                        .grow(1.0)
                        .min_h(0.0)
                        .child(k.scroll_bar(main_scroll)),
                )
                // The capsule's zone: plain stage, never content.
                .child(el().key("player-dock-zone").w_full().h(DOCK_ZONE_H).a11y_hidden());
            // The capsule is a sibling of the rounded clip (not inside it), so its floating
            // shadows are never cut by the stage's clip.
            theme::elevate(
                k,
                el().key("main-scroll-frame")
                    .grow(1.0)
                    .min_h(0.0)
                    .min_w(0.0)
                    .h_full()
                    .radius(k.radius.lg)
                    .fill(theme::stage_fill(k))
                    .child(clipped)
                    .child(dock),
                &k.elevation.raised,
            )
        };

        let mut body = row()
            .key("app-body")
            .grow(1.0)
            .min_h(0.0)
            .w_full()
            .pl(inset_l)
            .pr(inset_r)
            .pb(inset_r);
        if sidebar_open {
            body = body.child(sidebar::sidebar(s, cx, k, false));
        }
        body = body.child(workspace);

        app_shell = app_shell
            .child(top_chrome(s, cx, k, is_compact, vw, lanes, dark, system_dark))
            .child(body);
        if is_compact {
            // Compact keeps a docked, full-width player below the stage.
            app_shell = app_shell.child(player_bar::player_bar(s, k, viewport, &mut overlays));
        }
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

/// Titlebar search: a filled field the stage's lanes place (centered on the stage on desktop).
/// ⌘K and `/` focus it (see `main.rs`).
fn titlebar_search(s: &AppState, k: &Kit, width: Option<f32>) -> El {
    let has_query = !s.search_input.text.is_empty();
    let mut search_input = TextInput::new(&s.search_input)
        .plain()
        .label("Search")
        .placeholder("Search")
        .leading_icon(&icons::SEARCH)
        .leading_icon_size(13.5)
        .height(SEARCH_H)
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
    } else {
        search_input = search_input
            .trailing(Keybind::new(&["⌘K"]).variant(KeybindVariant::Ghost).build(k));
    }

    let field = search_input.build(k).key(SEARCH_INPUT_KEY).no_window_drag();

    let mut slot = el()
        .key("chrome-search")
        .h(SEARCH_H)
        .radius(k.radius.md)
        .fill(if s.search_input.focused {
            k.c.layer_02
        } else {
            k.c.layer_01
        })
        .no_window_drag()
        .child(field);
    slot = match width {
        Some(w) => slot.w(w),
        None => slot.grow(1.0).min_w(60.0).max_w(SEARCH_W),
    };
    slot
}

fn nav_buttons(s: &AppState, k: &Kit) -> El {
    let back_btn = IconButton::new(&icons::CHEVRON_LEFT)
        .variant(IconButtonVariant::GhostMuted)
        .control_size(ControlSize::Regular)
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
        .control_size(ControlSize::Regular)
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

    row()
        .key("chrome-nav-group")
        .center_y()
        .gap(CHROME_NAV_GAP)
        .child(back_btn)
        .child(forward_btn)
}

fn brand_row(s: &AppState, k: &Kit) -> El {
    let brand_mark = {
        let base = el()
            .key("brand-badge")
            .size(18.0, 18.0)
            .radius(5.0)
            .clip_rounded(5.0);
        if let Some(px) = s.artwork.brand_icon_pixels() {
            base.pixels_fit(px, rune::SurfaceFit::Fill)
        } else {
            base.center()
                .fill(k.c.layer_02)
                .child(icon(&icons::MUSIC, 11.0).color(k.c.icon_base))
        }
    };

    let mut brand = row()
        .key("chrome-brand")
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

    if crate::app_env::is_dev_mode() {
        brand = brand.child(
            el().key("brand-dev-badge")
                .size(5.0, 5.0)
                .radius(2.5)
                .fill(theme::accent(k))
                .help("Dev Build"),
        );
    }
    brand
}

#[allow(clippy::too_many_arguments)]
fn top_chrome(
    s: &AppState,
    cx: &mut Cx<AppState>,
    k: &Kit,
    is_compact: bool,
    viewport_w: f32,
    lanes: Lanes,
    dark: bool,
    system_dark: bool,
) -> El {
    let tl_inset = cx.titlebar_inset().max(cx.chrome_insets().leading);
    let right_zone = right_cluster(s, k, is_compact, viewport_w, dark, system_dark);

    if is_compact {
        let tl_left = (tl_inset + 10.0).max(78.0);
        let sidebar_toggle = IconButton::new(&icons::SIDEBAR)
            .variant(IconButtonVariant::GhostMuted)
            .control_size(ControlSize::Small)
            .label("Toggle sidebar")
            .help("Toggle Sidebar")
            .shortcut("cmd+\\")
            .pressed(s.compact_sidebar_open)
            .on_press(|s: &mut AppState| s.toggle_compact_sidebar())
            .build(k)
            .key("compact-sidebar-toggle")
            .press_scale(theme::PRESS_SCALE_CONTROL)
            .no_window_drag();

        let left_zone = row()
            .key("chrome-left")
            .h_full()
            .pl(tl_left)
            .center_y()
            .gap(4.0)
            .window_drag()
            .child(sidebar_toggle)
            .child(nav_buttons(s, k));

        return row()
            .key("top-header")
            .w_full()
            .h(CHROME_H)
            .gap(sp::SM)
            .pr(12.0)
            .center_y()
            .fill(k.c.bg_deep)
            .window_drag()
            .child(left_zone)
            .child(
                row()
                    .key("chrome-search-lane")
                    .grow(1.0)
                    .min_w(0.0)
                    .h_full()
                    .center()
                    .window_drag()
                    .child(titlebar_search(s, k, None)),
            )
            .child(right_zone);
    }

    // Titlebar B. The traffic lights and the sidebar toggle stay together as window controls at
    // the same x in both sidebar states.
    let toggle_x = (tl_inset + 14.0).max(CHROME_TOGGLE_MIN_X);
    let (nav_x, brand_x) = if lanes.sidebar_open {
        // ‹ › end on the sidebar rows' right edge; the mark starts on the stage content line.
        (
            SIDEBAR_W - SIDEBAR_ROW_INSET - CHROME_NAV_W,
            lanes.stage_x + sp::PAGE_X,
        )
    } else {
        // Sidebar hidden: ‹ › and the mark follow the toggle.
        let nav_x = toggle_x + CHROME_BTN + 8.0;
        (nav_x, nav_x + CHROME_NAV_W + 12.0)
    };

    let sidebar_toggle = IconButton::new(&icons::SIDEBAR)
        .variant(IconButtonVariant::GhostMuted)
        .control_size(ControlSize::Regular)
        .label(if lanes.sidebar_open {
            "Hide sidebar"
        } else {
            "Show sidebar"
        })
        .help(if lanes.sidebar_open {
            "Hide Sidebar"
        } else {
            "Show Sidebar"
        })
        .shortcut("cmd+\\")
        .on_press_tx(|s: &mut AppState, tx| {
            tx.instant();
            s.sidebar_hidden = !s.sidebar_hidden;
        })
        .build(k)
        .key("chrome-sidebar-toggle")
        .press_scale(theme::PRESS_SCALE_CONTROL)
        .no_window_drag();

    let centered = |e: El, x: f32| {
        row()
            .pin(Some(x), Some(0.0), None, Some(0.0))
            .center_y()
            .child(e)
    };

    // Search: centered on the stage, as wide as `SEARCH_W` when that clears the mark and the
    // right cluster.
    let stage_center = lanes.stage_x + lanes.stage_w * 0.5;
    let brand_end_est = brand_x + 92.0;
    let right_start_est = viewport_w - STAGE_INSET - right_cluster_width_est(s, viewport_w);
    let half_room = (stage_center - brand_end_est - 16.0)
        .min(right_start_est - 16.0 - stage_center)
        .max(0.0);
    let search_w = SEARCH_W.min(half_room * 2.0).max(120.0);

    el().key("top-header")
        .w_full()
        .h(CHROME_H)
        .fill(k.c.bg_deep)
        .window_drag()
        .child(centered(sidebar_toggle, toggle_x).key("chrome-toggle-slot"))
        .child(centered(nav_buttons(s, k), nav_x).key("chrome-nav-slot"))
        .child(centered(brand_row(s, k), brand_x).key("chrome-left"))
        .child(
            centered(
                titlebar_search(s, k, Some(search_w)),
                stage_center - search_w * 0.5,
            )
            .key("chrome-search-lane"),
        )
        .child(
            right_zone.pin(None, Some(0.0), Some(STAGE_INSET), Some(0.0)),
        )
}

/// Rough width of [`right_cluster`], used to keep the centered search field clear of it.
fn right_cluster_width_est(s: &AppState, viewport_w: f32) -> f32 {
    let mut w = 24.0 + 8.0 + 24.0; // theme toggle + gap + avatar
    if s.has_any_connected_provider() || s.is_demo_scene {
        w += 8.0 + if viewport_w >= 840.0 { 84.0 } else { 18.0 };
    }
    if s.playback.error.is_some() && viewport_w >= 1040.0 {
        w += 8.0 + 180.0;
    } else if s.playback.status == PlaybackStatus::Buffering {
        w += 8.0 + 21.0;
    }
    w
}

/// Provider, theme toggle and avatar (plus playback status), ending on the stage's right edge.
fn right_cluster(
    s: &AppState,
    k: &Kit,
    is_compact: bool,
    viewport_w: f32,
    dark: bool,
    system_dark: bool,
) -> El {
    // Right zone: minimal ghost controls
    let mut right_zone = row()
        .key("chrome-right")
        .h_full()
        .center_y()
        .justify_end()
        .gap(if is_compact { 4.0 } else { 8.0 })
        .window_drag();

    let show_playback_err = if is_compact {
        viewport_w >= 580.0
    } else {
        viewport_w >= 1040.0
    };
    if let Some(ref err) = s.playback.error {
        if show_playback_err {
            let err_max_w = if is_compact || viewport_w < 1200.0 {
                120.0
            } else {
                180.0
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

        let show_provider_label = if is_compact {
            viewport_w >= 640.0
        } else {
            viewport_w >= 840.0
        };
        if show_provider_label {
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
                .border(1.0, k.c.border_muted)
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

    right_zone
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

#[cfg(test)]
mod tests {
    use super::*;
    use rune::{ElementInfo, Env, Runtime};

    fn test_state() -> AppState {
        let mut s = AppState::new_with_theme_overrides(None, None);
        s.artwork.settle_brand_icon_for_test();
        s.is_demo_scene = true;
        s
    }

    fn render_shell(viewport: (f32, f32)) -> Runtime<AppState> {
        let mut rt = Runtime::new(test_state(), view, viewport, Env::new(true, 1.0));
        rt.frame(0.0);
        rt
    }

    /// Demo home: a track is playing (so the now-playing zone and like button render) and the
    /// page is taller than the window.
    fn render_demo(viewport: (f32, f32)) -> Runtime<AppState> {
        let mut st = test_state();
        st.load_demo_home();
        let mut rt = Runtime::new(st, view, viewport, Env::new(true, 1.0));
        rt.frame(0.0);
        rt
    }

    fn find(rt: &Runtime<AppState>, key: &str) -> ElementInfo {
        rt.elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some(key))
            .unwrap_or_else(|| panic!("missing element {key}"))
    }

    fn has(rt: &Runtime<AppState>, key: &str) -> bool {
        rt.elements()
            .into_iter()
            .any(|e| e.key.as_deref() == Some(key))
    }

    #[test]
    fn top_header_height_is_44_across_desktop_and_compact() {
        for viewport in [(1240.0, 800.0), (640.0, 740.0)] {
            let rt = render_shell(viewport);
            let header = find(&rt, "top-header");
            assert!(
                (header.rect[3] - 44.0).abs() < 0.5,
                "viewport={viewport:?}: expected top-header height 44.0, got {:?}",
                header.rect
            );
        }
    }

    fn render_with(viewport: (f32, f32), sidebar_hidden: bool, demo: bool) -> Runtime<AppState> {
        let mut st = test_state();
        if demo {
            st.load_demo_home();
        }
        st.sidebar_hidden = sidebar_hidden;
        let mut rt = Runtime::new(st, view, viewport, Env::new(true, 1.0));
        rt.frame(0.0);
        rt
    }

    fn right(r: [f32; 4]) -> f32 {
        r[0] + r[2]
    }

    fn inside(inner: [f32; 4], outer: [f32; 4]) -> bool {
        inner[0] >= outer[0] - 0.5
            && inner[1] >= outer[1] - 0.5
            && inner[0] + inner[2] <= outer[0] + outer[2] + 0.5
            && inner[1] + inner[3] <= outer[1] + outer[3] + 0.5
    }

    #[test]
    fn stage_geometry_in_both_sidebar_states() {
        for vw in [720.0, 900.0, 1280.0] {
            let vh = 800.0;
            for hidden in [false, true] {
                let rt = render_with((vw, vh), hidden, false);
                let stage = find(&rt, "main-scroll-frame");
                let expected_x = if hidden { STAGE_INSET } else { SIDEBAR_W };
                assert!((stage.rect[0] - expected_x).abs() < 0.5, "vw={vw} hidden={hidden}: stage {:?}", stage.rect);
                assert!((right(stage.rect) - (vw - STAGE_INSET)).abs() < 0.5, "vw={vw} hidden={hidden}: stage right {:?}", stage.rect);
                assert!(((stage.rect[1] + stage.rect[3]) - (vh - STAGE_INSET)).abs() < 0.5, "vw={vw} hidden={hidden}: stage bottom {:?}", stage.rect);
                assert!((stage.rect[1] - CHROME_H).abs() < 0.5, "vw={vw} hidden={hidden}: stage top {:?}", stage.rect);
                assert_eq!(has(&rt, "sidebar-shell"), !hidden, "vw={vw}: sidebar visibility");
                if !hidden {
                    let sidebar = find(&rt, "sidebar-shell");
                    assert!((sidebar.rect[2] - SIDEBAR_W).abs() < 0.5);
                }
            }
        }
    }

    #[test]
    fn titlebar_lanes_follow_the_stage_in_both_sidebar_states() {
        for vw in [900.0, 1280.0] {
            let open = render_with((vw, 800.0), false, false);
            let hidden = render_with((vw, 800.0), true, false);

            // The toggle sits at the same x in both states.
            let t_open = find(&open, "chrome-sidebar-toggle");
            let t_hidden = find(&hidden, "chrome-sidebar-toggle");
            assert!((t_open.rect[0] - t_hidden.rect[0]).abs() < 0.5, "vw={vw}: toggle moved {:?} -> {:?}", t_open.rect, t_hidden.rect);

            // Sidebar open: ‹ › end on the sidebar rows' right edge.
            let nav = find(&open, "chrome-nav-group");
            let home = find(&open, "nav-home");
            assert!((right(nav.rect) - right(home.rect)).abs() < 0.5, "vw={vw}: nav right {} vs sidebar row right {}", right(nav.rect), right(home.rect));
            assert!((right(home.rect) - (SIDEBAR_W - SIDEBAR_ROW_INSET)).abs() < 0.5, "vw={vw}: sidebar row right {:?}", home.rect);

            // The mark starts on the stage content line.
            for (rt, label) in [(&open, "open"), (&hidden, "hidden")] {
                let stage = find(rt, "main-scroll-frame");
                let brand = find(rt, "chrome-brand");
                let chrome_right = find(rt, "chrome-right");
                if label == "open" {
                    assert!((brand.rect[0] - (stage.rect[0] + sp::PAGE_X)).abs() < 0.5, "vw={vw} {label}: brand {:?} stage {:?}", brand.rect, stage.rect);
                }
                // The right cluster ends exactly on the stage's right edge.
                assert!((right(chrome_right.rect) - right(stage.rect)).abs() < 0.5, "vw={vw} {label}: right cluster {:?} vs stage {:?}", chrome_right.rect, stage.rect);
                // Search is centered on the stage, not the window, and clears its neighbours.
                let search = find(rt, "chrome-search");
                let sc = search.rect[0] + search.rect[2] * 0.5;
                let stc = stage.rect[0] + stage.rect[2] * 0.5;
                assert!((sc - stc).abs() < 0.5, "vw={vw} {label}: search center {sc} vs stage center {stc}");
                assert!(search.rect[0] > right(brand.rect), "vw={vw} {label}: search overlaps brand");
                assert!(right(search.rect) < chrome_right.rect[0].min(find(rt, "chrome-provider-btn").rect[0]), "vw={vw} {label}: search overlaps right cluster");
                assert!(inside(find(rt, SEARCH_INPUT_KEY).rect, search.rect), "vw={vw} {label}: input outside field");
            }
            let search = find(&open, "chrome-search");
            if vw >= 1280.0 {
                assert!((search.rect[2] - SEARCH_W).abs() < 0.5, "vw={vw}: search width {:?}", search.rect);
            }

            // Sidebar hidden: ‹ › and the mark follow the toggle with even steps.
            let nav_h = find(&hidden, "chrome-nav-group");
            let brand_h = find(&hidden, "chrome-brand");
            assert!(nav_h.rect[0] > right(t_hidden.rect), "vw={vw}: hidden nav should follow the toggle");
            assert!(brand_h.rect[0] > right(nav_h.rect), "vw={vw}: hidden brand should follow ‹ ›");
            assert!((nav_h.rect[0] - right(t_hidden.rect) - 8.0).abs() < 0.5, "vw={vw}: toggle→nav gap");
        }
        // No floating search pill anywhere.
        assert!(!has(&render_with((1280.0, 800.0), false, true), "search-pill"));
    }

    #[test]
    fn compact_viewport_shows_toggle_hides_sidebar_and_full_bleeds_stage() {
        let rt = render_shell((600.0, 740.0));
        assert!(has(&rt, "compact-sidebar-toggle"));
        assert!(!has(&rt, "sidebar-shell"));
        assert!(has(&rt, "chrome-search"), "compact keeps the titlebar search");

        let stage = find(&rt, "main-scroll-frame");
        assert!(
            stage.rect[0].abs() < 0.5 && (stage.rect[2] - 600.0).abs() < 0.5,
            "expected compact stage full width [0, .., 600], got {:?}",
            stage.rect
        );
        let bar = find(&rt, "player-bar");
        assert!(bar.rect[1] >= stage.rect[1] + stage.rect[3] - 0.5, "compact player should dock below stage");
        assert!((bar.rect[2] - 600.0).abs() < 0.5, "compact player should be full width: {:?}", bar.rect);
    }

    #[test]
    fn desktop_right_chrome_does_not_overlap_nav_or_search_when_buffering_or_errored() {
        let mut cases: Vec<(AppState, (f32, f32), &str)> = Vec::new();
        for viewport in [(800.0, 740.0), (840.0, 740.0)] {
            let mut st = test_state();
            st.playback.status = PlaybackStatus::Buffering;
            cases.push((st, viewport, "header-buffering-pill"));
        }
        let mut st = test_state();
        st.playback.error = Some("Audio stream interrupted".into());
        cases.push((st, (1040.0, 800.0), "header-playback-err"));

        for (state, viewport, status_key) in cases {
            let mut rt = Runtime::new(state, view, viewport, Env::new(true, 1.0));
            rt.frame(0.0);
            let nav_group = find(&rt, "chrome-nav-group");
            let search = find(&rt, "chrome-search");
            let status = find(&rt, status_key);
            let provider_btn = find(&rt, "chrome-provider-btn");
            let right_min_x = status.rect[0].min(provider_btn.rect[0]);
            assert!(right(nav_group.rect) <= right_min_x + 0.5, "{viewport:?} {status_key}: nav overlaps status");
            assert!(right(search.rect) <= right_min_x + 0.5, "{viewport:?} {status_key}: search ({:?}) overlaps status ({:?})", search.rect, status.rect);
        }
    }

    const CAPSULE_CONTROLS: [&str; 15] = [
        "player-meta",
        "player-title",
        "player-like",
        "transport-shuffle",
        "transport-prev",
        "transport-play-pause",
        "transport-next",
        "transport-repeat",
        "player-scrub-wrap",
        "time-elapsed",
        "time-duration",
        "player-eq-toggle",
        "player-queue-toggle",
        "player-speakers-toggle",
        "player-mute",
    ];

    #[test]
    fn capsule_width_centering_and_controls() {
        for vw in [720.0, 900.0, 1280.0] {
            for hidden in [false, true] {
                let rt = render_with((vw, 800.0), hidden, true);
                let stage = find(&rt, "main-scroll-frame");
                let capsule = find(&rt, "player-bar");
                let ctx = format!("vw={vw} hidden={hidden}");

                // Width: ~660 at ≥ 900 (bounded by the stage), stage − 24 below 900.
                let expected_w = if vw < DOCK_GROW_BELOW_VW {
                    stage.rect[2] - DOCK_INSET * 2.0
                } else {
                    DOCK_W.min(stage.rect[2] - DOCK_INSET * 2.0)
                };
                assert!((capsule.rect[2] - expected_w).abs() < 0.5, "{ctx}: capsule width {} expected {expected_w}", capsule.rect[2]);
                if vw >= 1280.0 {
                    assert!((capsule.rect[2] - DOCK_W).abs() < 0.5, "{ctx}: capsule should be 660 wide");
                }
                // Centered in the stage, 12pt above its bottom, 56pt tall.
                let cap_c = capsule.rect[0] + capsule.rect[2] * 0.5;
                let stage_c = stage.rect[0] + stage.rect[2] * 0.5;
                assert!((cap_c - stage_c).abs() < 0.5, "{ctx}: capsule not centered: {cap_c} vs {stage_c}");
                let gap_b = (stage.rect[1] + stage.rect[3]) - (capsule.rect[1] + capsule.rect[3]);
                assert!((gap_b - DOCK_INSET).abs() < 0.5, "{ctx}: capsule bottom gap {gap_b}");
                assert!((capsule.rect[3] - DOCK_H).abs() < 0.5, "{ctx}: capsule height {:?}", capsule.rect);
                assert!(inside(capsule.rect, stage.rect), "{ctx}: capsule outside stage");

                // Every control is present, visible and inside the capsule.
                let mut keys: Vec<&str> = CAPSULE_CONTROLS.to_vec();
                if capsule.rect[2] >= 600.0 {
                    keys.push("player-volume-wrap");
                }
                for key in keys {
                    let e = find(&rt, key);
                    assert!(e.rect[2] > 0.5 && e.rect[3] > 0.5, "{ctx}: {key} collapsed: {:?}", e.rect);
                    assert!(inside(e.rect, capsule.rect), "{ctx}: {key} {:?} outside capsule {:?}", e.rect, capsule.rect);
                }

                // The three groups never overlap; the title keeps readable room.
                let left = find(&rt, "player-left");
                let center = find(&rt, "player-center");
                let rgt = find(&rt, "player-right");
                assert!(right(left.rect) <= center.rect[0] + 0.5, "{ctx}: left {:?} overlaps center {:?}", left.rect, center.rect);
                assert!(right(center.rect) <= rgt.rect[0] + 0.5, "{ctx}: center {:?} overlaps right {:?}", center.rect, rgt.rect);
                assert!(right(find(&rt, "transport-timeline").rect) <= rgt.rect[0] + 0.5, "{ctx}: timeline overlaps right controls");
                for key in ["player-eq-toggle", "player-queue-toggle", "player-speakers-toggle", "player-mute"] {
                    let e = find(&rt, key);
                    assert!(inside(e.rect, rgt.rect), "{ctx}: {key} {:?} spills out of the right group {:?}", e.rect, rgt.rect);
                }
                assert!(inside(find(&rt, "transport-buttons").rect, center.rect), "{ctx}: transport buttons spill out of the center");
                assert!(find(&rt, "player-title").rect[2] >= 60.0, "{ctx}: title squeezed");
            }
        }
    }

    #[test]
    fn capsule_radius_and_art_are_concentric() {
        assert!((DOCK_R - 12.0).abs() < f32::EPSILON);
        assert!((DOCK_R - (DOCK_ART_R + DOCK_PAD)).abs() < f32::EPSILON);
        let rt = render_with((1280.0, 800.0), false, true);
        let capsule = find(&rt, "player-bar");
        let art = find(&rt, "player-art");
        assert!((art.rect[0] - capsule.rect[0] - DOCK_PAD).abs() < 0.5, "art x inset {:?} in {:?}", art.rect, capsule.rect);
        assert!((art.rect[1] - capsule.rect[1] - DOCK_PAD).abs() < 0.5, "art y inset {:?} in {:?}", art.rect, capsule.rect);
        assert!((art.rect[2] - DOCK_ART).abs() < 0.5 && (art.rect[3] - DOCK_ART).abs() < 0.5, "art size {:?}", art.rect);
        assert!((capsule.radius - DOCK_R).abs() < 0.5, "capsule radius {}", capsule.radius);
        assert!((art.radius - DOCK_ART_R).abs() < 0.5, "art radius {}", art.radius);

        // Material: exactly the kit's floating elevation, and the stage keeps `raised`, both
        // painted in OpenCode's order (drops over the ring and catchlight; see `theme::elevate`).
        let k = theme::kit_for(&rt.state.theme_id, rt.state.effective_dark(true));
        let oc_order = |layers: &[rune::Shadow]| -> Vec<rune::Shadow> {
            let mut v: Vec<rune::Shadow> = k.shadow_layers(layers).collect();
            v.reverse();
            v
        };
        let floating = oc_order(&k.elevation.floating);
        let cap_pose = rt.presented_pose("player-bar").expect("capsule pose");
        assert_eq!(cap_pose.shadows(), &floating[..], "capsule shadows must be k.elevation.floating");
        let raised = oc_order(&k.elevation.raised);
        let stage_pose = rt.presented_pose("main-scroll-frame").expect("stage pose");
        assert_eq!(stage_pose.shadows(), &raised[..], "stage shadows must be k.elevation.raised");
        assert!((find(&rt, "main-scroll-frame").radius - k.radius.lg).abs() < 0.5, "stage radius");
    }

    #[test]
    fn floating_capsule_takes_pointer_and_wheel_input_and_fade_passes_through() {
        use rune::Pick;
        for viewport in [(1280.0, 800.0), (720.0, 740.0)] {
            let (vw, _) = viewport;
            let mut rt = render_demo(viewport);
            let capsule = find(&rt, "player-bar");

            // A point in the capsule's own padding (no control under it).
            let (x, y) = (capsule.rect[0] + 3.0, capsule.rect[1] + capsule.rect[3] - 3.0);
            let picked = rt
                .element_at_with(x, y, Pick::new().interactive(true))
                .unwrap_or_else(|| panic!("vw={vw}: nothing interactive under the capsule"));
            assert!(picked.path().contains("player-bar"), "vw={vw}: press on capsule padding lands on {:?}", picked.key());

            let content_y = |rt: &Runtime<AppState>| find(rt, "main-scroll-content").rect[1];
            let before = content_y(&rt);
            rt.wheel(x, y, -200.0);
            for _ in 0..30 {
                rt.frame(1.0 / 60.0);
            }
            assert!((content_y(&rt) - before).abs() < 0.5, "vw={vw}: wheel over capsule scrolled the page");

            // The page viewport ends one inset above the capsule: a solid stage band surrounds the
            // capsule, and the viewport's own bottom mask (not a painted scrim) fades rows out.
            let stage = find(&rt, "main-scroll-frame");
            let viewport_el = find(&rt, "main-scroll-viewport");
            let zone = find(&rt, "player-dock-zone");
            assert!(!has(&rt, "player-dock-fade"), "vw={vw}: no painted scrim over content");
            assert!(((viewport_el.rect[1] + viewport_el.rect[3]) - (capsule.rect[1] - DOCK_INSET)).abs() < 0.5, "vw={vw}: viewport should end one inset above the capsule: {:?} vs {:?}", viewport_el.rect, capsule.rect);
            assert!(inside(capsule.rect, zone.rect), "vw={vw}: capsule {:?} outside its zone {:?}", capsule.rect, zone.rect);
            assert!(inside(zone.rect, stage.rect), "vw={vw}: zone outside stage");

            // In the fade above the capsule the page still scrolls (the mask takes no input).
            rt.wheel(stage.rect[0] + 40.0, capsule.rect[1] - DOCK_INSET - 30.0, -200.0);
            for _ in 0..30 {
                rt.frame(1.0 / 60.0);
            }
            assert!(content_y(&rt) < before - 1.0, "vw={vw}: wheel over the faded rows should scroll the page");

            // The last row is reachable: at the scroll end the content's bottom sits inside the
            // viewport.
            for _ in 0..40 {
                rt.wheel(stage.rect[0] + 40.0, stage.rect[1] + 100.0, -2000.0);
                rt.frame(1.0 / 60.0);
            }
            for _ in 0..60 {
                rt.frame(1.0 / 60.0);
            }
            let content = find(&rt, "main-scroll-content");
            let vp = find(&rt, "main-scroll-viewport");
            assert!(content.rect[1] + content.rect[3] <= vp.rect[1] + vp.rect[3] + 0.5, "vw={vw}: last row can't scroll into view: content {:?} viewport {:?}", content.rect, vp.rect);
        }
    }

    #[test]
    fn capsule_lands_on_whole_points() {
        for vw in [1281.0, 1280.0, 901.0, 899.0, 721.0] {
            for hidden in [false, true] {
                let rt = render_with((vw, 800.0), hidden, true);
                let c = find(&rt, "player-bar").rect;
                for v in [c[0], c[1], c[2], c[3]] {
                    assert!((v - v.round()).abs() < 0.01, "vw={vw} hidden={hidden}: capsule rect {c:?} not on whole points");
                }
            }
        }
    }

    #[test]
    fn sidebar_toggle_and_shortcut_state() {
        let mut st = test_state();
        st.compact_layout.set(false);
        st.toggle_sidebar();
        assert!(st.sidebar_hidden);
        st.toggle_sidebar();
        assert!(!st.sidebar_hidden);
        st.compact_layout.set(true);
        st.toggle_sidebar();
        assert!(st.compact_sidebar_open && !st.sidebar_hidden, "compact routes to the drawer");
    }
}
