use rune::{Cursor, El, ScrollSpec, col, el, icon, row, text};
use rune_kit::{
    Badge, BadgeVariant, Button, ButtonVariant, ControlSize, Dialog, Divider, Keybind, Kit,
    SegmentedControl, TextInput,
};

use crate::state::AppState;
use crate::theme::{self, ThemeMode, icons, rad, sp};

pub const THEME_SEARCH_INPUT_KEY: &str = "theme-picker-search";

pub fn card_key(id: &str) -> String {
    format!("theme-card-{id}")
}

pub fn dialog(s: &AppState, k: &Kit, dark: bool, overlays: &mut Vec<El>) {
    if !s.theme_picker_open {
        return;
    }

    let has_query = !s.theme_search_input.text.is_empty();
    let mut search_input = TextInput::new(&s.theme_search_input)
        .label("Filter themes")
        .placeholder("Filter themes...")
        .leading_icon(&icons::SEARCH)
        .leading_icon_size(14.0)
        .height(32.0)
        .width(None)
        .autofocus()
        .caret_color(theme::accent_text(k))
        .selection_color(theme::accent_soft(k))
        .on_edit(|s: &mut AppState| &mut s.theme_search_input);

    if has_query {
        search_input = search_input
            .clear_button()
            .clear_button_label("Clear theme filter")
            .on_action(|s: &mut AppState, tx| {
                tx.instant();
                s.theme_search_input.clear();
            });
    }

    let mode_labels: [&str; 3] = ThemeMode::ALL.map(ThemeMode::label);
    let mode_control = SegmentedControl::new(&mode_labels, Some(s.theme_mode.index()))
        .icons(&[Some(&icons::MOON), Some(&icons::SUN), Some(&icons::MONITOR)])
        .fit()
        .label("Appearance mode")
        .on_pick(|s: &mut AppState, idx, tx| {
            if let Some(mode) = ThemeMode::from_index(idx) {
                s.set_theme_mode(mode, tx);
            }
        })
        .build(k)
        .key("theme-mode-segmented");

    let toolbar = row()
        .key("theme-picker-toolbar")
        .w_full()
        .px(20.0)
        .pb(12.0)
        .gap(sp::MD)
        .center_y()
        .child(
            el().grow(1.0)
                .min_w(0.0)
                .child(search_input.build(k).key(THEME_SEARCH_INPUT_KEY)),
        )
        .child(mode_control);

    let all_themes = theme::all_themes();
    let query = s.theme_search_input.text.trim().to_ascii_lowercase();
    let matching: Vec<_> = all_themes
        .iter()
        .filter(|info| {
            query.is_empty()
                || info.name.to_ascii_lowercase().contains(&query)
                || info.id.to_ascii_lowercase().contains(&query)
        })
        .collect();

    let grid_content = if matching.is_empty() {
        col()
            .key("theme-grid-empty")
            .w_full()
            .py(48.0)
            .center()
            .child(
                text("No matching themes.")
                    .font(k.ty.ui)
                    .color(k.c.text_muted),
            )
    } else {
        let mut grid = el()
            .key("theme-grid")
            .w_full()
            .px(20.0)
            .pt(14.0)
            .pb(18.0)
            .equal_columns(2)
            .gaps(8.0, 10.0);

        for info in &matching {
            let is_selected = info.id == s.theme_id;
            let swatch = theme::swatch_for(&info.id, dark);
            let id_clone = info.id.clone();

            let mut check_slot = el().size(16.0, 16.0).center();
            if is_selected {
                check_slot = check_slot.child(
                    icon(&icons::CHECK, 14.0)
                        .color(theme::accent_icon(k))
                        .a11y_hidden(),
                );
            }

            let card_core = row()
                .key(card_key(&info.id))
                .role("button")
                .label(info.name.clone())
                .focusable(true)
                .press_on_return()
                .checked(is_selected)
                .w_full()
                .h(48.0)
                .px(12.0)
                .gap(12.0)
                .center_y()
                .radius(rad::LG)
                .fill(if is_selected {
                    k.c.layer_02
                } else {
                    k.c.bg_base
                })
                .border(
                    if is_selected { 1.5 } else { 1.0 },
                    if is_selected {
                        k.c.border_focus
                    } else {
                        k.c.border_base
                    },
                )
                .press_scale(theme::PRESS_SCALE_ROW)
                .cursor(Cursor::Pointer)
                .child(theme::swatch_view(k, swatch, 56.0, 20.0))
                .child(
                    text(info.name.clone())
                        .grow(1.0)
                        .min_w(0.0)
                        .font(k.ty.ui_medium)
                        .color(k.c.text_base)
                        .truncate(),
                )
                .child(check_slot)
                .on_press_tx(move |s: &mut AppState, tx| {
                    s.select_theme(&id_clone, tx);
                });

            grid = grid.child(k.focus_ring(k.interactive(card_core), 2.0, 1.0));
        }

        grid
    };

    let grid_scroll = col()
        .key("theme-grid-scroll")
        .grow(1.0)
        .shrink()
        .min_h(0.0)
        .w_full()
        .scroll(ScrollSpec { stick_bottom: false })
        .scroll_edge_fade(16.0)
        .child(grid_content);

    let scroll_frame = el()
        .key("theme-grid-frame")
        .grow(1.0)
        .shrink()
        .min_h(0.0)
        .w_full()
        .child(k.scroll_bar(grid_scroll));

    let active_label = format!(
        "{} · {}",
        theme::theme_name(&s.theme_id),
        if dark { "Dark" } else { "Light" }
    );

    let footer_left = row()
        .key("theme-picker-footer-left")
        .center_y()
        .gap(sp::SM)
        .child(theme::swatch_view(
            k,
            theme::swatch_for(&s.theme_id, dark),
            36.0,
            12.0,
        ))
        .child(
            text(active_label)
                .font(k.ty.text_xsmall)
                .color(k.c.text_muted),
        )
        .child(
            Badge::new(format!("{}/{}", matching.len(), all_themes.len()))
                .variant(BadgeVariant::Neutral)
                .mono()
                .build(k),
        );

    let footer_right = row()
        .key("theme-picker-footer-right")
        .center_y()
        .gap(sp::SM)
        .child(Keybind::new(&["↑", "↓", "←", "→"]).build(k))
        .child(
            Button::new("Done")
                .variant(ButtonVariant::Submit)
                .control_size(ControlSize::Regular)
                .on_press_tx(|s: &mut AppState, tx| {
                    tx.instant();
                    s.close_theme_picker();
                    tx.blur();
                })
                .build(k)
                .key("theme-picker-done")
                .press_scale(theme::PRESS_SCALE_CONTROL),
        );

    let footer = row()
        .key("theme-picker-footer")
        .w_full()
        .justify_between()
        .center_y()
        .child(footer_left)
        .child(footer_right);

    Dialog::new("theme-picker", "Appearance")
        .open(s.theme_picker_open)
        .width(640.0)
        .height(560.0)
        .on_close(|s: &mut AppState| s.close_theme_picker())
        .child(toolbar)
        .child(Divider::horizontal().build(k))
        .child(scroll_frame)
        .footer(footer)
        .footer_fill(k.c.bg_deep)
        .build(k, overlays);
}
