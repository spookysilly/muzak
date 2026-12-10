use rune::{Align, Curve, El, ScrollSpec, Transition, Vec2, col, el, icon, row, text};
use rune_kit::{
    Button, ButtonVariant, ControlSize, IconButton, IconButtonVariant, Keybind, Kit, Spinner,
};

use crate::clipboard_offer::{ClipboardMediaTarget, ClipboardOfferState, ClipboardOfferStatus};
use crate::models::{BrowseKind, MusicProvider};
use crate::state::AppState;
use crate::theme::{self, icons, sp, ty};
use crate::ui::views::cover_art;

pub fn overlay(s: &AppState, k: &Kit, viewport: (f32, f32), overlays: &mut Vec<El>) {
    let Some(ref offer) = s.clipboard_offer else {
        return;
    };

    let (vw, vh) = viewport;
    let is_tiny = vh < 300.0 || vw < 420.0;
    let max_dim = vw.max(vh).max(320.0);

    let accent = theme::accent(k);
    let accent_glow = k.alpha(accent, if k.dark { 0.18 } else { 0.12 });
    let accent_glow_mid = k.alpha(accent, if k.dark { 0.06 } else { 0.04 });
    let transparent = accent.alpha(0.0);
    let backdrop_fill = k.alpha(k.c.bg_deep, if k.dark { 0.62 } else { 0.44 });

    let enter_motion = Curve::tween(0.18, theme::STRONG_EASE_OUT);
    let exit_motion = Curve::tween(0.12, theme::STRONG_EASE_OUT);

    overlays.push(
        el().key("clipboard-offer-backdrop")
            .absolute(0.0, 0.0)
            .w_full()
            .h_full()
            .fill(backdrop_fill)
            .radial_gradient(
                [0.85, 0.14],
                [max_dim * 0.48, max_dim * 0.44],
                [
                    (0.0, accent_glow),
                    (0.6, accent_glow_mid),
                    (1.0, transparent),
                ],
            )
            .transition(Transition::opacity())
            .transition_motion(enter_motion, exit_motion)
            .a11y_hidden(),
    );

    let card = if is_tiny {
        tiny_card(s, k, offer, vw, vh)
    } else {
        desktop_card(s, k, offer, vh)
    };

    let layer = col()
        .key("clipboard-offer-layer")
        .absolute(0.0, 0.0)
        .w_full()
        .h_full()
        .items_end()
        .justify_start();
    let layer = if is_tiny && vh < 200.0 {
        layer.pt(30.0).pb(8.0).px(10.0)
    } else if is_tiny {
        layer.pt(44.0).pb(10.0).px(10.0)
    } else if vh < 390.0 {
        layer.pt(48.0).pb(10.0).px(12.0)
    } else {
        layer.pt(52.0).pb(16.0).px(16.0)
    };
    overlays.push(layer.child(card));
}

fn desktop_card(s: &AppState, k: &Kit, offer: &ClipboardOfferState, vh: f32) -> El {
    let is_compact_v = vh < 510.0;
    let card_pad = if is_compact_v { 18.0 } else { 28.0 };
    let art_size = if is_compact_v { 92.0 } else { 144.0 };
    let art_radius = if is_compact_v { 10.0 } else { 14.0 };
    let section_gap = if is_compact_v { 10.0 } else { 18.0 };

    let is_playlist = matches!(offer.target, ClipboardMediaTarget::Playlist { .. });
    let thumb = offer_thumbnail(offer);

    let source_pill = row()
        .key("clipboard-offer-pill")
        .h(24.0)
        .px(10.0)
        .gap(6.0)
        .center_y()
        .radius(999.0)
        .fill(theme::accent_soft(k))
        .border(1.0, theme::accent_border(k))
        .child(
            icon(&icons::LINK, 12.0)
                .color(theme::accent_icon(k))
                .a11y_hidden(),
        )
        .child(
            text("From Clipboard")
                .font(k.ty.text_xsmall)
                .color(theme::accent_text(k)),
        );

    let close_btn = IconButton::new(&icons::CLOSE)
        .variant(IconButtonVariant::GhostMuted)
        .control_size(ControlSize::Regular)
        .label("Dismiss")
        .shortcut("Esc")
        .on_press(|s: &mut AppState| s.dismiss_clipboard_offer())
        .build(k)
        .key("clipboard-offer-close")
        .press_on_return()
        .press_scale(theme::PRESS_SCALE_CONTROL);

    let top_bar = row()
        .key("clipboard-offer-header")
        .w_full()
        .justify_between()
        .center_y()
        .child(source_pill)
        .child(close_btn);

    let artwork = k.elevate(
        cover_art(s, k, thumb, art_size, art_radius, "clipboard-offer-art"),
        &k.elevation.raised,
    );

    let meta = desktop_meta(k, offer);

    let primary_label = primary_play_label(&offer.target);
    let primary_btn = Button::new(primary_label)
        .variant(ButtonVariant::Submit)
        .control_size(ControlSize::Large)
        .icon(&icons::PLAY)
        .shortcut("↵")
        .show_shortcut()
        .on_press_tx(|s: &mut AppState, tx| s.accept_clipboard_offer_play_now(tx))
        .build(k)
        .key("clipboard-offer-play-now")
        .w_full()
        .h(36.0)
        .radius(10.0)
        .autofocus()
        .default_button()
        .press_on_return()
        .press_scale(theme::PRESS_SCALE_CONTROL);

    let secondary_actions = if is_playlist {
        Button::new(secondary_open_label(&offer.target))
            .variant(ButtonVariant::Neutral)
            .control_size(ControlSize::Regular)
            .icon(&icons::OPEN_ITEM)
            .on_press_tx(|s: &mut AppState, tx| s.accept_clipboard_offer_open_playlist(tx))
            .build(k)
            .key("clipboard-offer-open-playlist")
            .w_full()
            .h(32.0)
            .radius(8.0)
            .press_on_return()
            .press_scale(theme::PRESS_SCALE_CONTROL)
    } else {
        row()
            .key("clipboard-offer-secondary-row")
            .w_full()
            .gap(sp::SM)
            .child(
                Button::new("Play Next")
                    .variant(ButtonVariant::Neutral)
                    .control_size(ControlSize::Regular)
                    .icon(&icons::PLAY_NEXT)
                    .on_press_tx(|s: &mut AppState, tx| s.accept_clipboard_offer_play_next(tx))
                    .build(k)
                    .key("clipboard-offer-play-next")
                    .grow(1.0)
                    .min_w(0.0)
                    .h(32.0)
                    .radius(8.0)
                    .press_on_return()
                    .press_scale(theme::PRESS_SCALE_CONTROL),
            )
            .child(
                Button::new("Add to Queue")
                    .variant(ButtonVariant::Neutral)
                    .control_size(ControlSize::Regular)
                    .icon(&icons::ADD_QUEUE)
                    .on_press_tx(|s: &mut AppState, tx| s.accept_clipboard_offer_add_queue(tx))
                    .build(k)
                    .key("clipboard-offer-add-queue")
                    .grow(1.0)
                    .min_w(0.0)
                    .h(32.0)
                    .radius(8.0)
                    .press_on_return()
                    .press_scale(theme::PRESS_SCALE_CONTROL),
            )
    };

    let dismiss_btn = Button::new("Dismiss")
        .variant(ButtonVariant::GhostMuted)
        .control_size(ControlSize::Regular)
        .trailing(Keybind::new(&["Esc"]).build(k))
        .on_press(|s: &mut AppState| s.dismiss_clipboard_offer())
        .build(k)
        .key("clipboard-offer-dismiss")
        .press_on_return()
        .press_scale(theme::PRESS_SCALE_CONTROL);

    let actions = col()
        .key("clipboard-offer-actions")
        .w_full()
        .items_center()
        .gap(sp::SM)
        .child(primary_btn)
        .child(secondary_actions)
        .child(dismiss_btn);

    let mut body = col()
        .key("clipboard-offer-body")
        .w_full()
        .shrink()
        .min_h(0.0)
        .items_center()
        .gap(section_gap)
        .child(artwork)
        .child(meta)
        .child(actions);
    if vh < 390.0 {
        body = body.scroll(ScrollSpec {
            stick_bottom: false,
        });
    }

    let panel = col()
        .key("clipboard-offer-card")
        .role("dialog")
        .label(dialog_label(offer))
        .w_full()
        .max_w(420.0)
        .shrink()
        .min_h(0.0)
        .padding(card_pad)
        .gap(section_gap)
        .items_center()
        .radius(18.0)
        .fill(k.c.layer_01)
        .border(1.0, k.c.border_base)
        .transition(Transition::scale_anchor(0.96, Vec2::new(1.0, 0.0)))
        .transition_motion(
            Curve::tween(0.18, theme::STRONG_EASE_OUT),
            Curve::tween(0.12, theme::STRONG_EASE_OUT),
        )
        .modal(true, |s: &mut AppState| s.dismiss_clipboard_offer())
        .child(surface_shield())
        .child(top_bar)
        .child(body);

    k.elevate(panel, &k.elevation.overlay)
}

fn tiny_card(s: &AppState, k: &Kit, offer: &ClipboardOfferState, vw: f32, vh: f32) -> El {
    let is_playlist = matches!(offer.target, ClipboardMediaTarget::Playlist { .. });
    let thumb = offer_thumbnail(offer);
    let max_width = (vw - 20.0).clamp(260.0, 420.0);
    let art_size = if vh < 145.0 { 52.0 } else { 60.0 };

    let artwork = k.elevate(
        cover_art(s, k, thumb, art_size, 8.0, "clipboard-offer-art"),
        &k.elevation.raised,
    );

    let close_btn = IconButton::new(&icons::CLOSE)
        .variant(IconButtonVariant::GhostMuted)
        .control_size(ControlSize::Small)
        .label("Dismiss")
        .shortcut("Esc")
        .on_press(|s: &mut AppState| s.dismiss_clipboard_offer())
        .build(k)
        .key("clipboard-offer-close")
        .press_on_return()
        .press_scale(theme::PRESS_SCALE_CONTROL);

    let header_row = row()
        .key("clipboard-offer-tiny-header")
        .w_full()
        .gap(6.0)
        .items_start()
        .child(tiny_meta(k, offer))
        .child(close_btn);

    let play_btn = Button::new("Play")
        .variant(ButtonVariant::Submit)
        .control_size(ControlSize::Regular)
        .icon(&icons::PLAY)
        .on_press_tx(|s: &mut AppState, tx| s.accept_clipboard_offer_play_now(tx))
        .build(k)
        .key("clipboard-offer-play-now")
        .autofocus()
        .default_button()
        .press_on_return()
        .press_scale(theme::PRESS_SCALE_CONTROL);

    let mut action_row = row()
        .key("clipboard-offer-tiny-actions")
        .w_full()
        .gap(6.0)
        .center_y()
        .child(play_btn);

    if is_playlist {
        action_row = action_row.child(
            Button::new("Open")
                .variant(ButtonVariant::Neutral)
                .control_size(ControlSize::Regular)
                .icon(&icons::OPEN_ITEM)
                .on_press_tx(|s: &mut AppState, tx| s.accept_clipboard_offer_open_playlist(tx))
                .build(k)
                .key("clipboard-offer-open-playlist")
                .press_on_return()
                .press_scale(theme::PRESS_SCALE_CONTROL),
        );
    } else {
        action_row = action_row
            .child(
                IconButton::new(&icons::PLAY_NEXT)
                    .variant(IconButtonVariant::Neutral)
                    .control_size(ControlSize::Regular)
                    .label("Play Next")
                    .help("Play Next")
                    .on_press_tx(|s: &mut AppState, tx| s.accept_clipboard_offer_play_next(tx))
                    .build(k)
                    .key("clipboard-offer-play-next")
                    .press_on_return()
                    .press_scale(theme::PRESS_SCALE_CONTROL),
            )
            .child(
                IconButton::new(&icons::ADD_QUEUE)
                    .variant(IconButtonVariant::Neutral)
                    .control_size(ControlSize::Regular)
                    .label("Add to Queue")
                    .help("Add to Queue")
                    .on_press_tx(|s: &mut AppState, tx| s.accept_clipboard_offer_add_queue(tx))
                    .build(k)
                    .key("clipboard-offer-add-queue")
                    .press_on_return()
                    .press_scale(theme::PRESS_SCALE_CONTROL),
            );
    }

    let right_col = col()
        .key("clipboard-offer-tiny-body")
        .grow(1.0)
        .min_w(0.0)
        .gap(6.0)
        .child(header_row)
        .child(action_row);

    let panel = row()
        .key("clipboard-offer-card")
        .role("dialog")
        .label(dialog_label(offer))
        .w_full()
        .max_w(max_width)
        .shrink()
        .min_h(0.0)
        .padding(10.0)
        .gap(10.0)
        .center_y()
        .radius(12.0)
        .fill(k.c.layer_01)
        .border(1.0, k.c.border_base)
        .transition(Transition::scale_anchor(0.96, Vec2::new(1.0, 0.0)))
        .transition_motion(
            Curve::tween(0.18, theme::STRONG_EASE_OUT),
            Curve::tween(0.12, theme::STRONG_EASE_OUT),
        )
        .modal(true, |s: &mut AppState| s.dismiss_clipboard_offer())
        .child(surface_shield())
        .child(artwork)
        .child(right_col);

    k.elevate(panel, &k.elevation.overlay)
}

fn desktop_meta(k: &Kit, offer: &ClipboardOfferState) -> El {
    let mut meta = col()
        .key("clipboard-offer-meta")
        .w_full()
        .items_center()
        .gap(6.0);

    if let Some((title, subtitle)) = resolved_copy(offer) {
        meta = meta.child(
            text(title)
                .key("clipboard-offer-title")
                .font(ty::HEADING)
                .color(k.c.text_base)
                .align(Align::Center)
                .max_lines(2)
                .w_full(),
        );
        if let Some(sub) = subtitle {
            meta = meta.child(
                text(sub)
                    .key("clipboard-offer-subtitle")
                    .font(k.ty.ui)
                    .color(k.c.text_muted)
                    .align(Align::Center)
                    .truncate()
                    .w_full(),
            );
        }
        return meta;
    }

    match &offer.status {
        ClipboardOfferStatus::Loading => {
            let label = loading_label(&offer.target);
            meta.child(
                row()
                    .key("clipboard-offer-loading")
                    .center()
                    .gap(sp::SM)
                    .child(
                        Spinner::new()
                            .size(14.0)
                            .color(theme::accent_icon(k))
                            .build(k),
                    )
                    .child(
                        text(label)
                            .font(k.ty.ui_medium)
                            .color(k.c.text_muted),
                    ),
            )
        }
        ClipboardOfferStatus::Error(err) => {
            meta.child(
                text(fallback_title(&offer.target))
                    .key("clipboard-offer-title")
                    .font(ty::HEADING)
                    .color(k.c.text_base)
                    .align(Align::Center)
                    .w_full(),
            )
            .child(
                text(err.clone())
                    .key("clipboard-offer-error")
                    .font(k.ty.text_xsmall)
                    .color(k.c.danger.fg)
                    .align(Align::Center)
                    .max_lines(2)
                    .w_full(),
            )
        }
        ClipboardOfferStatus::Ready => meta.child(
            text(fallback_title(&offer.target))
                .key("clipboard-offer-title")
                .font(ty::HEADING)
                .color(k.c.text_base)
                .align(Align::Center)
                .w_full(),
        ),
    }
}

fn tiny_meta(k: &Kit, offer: &ClipboardOfferState) -> El {
    let mut meta = col()
        .key("clipboard-offer-tiny-meta")
        .grow(1.0)
        .min_w(0.0)
        .gap(2.0);

    if let Some((title, subtitle)) = resolved_copy(offer) {
        meta = meta.child(
            text(title)
                .key("clipboard-offer-title")
                .font(k.ty.ui_medium)
                .color(k.c.text_base)
                .truncate()
                .w_full(),
        );
        if let Some(sub) = subtitle {
            meta = meta.child(
                text(sub)
                    .key("clipboard-offer-subtitle")
                    .font(k.ty.text_xsmall)
                    .color(k.c.text_muted)
                    .truncate()
                    .w_full(),
            );
        }
        return meta;
    }

    match &offer.status {
        ClipboardOfferStatus::Loading => {
            let label = loading_label(&offer.target);
            meta.child(
                row()
                    .key("clipboard-offer-loading")
                    .center_y()
                    .gap(6.0)
                    .child(
                        Spinner::new()
                            .size(12.0)
                            .color(theme::accent_icon(k))
                            .build(k),
                    )
                    .child(
                        text(label)
                            .font(k.ty.ui_medium)
                            .color(k.c.text_muted)
                            .truncate(),
                    ),
            )
            .child(
                text("From Clipboard")
                    .font(k.ty.text_xsmall)
                    .color(theme::accent_text(k))
                    .truncate(),
            )
        }
        ClipboardOfferStatus::Error(err) => meta
            .child(
                text(fallback_title(&offer.target))
                    .key("clipboard-offer-title")
                    .font(k.ty.ui_medium)
                    .color(k.c.text_base)
                    .truncate()
                    .w_full(),
            )
            .child(
                text(err.clone())
                    .key("clipboard-offer-error")
                    .font(k.ty.text_xsmall)
                    .color(k.c.danger.fg)
                    .truncate()
                    .w_full(),
            ),
        ClipboardOfferStatus::Ready => meta
            .child(
                text(fallback_title(&offer.target))
                    .key("clipboard-offer-title")
                    .font(k.ty.ui_medium)
                    .color(k.c.text_base)
                    .truncate()
                    .w_full(),
            )
            .child(
                text("From Clipboard")
                    .font(k.ty.text_xsmall)
                    .color(theme::accent_text(k))
                    .truncate(),
            ),
    }
}

fn surface_shield() -> El {
    el().key("clipboard-offer-shield")
        .role("none")
        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
        .a11y_hidden()
        .focusable(false)
        .preserve_focus_on_press(true)
        .on_press_tx_any(|tx| tx.live_only())
}

fn offer_thumbnail(offer: &ClipboardOfferState) -> Option<&str> {
    match &offer.target {
        ClipboardMediaTarget::Track { .. } => {
            offer.track.as_ref().and_then(|t| t.thumbnail_url.as_deref())
        }
        ClipboardMediaTarget::Playlist { .. } => offer.playlist.as_ref().and_then(|p| {
            p.thumbnail_url
                .as_deref()
                .or_else(|| p.tracks.first().and_then(|t| t.thumbnail_url.as_deref()))
        }),
    }
}

fn resolved_copy(offer: &ClipboardOfferState) -> Option<(String, Option<String>)> {
    match &offer.target {
        ClipboardMediaTarget::Track { .. } => {
            let track = offer.track.as_ref()?;
            let title = if track.title.trim().is_empty() {
                fallback_title(&offer.target).to_string()
            } else {
                track.title.clone()
            };
            let artist = track.artist.trim();
            let has_duration = track
                .duration_text
                .as_deref()
                .is_some_and(|d| !d.trim().is_empty())
                || track.duration_secs.is_some();
            let subtitle = match (!artist.is_empty(), has_duration) {
                (true, true) => Some(format!("{artist} · {}", track.display_duration())),
                (true, false) => Some(artist.to_string()),
                (false, true) => Some(track.display_duration()),
                (false, false) => None,
            };
            Some((title, subtitle))
        }
        ClipboardMediaTarget::Playlist { .. } => {
            let playlist = offer.playlist.as_ref()?;
            let title = if playlist.title.trim().is_empty() {
                fallback_title(&offer.target).to_string()
            } else {
                playlist.title.clone()
            };
            let sub = playlist.subtitle.trim();
            let count = match playlist.tracks.len() {
                0 => None,
                1 => Some("1 track".to_string()),
                n => Some(format!("{n} tracks")),
            };
            let subtitle = match (!sub.is_empty(), count) {
                (true, Some(c)) => Some(format!("{sub} · {c}")),
                (true, None) => Some(sub.to_string()),
                (false, Some(c)) => Some(c),
                (false, None) => None,
            };
            Some((title, subtitle))
        }
    }
}

fn fallback_title(target: &ClipboardMediaTarget) -> &'static str {
    match target {
        ClipboardMediaTarget::Track {
            provider: MusicProvider::YouTubeMusic,
            ..
        } => "YouTube Track",
        ClipboardMediaTarget::Track {
            provider: MusicProvider::Spotify,
            ..
        } => "Spotify Track",
        ClipboardMediaTarget::Playlist {
            provider: MusicProvider::YouTubeMusic,
            kind,
            ..
        } => match kind {
            BrowseKind::Album => "YouTube Album",
            BrowseKind::Artist => "YouTube Artist",
            BrowseKind::Playlist => "YouTube Playlist",
        },
        ClipboardMediaTarget::Playlist {
            provider: MusicProvider::Spotify,
            kind,
            ..
        } => match kind {
            BrowseKind::Album => "Spotify Album",
            BrowseKind::Artist => "Spotify Artist",
            BrowseKind::Playlist => "Spotify Playlist",
        },
    }
}

fn loading_label(target: &ClipboardMediaTarget) -> &'static str {
    match target {
        ClipboardMediaTarget::Track { .. } => "Loading track...",
        ClipboardMediaTarget::Playlist { kind, .. } => match kind {
            BrowseKind::Album => "Loading album...",
            BrowseKind::Artist => "Loading artist...",
            BrowseKind::Playlist => "Loading playlist...",
        },
    }
}

fn primary_play_label(target: &ClipboardMediaTarget) -> &'static str {
    match target {
        ClipboardMediaTarget::Track { .. } => "Play Now",
        ClipboardMediaTarget::Playlist { kind, .. } => match kind {
            BrowseKind::Album => "Play Album",
            BrowseKind::Artist => "Play Artist",
            BrowseKind::Playlist => "Play Playlist",
        },
    }
}

fn secondary_open_label(target: &ClipboardMediaTarget) -> &'static str {
    match target {
        ClipboardMediaTarget::Track { .. } => "Open",
        ClipboardMediaTarget::Playlist { kind, .. } => match kind {
            BrowseKind::Album => "Open Album",
            BrowseKind::Artist => "Open Artist",
            BrowseKind::Playlist => "Open Playlist",
        },
    }
}

fn dialog_label(offer: &ClipboardOfferState) -> String {
    if let Some((title, _)) = resolved_copy(offer) {
        format!("From Clipboard: {title}")
    } else {
        "From Clipboard".to_string()
    }
}
