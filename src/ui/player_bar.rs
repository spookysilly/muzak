use rune::{Align, Cursor, Cx, El, TextStyle, col, el, icon, row, text};
use rune_kit::{ControlSize, IconButton, IconButtonVariant, Kit, LinkVariant, Slider, Spinner};

use crate::models::{ContextMenuTarget, NavTab, PlaybackStatus, ShareTarget, Track, format_seconds};
use crate::state::AppState;
use crate::theme::{self, icons, sp, ty};
use crate::ui::views::{cover_art, inline_nav_link_tx};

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
        );
        if is_mini {
            link = link.no_window_drag();
        }
        row()
            .key(format!("{title_key}-row"))
            .w_full()
            .min_w(0.0)
            .child(link)
    } else {
        text(track.title.clone())
            .key(title_key)
            .font(k.ty.ui_medium)
            .color(k.c.text_base)
            .truncate()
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
        );
        if is_mini {
            link = link.no_window_drag();
        }
        row()
            .key(format!("{artist_key}-row"))
            .w_full()
            .min_w(0.0)
            .child(link)
    } else {
        text(track.artist.clone())
            .key(artist_key)
            .font(k.ty.text_xsmall)
            .color(k.c.text_muted)
            .truncate()
    };

    col()
        .key(meta_key)
        .grow(1.0)
        .min_w(0.0)
        .gap(gap)
        .child(title_el)
        .child(artist_el)
}

pub fn player_bar(s: &AppState, k: &Kit, viewport_w: f32) -> El {
    if viewport_w < 460.0 {
        return compact_player_bar(s, k);
    }

    let is_narrow = viewport_w < 720.0;

    row()
        .key("player-bar")
        .w_full()
        .h(84.0)
        .px(if is_narrow { 14.0 } else { 20.0 })
        .gap(if is_narrow { 10.0 } else { sp::LG })
        .center_y()
        .fill(k.c.layer_01)
        .border_sides([1.0, 0.0, 0.0, 0.0], k.c.border_base)
        .child(left_now_playing(s, k, viewport_w))
        .child(center_transport(s, k, viewport_w))
        .child(right_controls(s, k, viewport_w))
}

fn compact_player_bar(s: &AppState, k: &Kit) -> El {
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
            .gap(sp::SM)
            .child(art)
            .child(meta)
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
                    .truncate(),
            )
            .child(
                text("Select a track")
                    .font(k.ty.text_xsmall)
                    .color(k.c.text_faint)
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
        .press_scale(0.95);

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
            .press_scale(0.95)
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
        .press_scale(0.95);

    let eq_active = s.eq.enabled || s.eq_panel_open;
    let eq_color = if eq_active {
        theme::accent_icon(k)
    } else {
        k.c.icon_muted
    };
    let eq_btn = IconButton::from_el(icon(&icons::EQUALIZER, 14.0).color(eq_color))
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
        .press_scale(0.95);

    let speakers_btn = speakers_toggle_button(s, k, true);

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
                .child(scrub_slider),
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
        .fill(k.c.layer_01)
        .border_sides([1.0, 0.0, 0.0, 0.0], k.c.border_base)
        .child(top_row)
        .child(timeline)
}

pub fn mini_player(s: &AppState, cx: &mut Cx<AppState>, k: &Kit, viewport: (f32, f32)) -> El {
    let (vw, vh) = viewport;
    let insets = cx.chrome_insets();
    let is_ultra_short = vh < 140.0;
    let top_h = if is_ultra_short {
        32.0
    } else {
        insets.height.clamp(36.0, 40.0)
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
    let eq_btn = IconButton::from_el(icon(&icons::EQUALIZER, 14.0).color(eq_color))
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
        .press_scale(0.95);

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
    .press_scale(0.95);

    let mut top_controls = row()
        .key("mini-top-controls")
        .center_y()
        .pr(10.0)
        .gap(2.0)
        .no_window_drag()
        .child(eq_btn)
        .child(speakers_toggle_button(s, k, true))
        .child(mute_btn);

    if vw >= 420.0 {
        let vol_kit = theme::neutral_slider_kit(k);
        let vol_pct = (effective_vol * 100.0).round() as u32;
        let vol_slider = Slider::new("mini-volume", effective_vol)
            .range(0.0..=1.0)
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
        top_controls = top_controls.child(el().pl(2.0).child(vol_slider));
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
            .gap(row_gap)
            .child(art)
            .child(meta)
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
                    .truncate(),
            )
            .child(
                text("Select a track")
                    .font(k.ty.text_xsmall)
                    .color(k.c.text_faint)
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
        .press_scale(0.95);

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
            .press_scale(0.95)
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
        .press_scale(0.95);

    let mut transport = row()
        .key("mini-transport")
        .center_y()
        .gap(if vw < 330.0 { 2.0 } else { 4.0 });

    if vw >= 330.0
        && let Some(track) = s.current_track()
        && (s.is_provider_authenticated(track.provider) || s.is_demo_scene)
    {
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
        let like_btn = IconButton::from_el(icon(heart_icon, 14.0).color(heart_color))
            .variant(IconButtonVariant::GhostMuted)
            .control_size(ControlSize::Small)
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
            .key("mini-like")
            .checked(is_liked)
            .press_scale(0.95);
        transport = transport.child(like_btn);
    }

    transport = transport.child(prev_btn).child(play_btn).child(next_btn);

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
                .child(scrub_slider),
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
        .fill(k.c.layer_01)
        .child(top_bar)
        .child(middle_row)
        .child(timeline)
}

fn left_now_playing(s: &AppState, k: &Kit, viewport_w: f32) -> El {
    let is_narrow = viewport_w < 720.0;
    let is_very_narrow = viewport_w < 600.0;
    let art_size = if is_narrow { 44.0 } else { 52.0 };
    let min_w = if !is_narrow {
        176.0
    } else if is_very_narrow {
        120.0
    } else {
        150.0
    };
    let max_w = if !is_narrow {
        340.0
    } else if is_very_narrow {
        185.0
    } else {
        240.0
    };
    let inner_gap = if is_narrow { sp::SM } else { sp::MD };
    let show_like = viewport_w >= 460.0;

    let mut left = row()
        .key("player-left")
        .grow(1.0)
        .min_w(min_w)
        .max_w(max_w)
        .center_y()
        .gap(inner_gap);

    if let Some(track) = s.current_track() {
        let art = k.elevate(
            cover_art(
                s,
                k,
                track.thumbnail_url.as_deref(),
                art_size,
                k.radius.lg,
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

        let mut track_row = row()
            .key(slot_key)
            .w_full()
            .center_y()
            .gap(inner_gap)
            .child(art)
            .child(meta);

        if show_like && (s.is_provider_authenticated(track.provider) || s.is_demo_scene) {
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

            let like_btn = IconButton::from_el(icon(heart_icon, 16.0).color(heart_color))
                .variant(IconButtonVariant::GhostMuted)
                .control_size(ControlSize::Large)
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
                .key("player-like")
                .checked(is_liked)
                .press_scale(0.95);
            track_row = track_row.child(like_btn);
        }

        let track_row = track_row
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
        let placeholder_art = cover_art(s, k, None, art_size, k.radius.lg, "player-art-empty");
        let meta = col()
            .key("player-meta-empty")
            .grow(1.0)
            .min_w(0.0)
            .gap(2.0)
            .child(
                text("Nothing playing")
                    .font(k.ty.ui_medium)
                    .color(k.c.text_muted)
                    .truncate(),
            )
            .child(
                text("Select a track")
                    .font(k.ty.text_xsmall)
                    .color(k.c.text_faint)
                    .truncate(),
            );
        left = left.child(placeholder_art).child(meta);
    }

    left
}

fn center_transport(s: &AppState, k: &Kit, viewport_w: f32) -> El {
    let is_narrow = viewport_w < 720.0;
    let is_very_narrow = viewport_w < 600.0;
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
        .press_scale(0.95);

    let play_bg = k.c.bg_icon_button_contrast;
    let play_ink = k.c.submit_icon;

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
        .size(36.0, 36.0)
        .radius(18.0)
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
            .press_scale(0.95)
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
        .press_scale(0.95);

    let buttons = row()
        .key("transport-buttons")
        .center_y()
        .gap(if is_very_narrow { sp::SM } else { sp::MD })
        .child(prev_btn)
        .child(play_btn)
        .child(next_btn);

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

    let time_font = ty::mono_time(k);
    let time_w = if is_narrow { 38.0 } else { 44.0 };
    let timeline = row()
        .key("transport-timeline")
        .w_full()
        .max_w(500.0)
        .center_y()
        .gap(if is_narrow { 6.0 } else { 10.0 })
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
                .min_w(if is_narrow { 60.0 } else { 100.0 })
                .child(scrub_slider),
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

    let center_min_w = if viewport_w >= 790.0 {
        220.0
    } else if !is_narrow {
        196.0
    } else if is_very_narrow {
        170.0
    } else {
        210.0
    };

    col()
        .key("player-center")
        .grow(1.0)
        .min_w(center_min_w)
        .items_center()
        .justify_center()
        .gap(6.0)
        .child(buttons)
        .child(timeline)
}

fn right_controls(s: &AppState, k: &Kit, viewport_w: f32) -> El {
    let is_narrow = viewport_w < 720.0;
    let is_very_narrow = viewport_w < 600.0;
    let show_volume = viewport_w >= 720.0;
    let show_queue = viewport_w >= 500.0;

    let eq_active = s.eq.enabled || s.eq_panel_open;
    let eq_color = if eq_active {
        theme::accent_icon(k)
    } else {
        k.c.icon_muted
    };
    let eq_btn = IconButton::from_el(icon(&icons::EQUALIZER, 16.0).color(eq_color))
        .variant(IconButtonVariant::GhostMuted)
        .control_size(ControlSize::Large)
        .label("Equalizer")
        .help("Equalizer")
        .shortcut("cmd+e")
        .pressed(eq_active)
        .on_press_tx(|s: &mut AppState, tx| {
            s.toggle_eq_panel(tx);
        })
        .build(k)
        .key("player-eq-toggle")
        .press_scale(0.95);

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
    .control_size(ControlSize::Large)
    .label(if is_silent { "Unmute" } else { "Mute" })
    .help(if is_silent { "Unmute" } else { "Mute" })
    .shortcut("M")
    .pressed(is_silent)
    .on_press(|s: &mut AppState| s.toggle_mute())
    .build(k)
    .key("player-mute")
    .press_scale(0.95);

    let max_w = if !is_narrow {
        340.0
    } else if is_very_narrow {
        185.0
    } else {
        240.0
    };

    let mut controls = row()
        .key("player-right")
        .grow(1.0)
        .min_w(if is_narrow { 0.0 } else { 180.0 })
        .max_w(max_w)
        .center_y()
        .justify_end()
        .gap(if is_narrow { 6.0 } else { sp::SM })
        .child(eq_btn);

    if show_queue {
        let queue_active = s.active_tab == NavTab::Queue;
        let queue_color = if queue_active {
            theme::accent_icon(k)
        } else {
            k.c.icon_muted
        };
        let queue_btn = IconButton::from_el(icon(&icons::QUEUE, 16.0).color(queue_color))
            .variant(IconButtonVariant::GhostMuted)
            .control_size(ControlSize::Large)
            .label("Toggle queue")
            .help("Queue")
            .pressed(queue_active)
            .on_press_tx(|s: &mut AppState, tx| {
                tx.instant();
                s.toggle_queue_tab();
            })
            .build(k)
            .key("player-queue-toggle")
            .press_scale(0.95);
        controls = controls.child(queue_btn);
    }

    controls = controls
        .child(speakers_toggle_button(s, k, false))
        .child(mute_btn);

    if show_volume {
        let vol_kit = theme::neutral_slider_kit(k);
        let vol_pct = (effective_vol * 100.0).round() as u32;
        let vol_slider = Slider::new("player-volume", effective_vol)
            .range(0.0..=1.0)
            .width(if viewport_w < 790.0 { 74.0 } else { 96.0 })
            .control_size(ControlSize::Mini)
            .label("Volume")
            .hide_label()
            .value_text(format!("{vol_pct}%"))
            .keyboard_step(0.05)
            .on_change(|s: &mut AppState, val, _done| {
                s.set_volume(val);
            })
            .build(&vol_kit);
        controls = controls.child(vol_slider);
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
            .press_scale(0.95)
            .child(icon(&icons::AIRPLAY, icon_sz).color(icon_color).a11y_hidden())
            .child(
                text(active_count.max(1).to_string())
                    .font(count_font)
                    .color(theme::accent_text(k))
                    .single_line()
                    .a11y_hidden(),
            )
            .on_press_tx(|s: &mut AppState, tx| {
                tx.instant();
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
                tx.instant();
                s.toggle_speaker_picker(tx);
            })
            .build(k)
            .key("player-speakers-toggle")
            .press_scale(0.95)
    }
}
