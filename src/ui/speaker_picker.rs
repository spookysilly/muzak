use rune::{Color, Cursor, El, ScrollSpec, col, el, icon, row, text};
use rune_kit::{
    Badge, BadgeVariant, Button, ButtonVariant, Callout, ControlSize, Divider, IconButton,
    IconButtonVariant, Keybind, Kit, Placement, Popover,
};

use crate::models::{AudioOutputDevice, AudioOutputKind};
use crate::state::AppState;
use crate::theme::{self, icons, rad, sp};

/// Output picker: choosing a device makes it the macOS default output, which
/// both the WebKit YouTube player and the Spotify pipeline follow. AirPlay
/// speakers are picked in Control Center; the current one is shown read-only.
pub fn popover(
    s: &AppState,
    k: &Kit,
    viewport: (f32, f32),
    trigger: El,
    overlays: &mut Vec<El>,
) -> El {
    let popover_w = (viewport.0 - 24.0).clamp(280.0, 360.0);
    let pad_x = 14.0;

    let mut pop = Popover::new("speaker-picker")
        .trigger(trigger)
        .title("Audio Output")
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
        let airplay_active = s
            .outputs
            .devices
            .iter()
            .find(|d| d.kind.is_airplay() && d.is_active);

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

        body = body.child(local_section(&local_devices, k));
        if let Some(dev) = airplay_active {
            body = body.child(airplay_section(dev, k));
        }
        body = body.child(
            text("For AirPlay and HomePod, choose a speaker from the Control Center sound menu.")
                .key("speaker-picker-airplay-hint")
                .w_full()
                .font(k.ty.text_xsmall)
                .color(k.c.text_muted)
                .wrap(),
        );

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
    let active = s.active_output();
    let (summary_label, summary_variant) = match active {
        Some(dev) if dev.kind.is_airplay() => (dev.name.clone(), BadgeVariant::Accent),
        Some(dev) => (dev.name.clone(), BadgeVariant::Neutral),
        None if s.outputs.devices.is_empty() => ("No output".to_string(), BadgeVariant::Neutral),
        None => ("System Default".to_string(), BadgeVariant::Neutral),
    };
    let summary_icon = if active.is_some_and(|d| d.kind.is_airplay()) {
        &icons::AIRPLAY
    } else {
        &icons::SPEAKERS
    };

    let left = row()
        .key("speaker-picker-summary-slot")
        .grow(1.0)
        .min_w(0.0)
        .center_y()
        .child(
            Badge::new(summary_label)
                .variant(summary_variant)
                .icon(summary_icon)
                .build(k)
                .key("speaker-picker-summary"),
        );

    let refresh_btn = IconButton::new(&icons::REFRESH)
        .variant(IconButtonVariant::GhostMuted)
        .control_size(ControlSize::Small)
        .label("Refresh audio outputs")
        .help("Refresh")
        .on_press_tx(|s: &mut AppState, tx| {
            tx.instant();
            s.refresh_outputs();
        })
        .build(k)
        .key("speaker-picker-refresh")
        .press_scale(theme::PRESS_SCALE_CONTROL);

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

fn section(key: &'static str, title: &'static str, list: El, k: &Kit) -> El {
    col()
        .key(key)
        .w_full()
        .gap(8.0)
        .child(
            row()
                .w_full()
                .center_y()
                .child(text(title).font(k.ty.small_medium).color(k.c.text_muted)),
        )
        .child(list)
}

fn local_section(devices: &[&AudioOutputDevice], k: &Kit) -> El {
    let mut list = col()
        .key("speaker-section-local-list")
        .w_full()
        .gap(6.0);

    if devices.is_empty() {
        list = list.child(
            row()
                .key("speaker-local-empty")
                .w_full()
                .h(38.0)
                .px(12.0)
                .center_y()
                .radius(rad::LG)
                .fill(k.c.bg_base)
                .border(1.0, k.c.border_muted)
                .child(text("No outputs found").font(k.ty.small).color(k.c.text_muted)),
        );
    } else {
        for dev in devices {
            list = list.child(device_row(dev, k));
        }
    }

    section("speaker-section-local", "This Mac & Headphones", list, k)
}

fn airplay_section(dev: &AudioOutputDevice, k: &Kit) -> El {
    let card = row()
        .key("speaker-airplay-current")
        .w_full()
        .h(38.0)
        .px(10.0)
        .gap(9.0)
        .center_y()
        .radius(rad::LG)
        .fill(k.c.layer_02)
        .border(1.0, theme::accent_border(k))
        .child(radio_indicator(true, k))
        .child(icon(&icons::AIRPLAY, 15.0).color(theme::accent_icon(k)).a11y_hidden())
        .child(
            text(dev.name.clone())
                .grow(1.0)
                .min_w(0.0)
                .font(k.ty.ui_medium)
                .color(k.c.text_base)
                .truncate(),
        )
        .child(Badge::new("Control Center").variant(BadgeVariant::Subtle).build(k));
    section("speaker-section-airplay", "AirPlay", card, k)
}

fn device_row(dev: &AudioOutputDevice, k: &Kit) -> El {
    let is_active = dev.is_active;
    let id_for_select = dev.id.clone();

    let dev_icon = match dev.kind {
        AudioOutputKind::AirPods | AudioOutputKind::Bluetooth => &icons::HEADPHONES,
        AudioOutputKind::BuiltIn | AudioOutputKind::External => &icons::SPEAKERS,
        AudioOutputKind::AirPlay => &icons::AIRPLAY,
    };
    let dev_icon_color = if is_active {
        theme::accent_icon(k)
    } else {
        k.c.icon_muted
    };

    let mut top_row = row()
        .key(format!("speaker-select-{}", dev.id))
        .role("radio")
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
        .child(radio_indicator(is_active, k))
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
            s.select_output(&id_for_select);
        });

    if let Some(tag) = local_kind_tag(dev.kind) {
        top_row = top_row.child(Badge::new(tag).variant(BadgeVariant::Subtle).build(k));
    }

    col()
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
        .child(k.focus_ring(k.interactive(top_row), 2.0, 0.0))
}

fn radio_indicator(is_selected: bool, k: &Kit) -> El {
    let accent = theme::accent(k);
    let mut ring = el()
        .size(16.0, 16.0)
        .radius(8.0)
        .center()
        .motion(k.motion.control)
        .a11y_hidden();

    if is_selected {
        ring = ring.fill(Color::TRANSPARENT).border(1.5, accent).child(
            el().size(8.0, 8.0)
                .radius(4.0)
                .fill(accent)
                .a11y_hidden(),
        );
    } else {
        ring = ring
            .fill(Color::TRANSPARENT)
            .border(1.25, k.c.border_strong);
    }
    ring
}

fn local_kind_tag(kind: AudioOutputKind) -> Option<&'static str> {
    match kind {
        AudioOutputKind::AirPods => Some("AirPods"),
        AudioOutputKind::Bluetooth => Some("Bluetooth"),
        AudioOutputKind::External => Some("External"),
        AudioOutputKind::BuiltIn | AudioOutputKind::AirPlay => None,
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
