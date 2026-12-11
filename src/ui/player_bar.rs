use rune::{
    Align, Curve, Cursor, Cx, Direction, El, GridTrack, Icon, TextStyle, col, el, icon, row, text,
};
use rune_kit::{ControlSize, IconButton, IconButtonVariant, Kit, LinkVariant, Slider, Spinner};

use crate::models::{ContextMenuTarget, NavTab, PlaybackStatus, ShareTarget, Track, format_seconds};
use crate::state::{AppState, RepeatMode};
use crate::theme::{self, icons, sp, ty};
use crate::ui::views::{cover_art, inline_nav_link_tx};

#[allow(clippy::too_many_arguments)]
fn slider_with_hover_thumb(
    k: &Kit,
    key: &'static str,
    slider: El,
    frac: f32,
    hit_h: f32,
    thumb_d: f32,
    force_visible: bool,
    disabled: bool,
    width: Option<f32>,
) -> El {
    let frac = frac.clamp(0.0, 1.0);
    let fade = Curve::tween(0.10, theme::STRONG_EASE_OUT);

    let mut container = el()
        .key(key)
        .h(hit_h)
        .hover_group()
        .hover_motion(fade, fade);
    container = match width {
        Some(w) => container.w(w),
        None => container.w_full().min_w(0.0),
    };
    container = container.child(slider);

    if !disabled {
        let lead_share = frac * 2.0;
        let trail_share = (1.0 - frac).max(0.0) * 2.0;
        let thumb_y = (hit_h - thumb_d) * 0.5;
        let mut thumb = k.elevate(
            el().key("thumb")
                .grid_place(1, 1, 0, 1)
                .size(thumb_d, thumb_d)
                .mt(thumb_y)
                .radius(thumb_d * 0.5)
                .fill(k.c.text_base)
                .a11y_hidden(),
            &k.elevation.knob,
        );
        if force_visible {
            thumb = thumb.opacity(1.0);
        } else {
            thumb = thumb.group_opacity(0.0, 1.0);
        }

        let thumb_layer = el()
            .key("thumb-layer")
            .pin(Some(-thumb_d * 0.5), Some(0.0), Some(-thumb_d * 0.5), Some(0.0))
            .grid_columns(&[
                GridTrack::new(0.0, lead_share),
                GridTrack::fixed(thumb_d),
                GridTrack::new(0.0, trail_share),
            ])
            .inert()
            .a11y_hidden()
            .child(thumb);

        container = container.child(thumb_layer);
    }

    container
}

fn mode_toggle_button(
    k: &Kit,
    key: &'static str,
    ic: &'static Icon,
    label: &'static str,
    help: &'static str,
    active: bool,
    on_press: impl Fn(&mut AppState) + 'static,
) -> El {
    let icon_color = if active {
        k.c.text_base
    } else {
        k.c.icon_muted
    };
    let btn = IconButton::from_el(icon(ic, 15.0).color(icon_color))
        .variant(IconButtonVariant::GhostMuted)
        .control_size(ControlSize::Large)
        .label(label)
        .help(help)
        .pressed(active)
        .on_press_tx(move |s: &mut AppState, tx| {
            tx.instant();
            on_press(s);
        })
        .build(k)
        .key(key)
        .press_scale(theme::PRESS_SCALE_CONTROL);

    let mut wrap = el().key(format!("{key}-wrap")).size(28.0, 28.0).child(btn);
    if active {
        wrap = wrap.child(
            el().key(format!("{key}-dot"))
                .pin(Some(12.5), None, None, Some(1.0))
                .size(3.0, 3.0)
                .radius(1.5)
                .fill(k.c.text_base)
                .inert()
                .a11y_hidden(),
        );
    }
    wrap
}

fn track_like_button(
    s: &AppState,
    k: &Kit,
    track: &Track,
    key: &'static str,
    control_size: ControlSize,
    icon_size: f32,
    is_mini: bool,
) -> El {
    let is_liked = s.is_track_liked_for(track.provider, &track.video_id, track.is_liked);
    let provider = track.provider;
    let video_id = track.video_id.clone();
    let heart_icon = if is_liked {
        &icons::HEART_FILLED
    } else {
        &icons::HEART
    };
    let heart_color = if is_liked {
        theme::accent_icon(k)
    } else {
        k.c.icon_muted
    };
    let mut btn = IconButton::from_el(icon(heart_icon, icon_size).color(heart_color))
        .variant(IconButtonVariant::GhostMuted)
        .control_size(control_size)
        .label(if is_liked {
            "Unlike track"
        } else {
            "Like track"
        })
        .help(if is_liked {
            "Remove from Liked Songs"
        } else {
            "Add to Liked Songs"
        })
        .on_press(move |s: &mut AppState| {
            s.toggle_like_track_for(provider, video_id.clone(), is_liked);
        })
        .build(k)
        .key(key)
        .shrink_by(0.0)
        .checked(is_liked)
        .press_scale(theme::PRESS_SCALE_CONTROL);
    if is_mini {
        btn = btn.no_window_drag();
    }
    btn
}

fn now_playing_meta(
    k: &Kit,
    track: &Track,
    meta_key: &'static str,
    title_key: &'static str,
    artist_key: &'static str,
    gap: f32,
    is_mini: bool,
) -> El {
    let title_el = if let Some(album) = track
        .album
        .as_deref()
        .map(str::trim)
        .filter(|a| !a.is_empty())
    {
        let track_album = track.clone();
        let mut link = inline_nav_link_tx(
            k,
            title_key,
            track.title.clone(),
            LinkVariant::Neutral,
            k.ty.ui_medium,
            Some(format!("Go to album: {album}")),
            move |s: &mut AppState, tx| {
                tx.instant();
                if is_mini {
                    tx.resize_window((1080.0, 740.0));
                }
                s.open_album_for_track(&track_album);
            },
        )
        .dir(Direction::Ltr);
        if is_mini {
            link = link.no_window_drag();
        }
        row()
            .key(format!("{title_key}-row"))
            .min_w(0.0)
            .dir(Direction::Ltr)
            .child(link)
    } else {
        text(track.title.clone())
            .key(title_key)
            .font(k.ty.ui_medium)
            .color(k.c.text_base)
            .dir(Direction::Ltr)
            .align(Align::Start)
            .truncate()
            .min_w(0.0)
    };

    let artist_el = if !track.artist.trim().is_empty() {
        let track_artist = track.clone();
        let mut link = inline_nav_link_tx(
            k,
            artist_key,
            track.artist.clone(),
            LinkVariant::Muted,
            k.ty.text_xsmall,
            None,
            move |s: &mut AppState, tx| {
                tx.instant();
                if is_mini {
                    tx.resize_window((1080.0, 740.0));
                }
                s.open_artist_for_track(&track_artist);
            },
        )
        .dir(Direction::Ltr);
        if is_mini {
            link = link.no_window_drag();
        }
        row()
            .key(format!("{artist_key}-row"))
            .min_w(0.0)
            .dir(Direction::Ltr)
            .child(link)
    } else {
        text(track.artist.clone())
            .key(artist_key)
            .font(k.ty.text_xsmall)
            .color(k.c.text_muted)
            .dir(Direction::Ltr)
            .align(Align::Start)
            .truncate()
            .min_w(0.0)
    };

    col()
        .key(meta_key)
        .shrink()
        .min_w(0.0)
        .dir(Direction::Ltr)
        .gap(gap)
        .child(title_el)
        .child(artist_el)
}

pub fn player_bar(s: &AppState, k: &Kit, viewport: (f32, f32), overlays: &mut Vec<El>) -> El {
    let viewport_w = viewport.0;
    if viewport_w < 460.0 {
        return compact_player_bar(s, k, viewport, overlays);
    }

    // Docked bar: only used by the compact (< 720pt) shell; wider windows float the capsule.
    row()
        .key("player-bar")
        .w_full()
        .h(84.0)
        .px(14.0)
        .gap(10.0)
        .center_y()
        .fill(k.c.bg_deep)
        .border_sides([1.0, 0.0, 0.0, 0.0], k.c.border_muted)
        .child(left_now_playing(s, k, viewport_w, false))
        .child(center_transport(s, k, viewport_w, false))
        .child(right_controls(s, k, viewport, viewport_w, false, overlays))
}

/// Layer 2 floating player capsule, centered at the bottom of the desktop stage.
///
/// `dock_w` is the capsule's laid-out width; the left/center/right zones pick their
/// breakpoints from it (not the window), while the anchored EQ and Audio Outputs popovers
/// still size themselves from the window `viewport`.
pub fn floating_player(
    s: &AppState,
    k: &Kit,
    viewport: (f32, f32),
    dock_w: f32,
    overlays: &mut Vec<El>,
) -> El {
    let tight = dock_w < FLOATING_TIGHT_W;
    // Material: one surface step with the kit's `raised` elevation (see below); no extra border.
    let bar = row()
        .key("player-bar")
        .w(dock_w)
        .h(crate::ui::DOCK_H)
        // Take pointer and wheel input over the whole capsule so presses and scrolls in its
        // gaps don't fall through to the rows scrolling underneath.
        .hit()
        .px(crate::ui::DOCK_PAD)
        .py(crate::ui::DOCK_PAD)
        .gap(if tight { 12.0 } else { 16.0 })
        .center_y()
        .radius(crate::ui::DOCK_R)
        .fill(theme::floating_fill(k))
        .child(left_now_playing(s, k, dock_w, true))
        .child(center_transport(s, k, dock_w, true))
        .child(right_controls(s, k, viewport, dock_w, true, overlays));
    // The capsule floats over page content with no fade around it, so it keeps a crisp edge
    // (catchlight and ring) and only the small `raised` drops, never a smudge over artwork.
    theme::elevate(k, bar, &k.elevation.raised)
}

/// Below this capsule width the floating player tightens its group gaps.
const FLOATING_TIGHT_W: f32 = 560.0;
/// The capsule shows its small volume slider from this width up.
const FLOATING_VOLUME_SLIDER_W: f32 = 600.0;

fn compact_player_bar(s: &AppState, k: &Kit, viewport: (f32, f32), overlays: &mut Vec<El>) -> El {
    let is_playing = s.playback.status == PlaybackStatus::Playing;
    let is_buffering = s.playback.status == PlaybackStatus::Buffering;
    let has_track = s.current_track().is_some();

    let now_playing = if let Some(track) = s.current_track() {
        let art = k.elevate(
            cover_art(
                s,
                k,
                track.thumbnail_url.as_deref(),
                40.0,
                k.radius.md,
                "player-art",
            ),
            &k.elevation.raised,
        );
        let meta = now_playing_meta(
            k,
            track,
            "player-meta",
            "player-title",
            "player-artist",
            1.0,
            false,
        );

        let mut meta_and_like = row()
            .key("player-meta-like")
            .shrink()
            .min_w(0.0)
            .center_y()
            .gap(8.0)
            .child(meta);

        if viewport.0 >= 340.0 && (s.is_provider_authenticated(track.provider) || s.is_demo_scene) {
            meta_and_like = meta_and_like.child(track_like_button(
                s,
                k,
                track,
                "player-like",
                ControlSize::Small,
                14.0,
                false,
            ));
        }

        let ctx_target = ContextMenuTarget::Track {
            track: track.clone(),
            queue_index: None,
            playlist_browse_id: None,
        };
        let share_target = ShareTarget::from_track(track);
        let slot_key = format!("player-now-hover-{}-{}", track.provider.id(), track.video_id);
        let slot_for_hover = slot_key.clone();

        row()
            .key(slot_key)
            .grow(1.0)
            .min_w(0.0)
            .center_y()
            .justify_start()
            .gap(sp::SM)
            .child(art)
            .child(meta_and_like)
            .on_secondary_press(move |s: &mut AppState, point, tx| {
                tx.instant();
                s.open_context_menu(ctx_target.clone(), point);
            })
            .on_hover_change(move |s: &mut AppState, inside, tx| {
                tx.live_only();
                s.set_hovered_share_target(slot_for_hover.clone(), share_target.clone(), inside);
            })
    } else {
        let placeholder_art = cover_art(s, k, None, 40.0, k.radius.md, "player-art-empty");
        let meta = col()
            .key("player-meta-empty")
            .grow(1.0)
            .min_w(0.0)
            .gap(1.0)
            .child(
                text("Nothing playing")
                    .font(k.ty.ui_medium)
                    .color(k.c.text_muted)
                    .dir(Direction::Ltr)
                    .align(Align::Start)
                    .truncate(),
            )
            .child(
                text("Select a track")
                    .font(k.ty.text_xsmall)
                    .color(k.c.text_faint)
                    .dir(Direction::Ltr)
                    .align(Align::Start)
                    .truncate(),
            );
        row()
            .key("player-now-empty")
            .grow(1.0)
            .min_w(0.0)
            .center_y()
            .gap(sp::SM)
            .child(placeholder_art)
            .child(meta)
    };

    let prev_btn = IconButton::new(&icons::PREV)
        .variant(IconButtonVariant::Ghost)
        .control_size(ControlSize::Small)
        .label("Previous track")
        .help("Previous")
        .shortcut("cmd+left")
        .disabled(!has_track)
        .on_press(|s: &mut AppState| s.prev_track())
        .build(k)
        .key("transport-prev")
        .press_scale(theme::PRESS_SCALE_CONTROL);

    let play_bg = k.c.bg_icon_button_contrast;
    let play_ink = k.c.submit_icon;
    let play_glyph = if is_buffering {
        Spinner::new().size(13.0).color(play_ink).build(k)
    } else if is_playing {
        icon(&icons::PAUSE, 14.0).color(play_ink).a11y_hidden()
    } else {
        icon(&icons::PLAY, 14.0).color(play_ink).a11y_hidden()
    };

    let mut play_core = el()
        .key("transport-play-pause")
        .role("button")
        .label(if is_playing { "Pause" } else { "Play" })
        .help(if is_playing {
            "Pause  Space"
        } else {
            "Play  Space"
        })
        .shortcut_hint("Space")
        .focusable(has_track)
        .press_on_return()
        .disabled(!has_track)
        .size(30.0, 30.0)
        .radius(15.0)
        .center()
        .fill(play_bg)
        .child(play_glyph);

    if has_track {
        play_core = k
            .interactive_with(
                play_core,
                k.on(k.c.submit_hover, play_bg),
                k.on(k.c.contrast_pressed, play_bg),
            )
            .press_scale(theme::PRESS_SCALE_CONTROL)
            .cursor(Cursor::Pointer)
            .on_press(|s: &mut AppState| s.toggle_play_pause());
    }

    let play_btn = k.disabled_dim(
        k.elevate(k.focus_ring(play_core, 2.0, 2.0), &k.elevation.button_contrast),
        !has_track,
    );

    let next_btn = IconButton::new(&icons::NEXT)
        .variant(IconButtonVariant::Ghost)
        .control_size(ControlSize::Small)
        .label("Next track")
        .help("Next")
        .shortcut("cmd+right")
        .disabled(!s.has_next_track())
        .on_press(|s: &mut AppState| s.next_track())
        .build(k)
        .key("transport-next")
        .press_scale(theme::PRESS_SCALE_CONTROL);

    let eq_active = s.eq.enabled || s.eq_panel_open;
    let eq_color = if eq_active {
        theme::accent_icon(k)
    } else {
        k.c.icon_muted
    };
    let eq_trigger = IconButton::from_el(icon(&icons::EQUALIZER, 14.0).color(eq_color))
        .variant(IconButtonVariant::GhostMuted)
        .control_size(ControlSize::Small)
        .label("Equalizer")
        .help("Equalizer")
        .shortcut("cmd+e")
        .pressed(eq_active)
        .on_press_tx(|s: &mut AppState, tx| {
            s.toggle_eq_panel(tx);
        })
        .build(k)
        .key("player-eq-toggle")
        .press_scale(theme::PRESS_SCALE_CONTROL);
    let eq_btn = crate::ui::eq_panel::popover(s, k, viewport, eq_trigger, overlays);

    let speakers_trigger = speakers_toggle_button(s, k, true);
    let speakers_btn =
        crate::ui::speaker_picker::popover(s, k, viewport, speakers_trigger, overlays);

    let actions = row()
        .key("transport-buttons")
        .center_y()
        .gap(2.0)
        .child(prev_btn)
        .child(play_btn)
        .child(next_btn)
        .child(eq_btn)
        .child(speakers_btn);

    let top_row = row()
        .key("player-compact-top")
        .w_full()
        .center_y()
        .gap(sp::SM)
        .child(now_playing)
        .child(actions);

    let duration = s.effective_duration();
    let shown_pos = s
        .scrub_preview_secs
        .unwrap_or(s.playback.position_secs)
        .clamp(0.0, duration.max(0.0));
    let elapsed_label = if has_track {
        format_seconds(shown_pos)
    } else {
        "0:00".to_string()
    };
    let duration_label = if duration > 0.0 {
        format_seconds(duration)
    } else {
        "--:--".to_string()
    };

    let scrub_kit = theme::slider_kit(k);
    let dur_f32 = duration.max(1.0) as f32;
    let scrub_frac = if duration > 0.0 {
        (shown_pos / duration).clamp(0.0, 1.0) as f32
    } else {
        0.0
    };
    let scrub_slider = Slider::new("player-scrub", shown_pos as f32)
        .range(0.0..=dur_f32)
        .knobless()
        .fill()
        .control_size(ControlSize::Small)
        .label("Playback position")
        .hide_label()
        .value_text(format!("{elapsed_label} of {duration_label}"))
        .keyboard_step(5.0)
        .disabled(duration <= 0.0)
        .on_change(|s: &mut AppState, val, done| {
            if done {
                s.seek_to(f64::from(val));
            } else {
                s.scrub_preview_secs = Some(f64::from(val));
            }
        })
        .on_cancel(|s: &mut AppState| {
            s.scrub_preview_secs = None;
        })
        .build(&scrub_kit);

    let scrub_bar = slider_with_hover_thumb(
        k,
        "player-scrub-wrap",
        scrub_slider,
        scrub_frac,
        20.0,
        10.0,
        s.scrub_preview_secs.is_some(),
        duration <= 0.0,
        None,
    );

    let time_font = ty::mono_time(k);
    let timeline = row()
        .key("transport-timeline")
        .w_full()
        .center_y()
        .gap(6.0)
        .child(
            text(elapsed_label)
                .key("time-elapsed")
                .w(38.0)
                .align(Align::End)
                .font(time_font)
                .color(k.c.text_muted)
                .single_line(),
        )
        .child(
            el().key("scrub-slot")
                .grow(1.0)
                .min_w(60.0)
                .child(scrub_bar),
        )
        .child(
            text(duration_label)
                .key("time-duration")
                .w(38.0)
                .align(Align::Start)
                .font(time_font)
                .color(k.c.text_muted)
                .single_line(),
        );

    col()
        .key("player-bar")
        .w_full()
        .h(96.0)
        .px(12.0)
        .py(10.0)
        .justify_between()
        .fill(k.c.bg_deep)
        .border_sides([1.0, 0.0, 0.0, 0.0], k.c.border_muted)
        .child(top_row)
        .child(timeline)
}

pub fn mini_player(
    s: &AppState,
    cx: &mut Cx<AppState>,
    k: &Kit,
    viewport: (f32, f32),
    overlays: &mut Vec<El>,
) -> El {
    let (vw, vh) = viewport;
    let insets = cx.chrome_insets();
    let is_ultra_short = vh < 140.0;
    let top_h = if is_ultra_short {
        32.0
    } else {
        insets.height.clamp(36.0, 44.0)
    };
    let tl_left = cx.titlebar_inset().max(insets.leading).max(76.0);
    let side_pad = if vw < 330.0 { 10.0 } else { 14.0 };
    let row_gap = if vw < 330.0 { 8.0 } else { 10.0 };
    let art_sz = if vh < 138.0 { 44.0 } else { 52.0 };
    let bottom_pb = if vh < 138.0 { 8.0 } else { 12.0 };

    let eq_active = s.eq.enabled || s.eq_panel_open;
    let eq_color = if eq_active {
        theme::accent_icon(k)
    } else {
        k.c.icon_muted
    };
    let eq_trigger = IconButton::from_el(icon(&icons::EQUALIZER, 14.0).color(eq_color))
        .variant(IconButtonVariant::GhostMuted)
        .control_size(ControlSize::Small)
        .label("Equalizer")
        .help("Equalizer")
        .shortcut("cmd+e")
        .pressed(eq_active)
        .on_press_tx(|s: &mut AppState, tx| {
            s.toggle_eq_panel(tx);
        })
        .build(k)
        .key("mini-eq-toggle")
        .press_scale(theme::PRESS_SCALE_CONTROL);
    let eq_btn = crate::ui::eq_panel::popover(s, k, viewport, eq_trigger, overlays);

    let speakers_trigger = speakers_toggle_button(s, k, true);
    let speakers_btn =
        crate::ui::speaker_picker::popover(s, k, viewport, speakers_trigger, overlays);

    let effective_vol = if s.playback.is_muted {
        0.0
    } else {
        s.playback.volume.clamp(0.0, 1.0)
    };
    let is_silent = s.playback.is_muted || effective_vol <= 0.001;

    let mute_btn = IconButton::new(if is_silent {
        &icons::VOLUME_MUTE
    } else {
        &icons::VOLUME
    })
    .variant(IconButtonVariant::GhostMuted)
    .control_size(ControlSize::Small)
    .label(if is_silent { "Unmute" } else { "Mute" })
    .help(if is_silent { "Unmute" } else { "Mute" })
    .shortcut("M")
    .pressed(is_silent)
    .on_press(|s: &mut AppState| s.toggle_mute())
    .build(k)
    .key("mini-mute")
    .press_scale(theme::PRESS_SCALE_CONTROL);

    let mut top_controls = row()
        .key("mini-top-controls")
        .center_y()
        .pr(10.0)
        .gap(2.0)
        .no_window_drag()
        .child(eq_btn)
        .child(speakers_btn)
        .child(mute_btn);

    if vw >= 420.0 {
        let vol_kit = theme::neutral_slider_kit(k);
        let vol_pct = (effective_vol * 100.0).round() as u32;
        let vol_slider = Slider::new("mini-volume", effective_vol)
            .range(0.0..=1.0)
            .knobless()
            .width(64.0)
            .control_size(ControlSize::Mini)
            .label("Volume")
            .hide_label()
            .value_text(format!("{vol_pct}%"))
            .keyboard_step(0.05)
            .on_change(|s: &mut AppState, val, _done| {
                s.set_volume(val);
            })
            .build(&vol_kit);
        let vol_bar = slider_with_hover_thumb(
            k,
            "mini-volume-wrap",
            vol_slider,
            effective_vol,
            16.0,
            10.0,
            false,
            false,
            Some(64.0),
        );
        top_controls = top_controls.child(el().pl(2.0).child(vol_bar));
    }

    let mut top_bar = row()
        .key("mini-top-bar")
        .w_full()
        .h(top_h)
        .center_y()
        .window_drag();
    if is_ultra_short {
        top_bar = top_bar.pt(2.0);
    }
    let top_bar = top_bar
        .child(el().key("mini-tl-spacer").w(tl_left).h_full().window_drag())
        .child(
            el().key("mini-drag-spacer")
                .grow(1.0)
                .min_w(0.0)
                .h_full()
                .window_drag(),
        )
        .child(top_controls);

    let now_playing = if let Some(track) = s.current_track() {
        let art = k.elevate(
            cover_art(s, k, track.thumbnail_url.as_deref(), art_sz, 8.0, "mini-art"),
            &k.elevation.raised,
        );
        let meta = now_playing_meta(
            k,
            track,
            "mini-meta",
            "mini-title",
            "mini-artist",
            2.0,
            true,
        );

        let mut meta_and_like = row()
            .key("mini-meta-like")
            .shrink()
            .min_w(0.0)
            .center_y()
            .gap(8.0)
            .child(meta);

        if vw >= 330.0 && (s.is_provider_authenticated(track.provider) || s.is_demo_scene) {
            meta_and_like = meta_and_like.child(track_like_button(
                s,
                k,
                track,
                "mini-like",
                ControlSize::Small,
                14.0,
                true,
            ));
        }

        let ctx_target = ContextMenuTarget::Track {
            track: track.clone(),
            queue_index: None,
            playlist_browse_id: None,
        };
        let share_target = ShareTarget::from_track(track);
        let slot_key = format!("mini-now-hover-{}-{}", track.provider.id(), track.video_id);
        let slot_for_hover = slot_key.clone();

        row()
            .key(slot_key)
            .grow(1.0)
            .min_w(0.0)
            .center_y()
            .justify_start()
            .gap(row_gap)
            .child(art)
            .child(meta_and_like)
            .on_secondary_press(move |s: &mut AppState, point, tx| {
                tx.instant();
                s.open_context_menu(ctx_target.clone(), point);
            })
            .on_hover_change(move |s: &mut AppState, inside, tx| {
                tx.live_only();
                s.set_hovered_share_target(slot_for_hover.clone(), share_target.clone(), inside);
            })
    } else {
        let placeholder_art = cover_art(s, k, None, art_sz, 8.0, "mini-art-empty");
        let meta = col()
            .key("mini-meta-empty")
            .grow(1.0)
            .min_w(0.0)
            .gap(2.0)
            .child(
                text("Nothing playing")
                    .font(k.ty.ui_medium)
                    .color(k.c.text_muted)
                    .dir(Direction::Ltr)
                    .align(Align::Start)
                    .truncate(),
            )
            .child(
                text("Select a track")
                    .font(k.ty.text_xsmall)
                    .color(k.c.text_faint)
                    .dir(Direction::Ltr)
                    .align(Align::Start)
                    .truncate(),
            );
        row()
            .key("mini-now-empty")
            .grow(1.0)
            .min_w(0.0)
            .center_y()
            .gap(row_gap)
            .child(placeholder_art)
            .child(meta)
    };

    let is_playing = s.playback.status == PlaybackStatus::Playing;
    let is_buffering = s.playback.status == PlaybackStatus::Buffering;
    let has_track = s.current_track().is_some();

    let prev_btn = IconButton::new(&icons::PREV)
        .variant(IconButtonVariant::Ghost)
        .control_size(ControlSize::Small)
        .label("Previous track")
        .help("Previous")
        .shortcut("cmd+left")
        .disabled(!has_track)
        .on_press(|s: &mut AppState| s.prev_track())
        .build(k)
        .key("mini-prev")
        .press_scale(theme::PRESS_SCALE_CONTROL);

    let play_bg = k.c.bg_icon_button_contrast;
    let play_ink = k.c.submit_icon;
    let play_glyph = if is_buffering {
        Spinner::new().size(13.0).color(play_ink).build(k)
    } else if is_playing {
        icon(&icons::PAUSE, 14.0).color(play_ink).a11y_hidden()
    } else {
        icon(&icons::PLAY, 14.0).color(play_ink).a11y_hidden()
    };

    let mut play_core = el()
        .key("mini-play-pause")
        .role("button")
        .label(if is_playing { "Pause" } else { "Play" })
        .help(if is_playing { "Pause  Space" } else { "Play  Space" })
        .shortcut_hint("Space")
        .focusable(has_track)
        .press_on_return()
        .disabled(!has_track)
        .size(32.0, 32.0)
        .radius(16.0)
        .center()
        .fill(play_bg)
        .child(play_glyph);

    if has_track {
        play_core = k
            .interactive_with(
                play_core,
                k.on(k.c.submit_hover, play_bg),
                k.on(k.c.contrast_pressed, play_bg),
            )
            .press_scale(theme::PRESS_SCALE_CONTROL)
            .cursor(Cursor::Pointer)
            .on_press(|s: &mut AppState| s.toggle_play_pause());
    }

    let play_btn = k.disabled_dim(
        k.elevate(k.focus_ring(play_core, 2.0, 2.0), &k.elevation.button_contrast),
        !has_track,
    );

    let next_btn = IconButton::new(&icons::NEXT)
        .variant(IconButtonVariant::Ghost)
        .control_size(ControlSize::Small)
        .label("Next track")
        .help("Next")
        .shortcut("cmd+right")
        .disabled(!s.has_next_track())
        .on_press(|s: &mut AppState| s.next_track())
        .build(k)
        .key("mini-next")
        .press_scale(theme::PRESS_SCALE_CONTROL);

    let transport = row()
        .key("mini-transport")
        .center_y()
        .gap(if vw < 330.0 { 2.0 } else { 4.0 })
        .child(prev_btn)
        .child(play_btn)
        .child(next_btn);

    let middle_row = row()
        .key("mini-main")
        .grow(1.0)
        .min_h(0.0)
        .w_full()
        .px(side_pad)
        .gap(row_gap)
        .center_y()
        .child(now_playing)
        .child(transport);

    let duration = s.effective_duration();
    let shown_pos = s
        .scrub_preview_secs
        .unwrap_or(s.playback.position_secs)
        .clamp(0.0, duration.max(0.0));
    let elapsed_label = if has_track {
        format_seconds(shown_pos)
    } else {
        "0:00".to_string()
    };
    let duration_label = if duration > 0.0 {
        format_seconds(duration)
    } else {
        "--:--".to_string()
    };

    let scrub_kit = theme::slider_kit(k);
    let dur_f32 = duration.max(1.0) as f32;
    let scrub_frac = if duration > 0.0 {
        (shown_pos / duration).clamp(0.0, 1.0) as f32
    } else {
        0.0
    };
    let scrub_slider = Slider::new("mini-scrub", shown_pos as f32)
        .range(0.0..=dur_f32)
        .knobless()
        .fill()
        .control_size(ControlSize::Small)
        .label("Playback position")
        .hide_label()
        .value_text(format!("{elapsed_label} of {duration_label}"))
        .keyboard_step(5.0)
        .disabled(duration <= 0.0)
        .on_change(|s: &mut AppState, val, done| {
            if done {
                s.seek_to(f64::from(val));
            } else {
                s.scrub_preview_secs = Some(f64::from(val));
            }
        })
        .on_cancel(|s: &mut AppState| {
            s.scrub_preview_secs = None;
        })
        .build(&scrub_kit);

    let scrub_bar = slider_with_hover_thumb(
        k,
        "mini-scrub-wrap",
        scrub_slider,
        scrub_frac,
        20.0,
        10.0,
        s.scrub_preview_secs.is_some(),
        duration <= 0.0,
        None,
    );

    let time_font = ty::mono_time(k);
    let timeline = row()
        .key("mini-timeline")
        .w_full()
        .px(side_pad)
        .pb(bottom_pb)
        .gap(8.0)
        .center_y()
        .child(
            text(elapsed_label)
                .key("mini-time-elapsed")
                .w(38.0)
                .align(Align::End)
                .font(time_font)
                .color(k.c.text_muted)
                .single_line(),
        )
        .child(
            el().key("mini-scrub-slot")
                .grow(1.0)
                .min_w(60.0)
                .child(scrub_bar),
        )
        .child(
            text(duration_label)
                .key("mini-time-duration")
                .w(38.0)
                .align(Align::Start)
                .font(time_font)
                .color(k.c.text_muted)
                .single_line(),
        );

    col()
        .key("mini-player")
        .w_full()
        .h_full()
        .fill(k.c.bg_deep)
        .child(top_bar)
        .child(middle_row)
        .child(timeline)
}

fn left_now_playing(s: &AppState, k: &Kit, viewport_w: f32, floating: bool) -> El {
    let is_narrow = viewport_w < 720.0;
    let is_very_narrow = viewport_w < 600.0;
    let art_size = if floating {
        crate::ui::DOCK_ART
    } else if is_narrow {
        44.0
    } else {
        52.0
    };
    let art_radius = if floating {
        crate::ui::DOCK_ART_R
    } else {
        k.radius.lg
    };
    let (min_w, max_w) = if floating {
        (140.0, 210.0)
    } else if !is_narrow {
        (176.0, 320.0)
    } else if is_very_narrow {
        (120.0, 185.0)
    } else {
        (150.0, 232.0)
    };
    let inner_gap = if floating {
        10.0
    } else if is_narrow {
        sp::SM
    } else {
        sp::MD
    };
    let show_like = floating || viewport_w >= 460.0;

    let mut left = row().key("player-left");
    left = if floating {
        // On the capsule the left group takes a fixed share of the capsule (the title truncates
        // inside it) and the center column takes the rest.
        left.w((viewport_w * 0.3).clamp(min_w, max_w))
    } else {
        left.grow(1.0).min_w(min_w).max_w(max_w)
    };
    left = left
        .center_y()
        .justify_start();

    if let Some(track) = s.current_track() {
        let art = cover_art(
            s,
            k,
            track.thumbnail_url.as_deref(),
            art_size,
            art_radius,
            "player-art",
        );
        // On the capsule the art sits flat on the lifted surface (no second lift inside it).
        let art = if floating {
            art
        } else {
            k.elevate(art, &k.elevation.raised)
        };
        let meta = now_playing_meta(
            k,
            track,
            "player-meta",
            "player-title",
            "player-artist",
            2.0,
            false,
        );

        let ctx_target = ContextMenuTarget::Track {
            track: track.clone(),
            queue_index: None,
            playlist_browse_id: None,
        };
        let share_target = ShareTarget::from_track(track);
        let slot_key = format!("player-now-hover-{}-{}", track.provider.id(), track.video_id);
        let slot_for_hover = slot_key.clone();

        let mut meta_and_like = row()
            .key("player-meta-like")
            .shrink()
            .min_w(0.0)
            .center_y()
            .gap(if floating { 4.0 } else { 8.0 })
            .child(meta);

        if show_like && (s.is_provider_authenticated(track.provider) || s.is_demo_scene) {
            meta_and_like = meta_and_like.child(track_like_button(
                s,
                k,
                track,
                "player-like",
                if floating {
                    ControlSize::Regular
                } else {
                    ControlSize::Large
                },
                if floating { 14.0 } else { 16.0 },
                false,
            ));
        }

        let track_row = row()
            .key(slot_key)
            .shrink()
            .min_w(0.0)
            .max_w(max_w)
            .center_y()
            .gap(inner_gap)
            .child(art)
            .child(meta_and_like)
            .on_secondary_press(move |s: &mut AppState, point, tx| {
                tx.instant();
                s.open_context_menu(ctx_target.clone(), point);
            })
            .on_hover_change(move |s: &mut AppState, inside, tx| {
                tx.live_only();
                s.set_hovered_share_target(slot_for_hover.clone(), share_target.clone(), inside);
            });

        left = left.child(track_row);
    } else {
        let placeholder_art = cover_art(s, k, None, art_size, art_radius, "player-art-empty");
        let meta = col()
            .key("player-meta-empty")
            .grow(1.0)
            .min_w(0.0)
            .gap(2.0)
            .child(
                text("Nothing playing")
                    .font(k.ty.ui_medium)
                    .color(k.c.text_muted)
                    .dir(Direction::Ltr)
                    .align(Align::Start)
                    .truncate(),
            )
            .child(
                text("Select a track")
                    .font(k.ty.text_xsmall)
                    .color(k.c.text_faint)
                    .dir(Direction::Ltr)
                    .align(Align::Start)
                    .truncate(),
            );
        left = left
            .gap(inner_gap)
            .child(placeholder_art)
            .child(meta);
    }

    left
}

fn center_transport(s: &AppState, k: &Kit, viewport_w: f32, floating: bool) -> El {
    let is_narrow = viewport_w < 720.0;
    let is_very_narrow = viewport_w < 600.0;
    let show_modes = floating || viewport_w >= 560.0;
    let is_playing = s.playback.status == PlaybackStatus::Playing;
    let is_buffering = s.playback.status == PlaybackStatus::Buffering;
    let has_track = s.current_track().is_some();

    let prev_btn = IconButton::new(&icons::PREV)
        .variant(IconButtonVariant::Ghost)
        .control_size(ControlSize::Large)
        .label("Previous track")
        .help("Previous")
        .shortcut("cmd+left")
        .disabled(!has_track)
        .on_press(|s: &mut AppState| s.prev_track())
        .build(k)
        .key("transport-prev")
        .press_scale(theme::PRESS_SCALE_CONTROL);

    let play_bg = k.c.bg_icon_button_contrast;
    let play_ink = k.c.submit_icon;
    let play_d = if floating { 30.0 } else { 36.0 };

    let play_glyph = if is_buffering {
        Spinner::new().size(15.0).color(play_ink).build(k)
    } else if is_playing {
        icon(&icons::PAUSE, 16.0)
            .color(play_ink)
            .a11y_hidden()
    } else {
        icon(&icons::PLAY, 16.0)
            .color(play_ink)
            .a11y_hidden()
    };

    let mut play_core = el()
        .key("transport-play-pause")
        .role("button")
        .label(if is_playing { "Pause" } else { "Play" })
        .help(if is_playing {
            "Pause  Space"
        } else {
            "Play  Space"
        })
        .shortcut_hint("Space")
        .focusable(has_track)
        .press_on_return()
        .disabled(!has_track)
        .size(play_d, play_d)
        .radius(play_d * 0.5)
        .center()
        .fill(play_bg)
        .child(play_glyph);

    if has_track {
        play_core = k
            .interactive_with(
                play_core,
                k.on(k.c.submit_hover, play_bg),
                k.on(k.c.contrast_pressed, play_bg),
            )
            .press_scale(theme::PRESS_SCALE_CONTROL)
            .cursor(Cursor::Pointer)
            .on_press(|s: &mut AppState| s.toggle_play_pause());
    }

    let play_btn = k.disabled_dim(
        k.elevate(k.focus_ring(play_core, 2.0, 2.0), &k.elevation.button_contrast),
        !has_track,
    );

    let next_btn = IconButton::new(&icons::NEXT)
        .variant(IconButtonVariant::Ghost)
        .control_size(ControlSize::Large)
        .label("Next track")
        .help("Next")
        .shortcut("cmd+right")
        .disabled(!s.has_next_track())
        .on_press(|s: &mut AppState| s.next_track())
        .build(k)
        .key("transport-next")
        .press_scale(theme::PRESS_SCALE_CONTROL);

    let mut buttons = row()
        .key("transport-buttons")
        .center_y()
        .gap(if floating {
            2.0
        } else if is_very_narrow {
            sp::SM
        } else {
            sp::MD
        });

    if show_modes {
        let shuffle_btn = mode_toggle_button(
            k,
            "transport-shuffle",
            &icons::SHUFFLE,
            if s.shuffle_enabled {
                "Disable shuffle"
            } else {
                "Enable shuffle"
            },
            if s.shuffle_enabled {
                "Shuffle On"
            } else {
                "Shuffle"
            },
            s.shuffle_enabled,
            |s: &mut AppState| s.toggle_shuffle(),
        );
        buttons = buttons.child(shuffle_btn);
    }

    buttons = buttons.child(prev_btn).child(play_btn).child(next_btn);

    if show_modes {
        let (repeat_icon, repeat_active, repeat_label, repeat_help) = match s.repeat_mode {
            RepeatMode::Off => (&icons::REPEAT, false, "Repeat off", "Repeat"),
            RepeatMode::All => (&icons::REPEAT, true, "Repeat all", "Repeat All"),
            RepeatMode::One => (&icons::REPEAT_ONE, true, "Repeat one", "Repeat One"),
        };
        let repeat_btn = mode_toggle_button(
            k,
            "transport-repeat",
            repeat_icon,
            repeat_label,
            repeat_help,
            repeat_active,
            |s: &mut AppState| s.cycle_repeat_mode(),
        );
        buttons = buttons.child(repeat_btn);
    }

    let duration = s.effective_duration();
    let shown_pos = s
        .scrub_preview_secs
        .unwrap_or(s.playback.position_secs)
        .clamp(0.0, duration.max(0.0));

    let elapsed_label = if has_track {
        format_seconds(shown_pos)
    } else {
        "0:00".to_string()
    };
    let duration_label = if duration > 0.0 {
        format_seconds(duration)
    } else {
        "--:--".to_string()
    };

    let scrub_kit = theme::slider_kit(k);
    let dur_f32 = duration.max(1.0) as f32;
    let scrub_frac = if duration > 0.0 {
        (shown_pos / duration).clamp(0.0, 1.0) as f32
    } else {
        0.0
    };
    let scrub_slider = Slider::new("player-scrub", shown_pos as f32)
        .range(0.0..=dur_f32)
        .knobless()
        .fill()
        .control_size(ControlSize::Small)
        .label("Playback position")
        .hide_label()
        .value_text(format!("{elapsed_label} of {duration_label}"))
        .keyboard_step(5.0)
        .disabled(duration <= 0.0)
        .on_change(|s: &mut AppState, val, done| {
            if done {
                s.seek_to(f64::from(val));
            } else {
                s.scrub_preview_secs = Some(f64::from(val));
            }
        })
        .on_cancel(|s: &mut AppState| {
            s.scrub_preview_secs = None;
        })
        .build(&scrub_kit);

    let scrub_bar = slider_with_hover_thumb(
        k,
        "player-scrub-wrap",
        scrub_slider,
        scrub_frac,
        if floating { 12.0 } else { 20.0 },
        10.0,
        s.scrub_preview_secs.is_some(),
        duration <= 0.0,
        None,
    );

    let time_font = ty::mono_time(k);
    let time_w = if floating {
        30.0
    } else if is_narrow {
        38.0
    } else {
        44.0
    };
    let timeline = row()
        .key("transport-timeline")
        .w_full()
        .max_w(580.0)
        .center_y()
        .gap(if floating {
            8.0
        } else if is_narrow {
            6.0
        } else {
            10.0
        })
        .child(
            text(elapsed_label)
                .key("time-elapsed")
                .w(time_w)
                .align(Align::End)
                .font(time_font)
                .color(k.c.text_muted)
                .single_line(),
        )
        .child(
            el().key("scrub-slot")
                .grow(1.0)
                .min_w(if floating || is_narrow { 60.0 } else { 100.0 })
                .child(scrub_bar),
        )
        .child(
            text(duration_label)
                .key("time-duration")
                .w(time_w)
                .align(Align::Start)
                .font(time_font)
                .color(k.c.text_muted)
                .single_line(),
        );

    let center_min_w = if floating {
        150.0
    } else if viewport_w >= 790.0 {
        260.0
    } else if !is_narrow {
        220.0
    } else if is_very_narrow {
        170.0
    } else {
        210.0
    };

    let mut center = col().key("player-center").grow(1.0);
    if floating {
        // The center column gives up space before the title does (down to its minimum).
        center = center.shrink_by(20.0);
    }
    center
        .min_w(center_min_w)
        .items_center()
        .justify_center()
        .gap(if floating { 0.0 } else { 6.0 })
        .child(buttons)
        .child(timeline)
}

fn right_controls(
    s: &AppState,
    k: &Kit,
    viewport: (f32, f32),
    viewport_w: f32,
    floating: bool,
    overlays: &mut Vec<El>,
) -> El {
    let is_narrow = viewport_w < 720.0;
    let is_very_narrow = viewport_w < 600.0;
    let show_volume = if floating {
        viewport_w >= FLOATING_VOLUME_SLIDER_W
    } else {
        viewport_w >= 720.0
    };
    let show_queue = floating || viewport_w >= 500.0;
    let ctl_size = ControlSize::Large;
    let ctl_icon = if floating { 15.0 } else { 16.0 };

    let eq_active = s.eq.enabled || s.eq_panel_open;
    let eq_color = if eq_active {
        theme::accent_icon(k)
    } else {
        k.c.icon_muted
    };
    let eq_trigger = IconButton::from_el(icon(&icons::EQUALIZER, ctl_icon).color(eq_color))
        .variant(IconButtonVariant::GhostMuted)
        .control_size(ctl_size)
        .label("Equalizer")
        .help("Equalizer")
        .shortcut("cmd+e")
        .pressed(eq_active)
        .on_press_tx(|s: &mut AppState, tx| {
            s.toggle_eq_panel(tx);
        })
        .build(k)
        .key("player-eq-toggle")
        .press_scale(theme::PRESS_SCALE_CONTROL);
    let eq_btn = crate::ui::eq_panel::popover(s, k, viewport, eq_trigger, overlays);

    let speakers_trigger = speakers_toggle_button(s, k, floating);
    let speakers_btn =
        crate::ui::speaker_picker::popover(s, k, viewport, speakers_trigger, overlays);

    let effective_vol = if s.playback.is_muted {
        0.0
    } else {
        s.playback.volume.clamp(0.0, 1.0)
    };
    let is_silent = s.playback.is_muted || effective_vol <= 0.001;

    let mute_btn = IconButton::new(if is_silent {
        &icons::VOLUME_MUTE
    } else {
        &icons::VOLUME
    })
    .variant(IconButtonVariant::GhostMuted)
    .control_size(ctl_size)
    .label(if is_silent { "Unmute" } else { "Mute" })
    .help(if is_silent { "Unmute" } else { "Mute" })
    .shortcut("M")
    .pressed(is_silent)
    .on_press(|s: &mut AppState| s.toggle_mute())
    .build(k)
    .key("player-mute")
    .press_scale(theme::PRESS_SCALE_CONTROL);

    let max_w = if floating {
        // Hugs its controls; the capsule's own width bounds it.
        10_000.0
    } else if !is_narrow {
        320.0
    } else if is_very_narrow {
        185.0
    } else {
        232.0
    };

    let mut controls = row()
        .key("player-right")
        .grow(if floating { 0.0 } else { 1.0 })
        // On the capsule the group never yields below its own controls.
        .min_w(if floating {
            28.0 * 4.0 + if show_volume { 56.0 } else { 0.0 }
        } else if is_narrow {
            0.0
        } else {
            180.0
        })
        .max_w(max_w)
        .center_y()
        .justify_end()
        .gap(if floating {
            0.0
        } else if is_narrow {
            6.0
        } else {
            sp::SM
        })
        .child(eq_btn);

    if show_queue {
        let queue_active = s.active_tab == NavTab::Queue;
        let queue_color = if queue_active {
            theme::accent_icon(k)
        } else {
            k.c.icon_muted
        };
        let queue_btn = IconButton::from_el(icon(&icons::QUEUE, ctl_icon).color(queue_color))
            .variant(IconButtonVariant::GhostMuted)
            .control_size(ctl_size)
            .label("Toggle queue")
            .help("Queue")
            .pressed(queue_active)
            .on_press_tx(|s: &mut AppState, tx| {
                tx.instant();
                s.toggle_queue_tab();
            })
            .build(k)
            .key("player-queue-toggle")
            .press_scale(theme::PRESS_SCALE_CONTROL);
        controls = controls.child(queue_btn);
    }

    controls = controls.child(speakers_btn).child(mute_btn);

    if show_volume {
        let vol_kit = theme::neutral_slider_kit(k);
        let vol_pct = (effective_vol * 100.0).round() as u32;
        let vol_w = if floating {
            56.0
        } else if viewport_w < 790.0 {
            74.0
        } else {
            96.0
        };
        let vol_slider = Slider::new("player-volume", effective_vol)
            .range(0.0..=1.0)
            .knobless()
            .width(vol_w)
            .control_size(ControlSize::Mini)
            .label("Volume")
            .hide_label()
            .value_text(format!("{vol_pct}%"))
            .keyboard_step(0.05)
            .on_change(|s: &mut AppState, val, _done| {
                s.set_volume(val);
            })
            .build(&vol_kit);
        let vol_bar = slider_with_hover_thumb(
            k,
            "player-volume-wrap",
            vol_slider,
            effective_vol,
            16.0,
            10.0,
            false,
            false,
            Some(vol_w),
        );
        controls = controls.child(vol_bar);
    }

    controls
}

fn speakers_toggle_button(s: &AppState, k: &Kit, compact: bool) -> El {
    let active_count = s.active_output_count();
    let has_airplay = s.has_active_airplay_output();
    let is_active = s.speaker_picker_open || has_airplay || active_count > 1;
    let show_count = active_count > 1 || has_airplay;
    let icon_color = if is_active {
        theme::accent_icon(k)
    } else {
        k.c.icon_muted
    };
    let icon_sz = if compact { 14.0 } else { 16.0 };

    if show_count {
        let count_font = TextStyle {
            size: if compact { 10.5 } else { 11.0 },
            weight: 600.0,
            line_height: if compact { 12.0 } else { 14.0 },
            ..ty::mono_time(k)
        };
        let pill = row()
            .key("player-speakers-toggle")
            .role("button")
            .label("Audio outputs")
            .help("Audio Outputs")
            .focusable(true)
            .press_on_return()
            .checked(is_active)
            .h(if compact { 24.0 } else { 32.0 })
            .px(if compact { 6.0 } else { 8.0 })
            .gap(4.0)
            .center()
            .radius(k.radius.md)
            .fill(theme::accent_soft(k))
            .border(1.0, theme::accent_border(k))
            .cursor(Cursor::Pointer)
            .press_scale(theme::PRESS_SCALE_CONTROL)
            .child(icon(&icons::AIRPLAY, icon_sz).color(icon_color).a11y_hidden())
            .child(
                text(active_count.max(1).to_string())
                    .font(count_font)
                    .color(theme::accent_text(k))
                    .single_line()
                    .a11y_hidden(),
            )
            .on_press_tx(|s: &mut AppState, tx| {
                s.toggle_speaker_picker(tx);
            });
        k.focus_ring(k.interactive(pill), 2.0, 1.0)
    } else {
        IconButton::from_el(icon(&icons::AIRPLAY, icon_sz).color(icon_color))
            .variant(IconButtonVariant::GhostMuted)
            .control_size(if compact {
                ControlSize::Small
            } else {
                ControlSize::Large
            })
            .label("Audio outputs")
            .help("Audio Outputs")
            .pressed(is_active)
            .on_press_tx(|s: &mut AppState, tx| {
                s.toggle_speaker_picker(tx);
            })
            .build(k)
            .key("player-speakers-toggle")
            .press_scale(theme::PRESS_SCALE_CONTROL)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rune::{Env, Runtime};

    #[test]
    fn hover_thumb_fades_on_hover_and_aligns_center_across_range() {
        const WIDTH: f32 = 200.0;
        const HIT_H: f32 = 20.0;
        const THUMB_D: f32 = 10.0;

        fn view(f: &f32, _: &mut Cx<f32>) -> El {
            let k = theme::kit_for("default", true);
            let slider = el().key("slider-hit").size(WIDTH, HIT_H);
            el().size(300.0, 80.0).pl(20.0).pt(20.0).child(
                slider_with_hover_thumb(
                    k,
                    "scrub-wrap",
                    slider,
                    *f,
                    HIT_H,
                    THUMB_D,
                    false,
                    false,
                    Some(WIDTH),
                ),
            )
        }

        for frac in [0.0_f32, 0.25, 0.5, 1.0] {
            let mut rt = Runtime::new(
                frac,
                view,
                (300.0, 80.0),
                Env::new(true, 1.0),
            );
            rt.frame(0.0);

            let find = |rt: &Runtime<f32>, key: &str| {
                rt.elements()
                    .into_iter()
                    .find(|e| e.key.as_deref() == Some(key))
                    .unwrap_or_else(|| panic!("missing element {key}"))
            };

            let wrap = find(&rt, "scrub-wrap");
            let thumb = find(&rt, "thumb");
            assert!(thumb.inert, "thumb must stay inert for pointer pass-through");
            assert!(
                thumb.opacity <= 0.001,
                "thumb should be hidden at rest, got {}",
                thumb.opacity
            );

            let expected_center_x = wrap.rect[0] + frac * wrap.rect[2];
            let actual_center_x = thumb.rect[0] + thumb.rect[2] * 0.5;
            assert!(
                (actual_center_x - expected_center_x).abs() < 0.5,
                "frac={frac}: expected thumb center {expected_center_x}, got {actual_center_x} (wrap={:?}, thumb={:?})",
                wrap.rect,
                thumb.rect
            );

            // Hover container: inert thumb must fade smoothly over ~100ms.
            rt.pointer_move(wrap.rect[0] + 10.0, wrap.rect[1] + 10.0);
            rt.frame(0.04);
            let mid_opacity = find(&rt, "thumb").opacity;
            assert!(
                mid_opacity > 0.05 && mid_opacity < 0.99,
                "frac={frac}: expected smooth mid-fade opacity at 40ms, got {mid_opacity}"
            );

            rt.frame(0.10);
            let hovered_opacity = find(&rt, "thumb").opacity;
            assert!(
                hovered_opacity >= 0.99,
                "frac={frac}: expected thumb fully visible after 140ms hover, got {hovered_opacity}"
            );

            // Leave container: thumb fades back out.
            rt.pointer_move(290.0, 70.0);
            rt.frame(0.15);
            let exit_opacity = find(&rt, "thumb").opacity;
            assert!(
                exit_opacity <= 0.01,
                "frac={frac}: expected thumb hidden after hover exit, got {exit_opacity}"
            );
        }
    }

    fn test_state_with_track(title: &str, artist: &str, album: Option<&str>) -> AppState {
        let mut s = AppState::new_with_theme_overrides(None, None);
        s.artwork.settle_brand_icon_for_test();
        s.is_demo_scene = true;
        s.queue = vec![Track {
            provider: crate::models::MusicProvider::Spotify,
            video_id: "track-1".into(),
            title: title.into(),
            artist: artist.into(),
            artist_browse_id: Some("artist-1".into()),
            album: album.map(str::to_string),
            album_browse_id: album.map(|_| "album-1".to_string()),
            duration_text: Some("5:37".into()),
            duration_secs: Some(337.0),
            thumbnail_url: None,
            playlist_id: None,
            set_video_id: None,
            is_liked: false,
        }];
        s.queue_index = Some(0);
        s
    }

    #[test]
    fn now_playing_meta_truncates_before_like_button_and_keeps_short_titles_tight() {
        struct Case {
            title: &'static str,
            artist: &'static str,
            album: Option<&'static str>,
            viewport: (f32, f32),
            is_mini: bool,
        }

        let cases = [
            Case {
                title: "Instant Crush (feat. Julian Casablancas)",
                artist: "Daft Punk",
                album: Some("Random Access Memories"),
                viewport: (1240.0, 800.0),
                is_mini: false,
            },
            Case {
                title: "Instant Crush (feat. Julian Casablancas)",
                artist: "Daft Punk",
                album: None,
                viewport: (1240.0, 800.0),
                is_mini: false,
            },
            Case {
                title: "Instant Crush (feat. Julian Casablancas)",
                artist: "Daft Punk",
                album: Some("Random Access Memories"),
                viewport: (720.0, 740.0),
                is_mini: false,
            },
            Case {
                title: "Instant Crush (feat. Julian Casablancas)",
                artist: "Daft Punk, Julian Casablancas & Friends",
                album: Some("Random Access Memories"),
                viewport: (660.0, 740.0),
                is_mini: false,
            },
            Case {
                title: "Instant Crush (feat. Julian Casablancas)",
                artist: "Daft Punk",
                album: Some("Random Access Memories"),
                viewport: (520.0, 740.0),
                is_mini: false,
            },
            Case {
                title: "Instant Crush (feat. Julian Casablancas)",
                artist: "Daft Punk",
                album: Some("Random Access Memories"),
                viewport: (400.0, 740.0),
                is_mini: false,
            },
            Case {
                title: "Instant Crush (feat. Julian Casablancas)",
                artist: "Daft Punk",
                album: Some("Random Access Memories"),
                viewport: (380.0, 150.0),
                is_mini: true,
            },
            Case {
                title: "Kerala",
                artist: "Bonobo",
                album: Some("Migration"),
                viewport: (1240.0, 800.0),
                is_mini: false,
            },
            Case {
                title: "Kerala",
                artist: "Bonobo, Totally Enormous Extinct Dinosaurs & Friends",
                album: Some("Migration"),
                viewport: (1240.0, 800.0),
                is_mini: false,
            },
            Case {
                title: "Kerala",
                artist: "Bonobo",
                album: Some("Migration"),
                viewport: (400.0, 740.0),
                is_mini: false,
            },
            Case {
                title: "Kerala",
                artist: "Bonobo",
                album: Some("Migration"),
                viewport: (420.0, 150.0),
                is_mini: true,
            },
        ];

        fn view_bar(s: &AppState, cx: &mut Cx<AppState>) -> El {
            let k = theme::kit_for("default", true);
            let mut overlays = Vec::new();
            player_bar(s, k, cx.window_size(), &mut overlays)
        }
        fn view_mini(s: &AppState, cx: &mut Cx<AppState>) -> El {
            let k = theme::kit_for("default", true);
            let mut overlays = Vec::new();
            mini_player(s, cx, k, cx.window_size(), &mut overlays)
        }

        for Case {
            title,
            artist,
            album,
            viewport,
            is_mini,
        } in cases
        {
            let state = test_state_with_track(title, artist, album);
            let mut rt = Runtime::new(
                state,
                if is_mini { view_mini } else { view_bar },
                viewport,
                Env::new(true, 1.0),
            );
            rt.frame(0.0);

            let prefix = if is_mini { "mini" } else { "player" };
            let els = rt.elements();
            let find = |key: &str| {
                els.iter()
                    .find(|e| e.key.as_deref() == Some(key))
                    .unwrap_or_else(|| panic!("missing {key} for {title:?} @ {viewport:?}"))
            };

            let meta = find(&format!("{prefix}-meta"));
            let title_el = find(&format!("{prefix}-title"));
            let artist_el = find(&format!("{prefix}-artist"));
            let like = find(&format!("{prefix}-like"));
            let meta_like = find(&format!("{prefix}-meta-like"));

            let meta_like_right = meta_like.rect[0] + meta_like.rect[2];
            let like_right = like.rect[0] + like.rect[2];
            assert!(
                like_right <= meta_like_right + 0.5,
                "like button overflows meta_like for {title:?} @ {viewport:?}: like={:?}, meta_like={:?}",
                like.rect,
                meta_like.rect
            );

            for lbl in els
                .iter()
                .filter(|e| matches!(e.key.as_deref(), Some("label") | Some("label-wrap")))
            {
                let lbl_right = lbl.rect[0] + lbl.rect[2];
                assert!(
                    lbl_right <= like.rect[0] - 7.5,
                    "inner {:?} overflows toward like button for {title:?} @ {viewport:?}: lbl={:?} (right={lbl_right}), like={:?}",
                    lbl.key,
                    lbl.rect,
                    like.rect
                );
            }

            // Title and artist must never overlap or come closer than the 8px gap to the Like button.
            let title_right = title_el.rect[0] + title_el.rect[2];
            let artist_right = artist_el.rect[0] + artist_el.rect[2];
            let like_left = like.rect[0];
            assert!(
                title_right <= like_left - 7.5,
                "title overlaps or crowds like button for {title:?} @ {viewport:?}: title_right={title_right}, like_left={like_left}, meta={:?}, title={:?}, like={:?}",
                meta.rect,
                title_el.rect,
                like.rect
            );
            assert!(
                artist_right <= like_left - 7.5,
                "artist overlaps or crowds like button for {artist:?} @ {viewport:?}: artist_right={artist_right}, like_left={like_left}, meta={:?}, artist={:?}, like={:?}",
                meta.rect,
                artist_el.rect,
                like.rect
            );

            // Short titles keep the Like button tightly anchored beside the text (not floating right),
            // and a short title link above a long artist keeps hugging its own text width.
            if title == "Kerala" && artist == "Bonobo" {
                let text_right = title_right.max(artist_right);
                let gap = like_left - text_right;
                assert!(
                    (gap - 8.0).abs() <= 1.5,
                    "like button drifted away from short title @ {viewport:?}: gap={gap}, text_right={text_right}, like_left={like_left}"
                );
            } else if title == "Kerala" {
                assert!(
                    title_el.rect[2] < 80.0,
                    "short title link should stay hugged to its text width even above a long artist: title={:?}",
                    title_el.rect
                );
            }
        }
    }
}
