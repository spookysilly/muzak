use rune::{Align, Color, Cursor, El, ScrollSpec, TextStyle, col, el, icon, row, text};
use rune_kit::{
    Badge, BadgeVariant, Button, ButtonVariant, Callout, ControlSize, Divider, IconButton,
    IconButtonVariant, Keybind, Kit, Placement, Popover, Slider, Spinner,
};

use crate::models::{
    AudioOutputDevice, AudioOutputKind, SYNC_OFFSET_MAX_MS, SYNC_OFFSET_MIN_MS,
};
use crate::state::AppState;
use crate::theme::{self, icons, rad, sp, ty};

pub fn popover(
    s: &AppState,
    k: &Kit,
    viewport: (f32, f32),
    trigger: El,
    overlays: &mut Vec<El>,
) -> El {
    let popover_w = (viewport.0 - 24.0).clamp(280.0, 380.0);
    let pad_x = 14.0;

    let mut pop = Popover::new("speaker-picker")
        .trigger(trigger)
        .title("Audio Outputs")
        .placement(Placement::TopEnd)
        .gutter(8.0)
        .padding(0.0)
        .width(popover_w)
        .open(s.speaker_picker_open)
        .on_close(|s: &mut AppState| s.close_speaker_picker())
        .modal_wheel_outside(true);

    if s.speaker_picker_open {
        let local_devices: Vec<&AudioOutputDevice> = s
            .outputs
            .devices
            .iter()
            .filter(|d| d.kind.is_local())
            .collect();
        let airplay_devices: Vec<&AudioOutputDevice> = s
            .outputs
            .devices
            .iter()
            .filter(|d| d.kind.is_airplay())
            .collect();

        let show_sync_offset = s.has_mixed_local_and_airplay();

        let mut body = col()
            .key("speaker-picker-body")
            .w_full()
            .px(pad_x)
            .pt(12.0)
            .pb(14.0)
            .gap(14.0);

        if let Some(ref err) = s.outputs.last_error {
            body = body.child(
                Callout::danger()
                    .role("alert")
                    .description(err.clone())
                    .build(k)
                    .key("speaker-picker-global-error"),
            );
        }

        body = body
            .child(local_section(&local_devices, k))
            .child(home_speakers_section(s, &airplay_devices, k));

        if show_sync_offset {
            body = body.child(sync_offset_section(s, k));
        }

        let mut body_scroll = col()
            .key("speaker-picker-scroll")
            .shrink()
            .min_h(0.0)
            .w_full()
            .scroll(ScrollSpec {
                stick_bottom: false,
            })
            .scroll_edge_fade(12.0);

        if viewport.1 < 280.0 {
            body_scroll = body_scroll
                .child(top_control_strip(s, k, pad_x))
                .child(Divider::horizontal().build(k))
                .child(body);
        } else {
            body_scroll = body_scroll.child(body);
        }

        let scroll_frame = col()
            .key("speaker-picker-scroll-frame")
            .w_full()
            .shrink()
            .min_h(0.0)
            .max_h((viewport.1 - 190.0).clamp(110.0, 460.0))
            .child(k.scroll_bar(body_scroll));

        let footer = col()
            .key("speaker-picker-footer-wrap")
            .w_full()
            .border_sides([1.0, 0.0, 0.0, 0.0], k.c.border_muted)
            .px(pad_x)
            .py(10.0)
            .child(footer_row(k));

        let mut panel = col()
            .key("speaker-picker-popover-content")
            .w_full()
            .shrink()
            .min_h(0.0);

        if viewport.1 >= 280.0 {
            panel = panel
                .child(top_control_strip(s, k, pad_x))
                .child(Divider::horizontal().build(k));
        }

        panel = panel.child(scroll_frame).child(footer);
        pop = pop.child(panel);
    }

    pop.build(k, overlays)
}

fn top_control_strip(s: &AppState, k: &Kit, pad_x: f32) -> El {
    let active_devices: Vec<&AudioOutputDevice> = s
        .outputs
        .devices
        .iter()
        .filter(|d| d.is_active)
        .collect();

    let (summary_label, summary_variant, use_mono) = match active_devices.len() {
        0 => {
            let label = if s.outputs.devices.is_empty() {
                "No output"
            } else {
                "System Default"
            };
            (label.to_string(), BadgeVariant::Neutral, false)
        }
        1 => {
            let dev = active_devices[0];
            let variant = if dev.kind.is_airplay() {
                BadgeVariant::Accent
            } else {
                BadgeVariant::Neutral
            };
            (dev.name.clone(), variant, false)
        }
        n => (format!("{n} active"), BadgeVariant::Accent, true),
    };

    let summary_icon = if s.has_active_airplay_output() || active_devices.len() > 1 {
        &icons::AIRPLAY
    } else {
        &icons::SPEAKERS
    };

    let mut badge = Badge::new(summary_label)
        .variant(summary_variant)
        .icon(summary_icon);
    if use_mono {
        badge = badge.mono();
    }

    let left = row()
        .key("speaker-picker-summary-slot")
        .grow(1.0)
        .min_w(0.0)
        .center_y()
        .child(badge.build(k).key("speaker-picker-summary"));

    let refresh_btn = if s.outputs.is_discovering {
        IconButton::from_el(
            Spinner::new()
                .size(13.0)
                .color(theme::accent_icon(k))
                .build(k),
        )
        .variant(IconButtonVariant::GhostMuted)
        .control_size(ControlSize::Small)
        .label("Scanning for audio outputs")
        .help("Scanning")
        .disabled(true)
        .build(k)
        .key("speaker-picker-refresh")
    } else {
        IconButton::new(&icons::REFRESH)
            .variant(IconButtonVariant::GhostMuted)
            .control_size(ControlSize::Small)
            .label("Refresh audio outputs")
            .help("Refresh")
            .on_press_tx(|s: &mut AppState, tx| {
                tx.instant();
                s.refresh_outputs();
                if s.outputs.is_discovering {
                    tx.wake_after(std::time::Duration::from_millis(120));
                }
            })
            .build(k)
            .key("speaker-picker-refresh")
            .press_scale(theme::PRESS_SCALE_CONTROL)
    };

    row()
        .key("speaker-picker-controls")
        .w_full()
        .px(pad_x)
        .pt(8.0)
        .pb(10.0)
        .justify_between()
        .center_y()
        .gap(sp::SM)
        .child(left)
        .child(refresh_btn)
}

fn local_section(devices: &[&AudioOutputDevice], k: &Kit) -> El {
    let header = row()
        .key("speaker-section-local-header")
        .w_full()
        .center_y()
        .child(
            text("This Mac & Headphones")
                .font(k.ty.small_medium)
                .color(k.c.text_muted),
        );

    let mut list = col()
        .key("speaker-section-local-list")
        .w_full()
        .gap(6.0);

    if devices.is_empty() {
        list = list.child(empty_row("speaker-local-empty", "No local outputs", false, k));
    } else {
        for dev in devices {
            list = list.child(device_row(dev, k));
        }
    }

    col()
        .key("speaker-section-local")
        .w_full()
        .gap(8.0)
        .child(header)
        .child(list)
}

fn home_speakers_section(s: &AppState, devices: &[&AudioOutputDevice], k: &Kit) -> El {
    let mut header = row()
        .key("speaker-section-home-header")
        .w_full()
        .justify_between()
        .center_y()
        .gap(sp::SM)
        .child(
            text("Home Speakers")
                .font(k.ty.small_medium)
                .color(k.c.text_muted),
        );

    if !devices.is_empty() {
        let all_active = s.all_home_outputs_active();
        let (fill, border_color, ink) = if all_active {
            (
                theme::accent_soft(k),
                theme::accent(k),
                theme::accent_text(k),
            )
        } else {
            (k.c.bg_base, k.c.border_base, k.c.text_muted)
        };
        let font = if all_active {
            k.ty.small_medium
        } else {
            k.ty.small
        };

        let all_home_pill = row()
            .key("speaker-all-home")
            .role("button")
            .label("All Home")
            .focusable(true)
            .press_on_return()
            .checked(all_active)
            .h(24.0)
            .px(10.0)
            .center()
            .radius(12.0)
            .fill(fill)
            .border(1.0, border_color)
            .press_scale(theme::PRESS_SCALE_CONTROL)
            .cursor(Cursor::Pointer)
            .motion(k.motion.control)
            .child(
                text("All Home")
                    .font(font)
                    .color(ink)
                    .single_line()
                    .a11y_hidden(),
            )
            .on_press_tx(move |s: &mut AppState, tx| {
                tx.instant();
                s.set_all_home_outputs(!all_active);
            });

        header = header.child(k.focus_ring(k.interactive(all_home_pill), 2.0, 1.0));
    }

    let mut list = col()
        .key("speaker-section-home-list")
        .w_full()
        .gap(6.0);

    if devices.is_empty() {
        let label = if s.outputs.is_discovering {
            "Scanning…"
        } else {
            "No speakers found"
        };
        list = list.child(empty_row(
            "speaker-home-empty",
            label,
            s.outputs.is_discovering,
            k,
        ));
    } else {
        for dev in devices {
            list = list.child(device_row(dev, k));
        }
    }

    col()
        .key("speaker-section-home")
        .w_full()
        .gap(8.0)
        .child(header)
        .child(list)
}

fn empty_row(key: &'static str, label: &'static str, is_loading: bool, k: &Kit) -> El {
    let mut r = row()
        .key(key)
        .w_full()
        .h(38.0)
        .px(12.0)
        .center_y()
        .gap(8.0)
        .radius(rad::LG)
        .fill(k.c.bg_base)
        .border(1.0, k.c.border_muted);

    if is_loading {
        r = r.child(
            Spinner::new()
                .size(12.0)
                .color(theme::accent_icon(k))
                .build(k),
        );
    }

    r.child(text(label).font(k.ty.small).color(k.c.text_muted))
}

fn device_row(dev: &AudioOutputDevice, k: &Kit) -> El {
    let is_active = dev.is_active;
    let id_for_toggle = dev.id.clone();

    let checkbox = checkbox_indicator(is_active, k);

    let dev_icon = match dev.kind {
        AudioOutputKind::AirPods | AudioOutputKind::Bluetooth => &icons::HEADPHONES,
        AudioOutputKind::BuiltIn | AudioOutputKind::External => &icons::SPEAKERS,
        AudioOutputKind::HomePod => &icons::HOMEPOD,
        AudioOutputKind::AirPlay => &icons::AIRPLAY,
    };
    let dev_icon_color = if is_active {
        theme::accent_icon(k)
    } else {
        k.c.icon_muted
    };

    let mut top_row = row()
        .key(format!("speaker-toggle-{}", dev.id))
        .role("checkbox")
        .label(dev.name.clone())
        .checked(is_active)
        .focusable(true)
        .press_on_return()
        .w_full()
        .h(38.0)
        .px(10.0)
        .gap(9.0)
        .center_y()
        .radius(rad::LG)
        .cursor(Cursor::Pointer)
        .press_scale(theme::PRESS_SCALE_ROW)
        .child(checkbox)
        .child(icon(dev_icon, 15.0).color(dev_icon_color).a11y_hidden())
        .child(
            text(dev.name.clone())
                .grow(1.0)
                .min_w(0.0)
                .font(if is_active {
                    k.ty.ui_medium
                } else {
                    k.ty.ui
                })
                .color(k.c.text_base)
                .truncate()
                .a11y_hidden(),
        )
        .on_press_tx(move |s: &mut AppState, tx| {
            tx.instant();
            s.toggle_output(&id_for_toggle);
        });

    if let Some(tag) = local_kind_tag(dev.kind) {
        top_row = top_row.child(Badge::new(tag).variant(BadgeVariant::Subtle).build(k));
    }
    if dev.is_stereo_pair {
        top_row = top_row.child(
            Badge::new("Stereo Pair")
                .variant(BadgeVariant::Subtle)
                .build(k),
        );
    }
    if dev.requires_home_access {
        top_row = top_row.child(
            Badge::new("Home Access")
                .variant(BadgeVariant::Subtle)
                .build(k),
        );
    }

    let mut card = col()
        .key(format!("speaker-card-{}", dev.id))
        .w_full()
        .radius(rad::LG)
        .fill(if is_active { k.c.layer_02 } else { k.c.bg_base })
        .border(
            1.0,
            if is_active {
                theme::accent_border(k)
            } else {
                k.c.border_muted
            },
        )
        .child(k.focus_ring(k.interactive(top_row), 2.0, 0.0));

    if let Some(ref err) = dev.status_error {
        card = card.child(
            row()
                .key(format!("speaker-err-{}", dev.id))
                .w_full()
                .pl(35.0)
                .pr(10.0)
                .pb(if is_active { 2.0 } else { 8.0 })
                .child(
                    text(err.clone())
                        .w_full()
                        .font(k.ty.text_xsmall)
                        .color(k.c.danger.fg)
                        .wrap(),
                ),
        );
    }

    if is_active {
        let vol = dev.volume.clamp(0.0, 1.0);
        let pct = (vol * 100.0).round() as u32;
        let id_for_vol = dev.id.clone();
        let slider_kit = theme::slider_kit(k);

        let vol_slider = Slider::new(format!("speaker-vol-{}", dev.id), vol)
            .range(0.0..=1.0)
            .fill()
            .control_size(ControlSize::Mini)
            .label(format!("{} volume", dev.name))
            .hide_label()
            .value_text(format!("{pct}%"))
            .keyboard_step(0.05)
            .on_change(move |s: &mut AppState, val, _done| {
                s.set_output_volume(&id_for_vol, val);
            })
            .build(&slider_kit);

        let pct_font = TextStyle {
            size: 11.0,
            line_height: 14.0,
            ..ty::mono_time(k)
        };

        let vol_row = row()
            .key(format!("speaker-vol-row-{}", dev.id))
            .w_full()
            .pl(35.0)
            .pr(10.0)
            .pt(1.0)
            .pb(9.0)
            .gap(8.0)
            .center_y()
            .child(icon(&icons::VOLUME, 12.0).color(k.c.icon_muted).a11y_hidden())
            .child(
                el().key(format!("speaker-vol-slot-{}", dev.id))
                    .grow(1.0)
                    .min_w(0.0)
                    .child(vol_slider),
            )
            .child(
                text(format!("{pct}%"))
                    .key(format!("speaker-vol-pct-{}", dev.id))
                    .w(32.0)
                    .align(Align::End)
                    .font(pct_font)
                    .color(k.c.text_muted)
                    .single_line()
                    .a11y_hidden(),
            );

        card = card.child(vol_row);
    }

    card
}

fn checkbox_indicator(is_checked: bool, k: &Kit) -> El {
    let accent = theme::accent(k);
    let check_ink = contrast_ink_on(accent);

    let mut box_el = el()
        .size(16.0, 16.0)
        .radius(4.5)
        .center()
        .motion(k.motion.control)
        .a11y_hidden();

    if is_checked {
        box_el = box_el
            .fill(accent)
            .border(1.0, accent)
            .child(icon(&icons::CHECK, 11.0).color(check_ink).a11y_hidden());
    } else {
        box_el = box_el
            .fill(Color::TRANSPARENT)
            .border(1.25, k.c.border_strong);
    }

    box_el
}

fn contrast_ink_on(bg: Color) -> Color {
    let lum = 0.2126 * bg.r + 0.7152 * bg.g + 0.0722 * bg.b;
    if lum > 0.56 {
        Color::BLACK.alpha(0.88)
    } else {
        Color::WHITE
    }
}

fn local_kind_tag(kind: AudioOutputKind) -> Option<&'static str> {
    match kind {
        AudioOutputKind::AirPods => Some("AirPods"),
        AudioOutputKind::Bluetooth => Some("Bluetooth"),
        AudioOutputKind::External => Some("External"),
        AudioOutputKind::BuiltIn | AudioOutputKind::HomePod | AudioOutputKind::AirPlay => None,
    }
}

fn sync_offset_section(s: &AppState, k: &Kit) -> El {
    let offset_ms = s.outputs.sync_offset_ms;
    let offset_label = format_signed_ms(offset_ms);
    let is_nonzero = offset_ms != 0;

    let mut header_right = row()
        .key("speaker-sync-right")
        .center_y()
        .gap(6.0)
        .child(
            text(offset_label.clone())
                .key("speaker-sync-readout")
                .font(ty::mono_time(k))
                .color(if is_nonzero {
                    theme::accent_text(k)
                } else {
                    k.c.text_muted
                })
                .single_line(),
        );

    if is_nonzero {
        let reset_btn = Button::new("Reset")
            .icon(&icons::RESET)
            .variant(ButtonVariant::GhostMuted)
            .control_size(ControlSize::Mini)
            .on_press_tx(|s: &mut AppState, tx| {
                tx.instant();
                s.set_sync_offset_ms(0, true);
            })
            .build(k)
            .key("speaker-sync-reset")
            .press_scale(theme::PRESS_SCALE_CONTROL);
        header_right = header_right.child(reset_btn);
    }

    let header = row()
        .key("speaker-sync-header")
        .w_full()
        .justify_between()
        .center_y()
        .gap(sp::SM)
        .child(
            text("Sync Offset")
                .font(k.ty.small_medium)
                .color(k.c.text_base),
        )
        .child(header_right);

    let slider_kit = theme::slider_kit(k);
    let sync_slider = Slider::new("speaker-sync-offset", offset_ms as f32)
        .range(SYNC_OFFSET_MIN_MS as f32..=SYNC_OFFSET_MAX_MS as f32)
        .fill()
        .control_size(ControlSize::Mini)
        .label("Sync Offset")
        .hide_label()
        .value_text(offset_label)
        .keyboard_step(10.0)
        .on_change(|s: &mut AppState, val, done| {
            s.set_sync_offset_ms(val.round() as i32, done);
        })
        .build(&slider_kit);

    col()
        .key("speaker-sync-card")
        .w_full()
        .px(12.0)
        .py(10.0)
        .gap(8.0)
        .radius(rad::LG)
        .fill(k.c.bg_deep)
        .border(1.0, k.c.border_muted)
        .child(header)
        .child(sync_slider)
}

fn format_signed_ms(offset_ms: i32) -> String {
    if offset_ms >= 0 {
        format!("+{offset_ms} ms")
    } else {
        format!("{offset_ms} ms")
    }
}

fn footer_row(k: &Kit) -> El {
    let left = row()
        .key("speaker-picker-footer-left")
        .center_y()
        .gap(sp::SM)
        .child(Keybind::new(&["Esc"]).build(k));

    let done_btn = Button::new("Done")
        .variant(ButtonVariant::Submit)
        .control_size(ControlSize::Regular)
        .on_press_tx(|s: &mut AppState, tx| {
            tx.instant();
            s.close_speaker_picker();
            tx.blur();
        })
        .build(k)
        .key("speaker-picker-done")
        .press_scale(theme::PRESS_SCALE_CONTROL);

    row()
        .key("speaker-picker-footer")
        .w_full()
        .justify_between()
        .center_y()
        .gap(sp::MD)
        .child(left)
        .child(done_btn)
}
