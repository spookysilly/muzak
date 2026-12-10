use rune::{
    Align, Color, Cursor, Drag, El, LineCap, Orientation, Phase, ScrollSpec, Shape, TextStyle,
    Transition, Tx, canvas_with, col, el, row, text,
};
use rune_kit::{
    Badge, BadgeVariant, Button, ButtonVariant, ControlSize, Divider, Keybind, Kit, Placement,
    Popover, Switch,
};

use crate::audio::eq::{
    EQ_BAND_COUNT, EQ_BAND_LABELS, EQ_FREQUENCIES_HZ, EQ_MAX_DB, EQ_MIN_DB, EqPreset, EqSettings,
};
use crate::state::AppState;
use crate::theme::{self, icons, rad, sp, ty};

const CHART_H: f32 = 136.0;
const CHART_PAD_L: f32 = 34.0;
const CHART_PAD_R: f32 = 14.0;
const CHART_PAD_T: f32 = 14.0;
const CHART_PAD_B: f32 = 14.0;
const CHART_MIN_HZ: f32 = 24.0;
const CHART_MAX_HZ: f32 = 20_000.0;
const CHART_DB_LIMIT: f32 = 15.0;
const CURVE_SAMPLES: usize = 120;
const CURVE_SAMPLE_RATE: f32 = 48_000.0;

const FADER_H: f32 = 136.0;
const KNOB_D: f32 = 14.0;
const KNOB_R: f32 = KNOB_D * 0.5;
const RAIL_W: f32 = 4.0;
const KNOB_GRAB_SLOP: f32 = 3.0;
const ZERO_SNAP_DB: f32 = 0.3;
const KEYBOARD_STEP_DB: f32 = 0.5;

pub fn popover(
    s: &AppState,
    k: &Kit,
    viewport: (f32, f32),
    trigger: El,
    overlays: &mut Vec<El>,
) -> El {
    let popover_w = (viewport.0 - 24.0).clamp(276.0, 560.0);
    let is_narrow = popover_w < 440.0;
    let pad_x = if is_narrow { 12.0 } else { 16.0 };

    let mut pop = Popover::new("eq-panel")
        .trigger(trigger)
        .title("Equalizer")
        .placement(Placement::TopEnd)
        .gutter(8.0)
        .padding(0.0)
        .width(popover_w)
        .open(s.eq_panel_open)
        .on_close(|s: &mut AppState| s.close_eq_panel())
        .modal_wheel_outside(true);

    if s.eq_panel_open {
        let body = col()
            .key("eq-body")
            .w_full()
            .px(pad_x)
            .pt(12.0)
            .pb(14.0)
            .gap(12.0)
            .child(preset_strip(s, k))
            .child(frequency_curve_card(&s.eq, k))
            .child(band_sliders_row(s, k, is_narrow));

        let mut body_scroll = col()
            .key("eq-body-scroll")
            .shrink()
            .min_h(0.0)
            .w_full()
            .scroll(ScrollSpec {
                stick_bottom: false,
            })
            .scroll_edge_fade(12.0);

        if viewport.1 < 280.0 {
            body_scroll = body_scroll
                .child(top_control_strip(s, k, pad_x, is_narrow))
                .child(Divider::horizontal().build(k))
                .child(body);
        } else {
            body_scroll = body_scroll.child(body);
        }

        let scroll_frame = col()
            .key("eq-scroll-frame")
            .w_full()
            .shrink()
            .min_h(0.0)
            .max_h((viewport.1 - 190.0).clamp(110.0, 520.0))
            .child(k.scroll_bar(body_scroll));

        let footer = col()
            .key("eq-footer-wrap")
            .w_full()
            .border_sides([1.0, 0.0, 0.0, 0.0], k.c.border_muted)
            .px(pad_x)
            .py(10.0)
            .child(footer_row(s, k, is_narrow));

        let mut panel = col()
            .key("eq-popover-content")
            .w_full()
            .shrink()
            .min_h(0.0);

        if viewport.1 >= 280.0 {
            panel = panel
                .child(top_control_strip(s, k, pad_x, is_narrow))
                .child(Divider::horizontal().build(k));
        }

        panel = panel.child(scroll_frame).child(footer);
        pop = pop.child(panel);
    }

    pop.build(k, overlays)
}

fn top_control_strip(s: &AppState, k: &Kit, pad_x: f32, is_narrow: bool) -> El {
    let enable_switch = Switch::new(s.eq.enabled)
        .label(if s.eq.enabled { "Active" } else { "Bypassed" })
        .on_toggle(|s: &mut AppState| {
            s.toggle_eq_enabled();
        })
        .build(k)
        .key("eq-enable-switch");

    let preset_badge = Badge::new(s.eq.preset.label())
        .variant(if s.eq.enabled && s.eq.preset == EqPreset::Custom {
            BadgeVariant::Accent
        } else {
            BadgeVariant::Neutral
        })
        .build(k)
        .key("eq-preset-badge");

    let reset_btn = Button::new("Reset")
        .icon(&icons::RESET)
        .variant(ButtonVariant::Neutral)
        .control_size(ControlSize::Small)
        .disabled(s.eq.is_flat())
        .on_press_tx(|s: &mut AppState, tx| {
            tx.instant();
            s.reset_eq();
        })
        .build(k)
        .key("eq-reset")
        .press_scale(theme::PRESS_SCALE_CONTROL);

    let right = row()
        .key("eq-controls-right")
        .center_y()
        .gap(if is_narrow { 6.0 } else { sp::SM })
        .child(preset_badge)
        .child(reset_btn);

    row()
        .key("eq-controls")
        .w_full()
        .px(pad_x)
        .pt(8.0)
        .pb(12.0)
        .justify_between()
        .center_y()
        .gap(if is_narrow { sp::SM } else { sp::MD })
        .child(enable_switch)
        .child(right)
}

fn preset_strip(s: &AppState, k: &Kit) -> El {
    let mut strip = row()
        .key("eq-preset-strip")
        .role("group")
        .label("Equalizer presets")
        .w_full()
        .flex_wrap()
        .gaps(6.0, 6.0);

    for preset in EqPreset::PRESET_CHOICES {
        let is_active = s.eq.preset == preset;
        let (fill, border_color, ink) = if is_active && s.eq.enabled {
            (
                theme::accent_soft(k),
                theme::accent(k),
                theme::accent_text(k),
            )
        } else if is_active {
            (k.c.layer_02, k.c.border_strong, k.c.text_base)
        } else {
            (k.c.bg_base, k.c.border_base, k.c.text_muted)
        };
        let font = if is_active {
            k.ty.small_medium
        } else {
            k.ty.small
        };

        let pill = row()
            .key(format!("eq-preset-{}", preset.id()))
            .role("button")
            .label(preset.label())
            .focusable(true)
            .press_on_return()
            .checked(is_active)
            .h(26.0)
            .px(10.0)
            .center()
            .radius(13.0)
            .fill(fill)
            .border(1.0, border_color)
            .press_scale(theme::PRESS_SCALE_CONTROL)
            .cursor(Cursor::Pointer)
            .motion(k.motion.control)
            .child(
                text(preset.label())
                    .font(font)
                    .color(ink)
                    .single_line()
                    .a11y_hidden(),
            )
            .on_press_tx(move |s: &mut AppState, tx| {
                tx.instant();
                s.set_eq_preset(preset);
            });

        strip = strip.child(k.focus_ring(k.interactive(pill), 2.0, 1.0));
    }

    strip
}

fn frequency_curve_card(eq: &EqSettings, k: &Kit) -> El {
    let eq_snapshot = eq.clone();
    let is_enabled = eq_snapshot.enabled;

    let h_grid_major = k.alpha(k.c.border_muted, 0.72);
    let h_grid_minor = k.alpha(k.c.border_muted, 0.42);
    let zero_line_color = k.alpha(k.c.border_strong, 0.90);
    let v_grid_color = k.alpha(k.c.border_muted, 0.38);
    let area_fill_color = if is_enabled {
        k.alpha(theme::accent(k), if k.dark { 0.22 } else { 0.16 })
    } else {
        k.alpha(k.c.text_muted, 0.09)
    };
    let curve_color = if is_enabled {
        theme::accent(k)
    } else {
        k.c.text_faint
    };
    let dot_halo_color = k.c.bg_deep;
    let dot_idle_color = if is_enabled {
        k.c.border_strong
    } else {
        k.c.text_faint
    };

    let curve_canvas = canvas_with(move |[w, h], _scale| -> Shape {
        if w <= 1.0 || h <= 1.0 {
            return Shape::new();
        }

        let plot_w = (w - CHART_PAD_L - CHART_PAD_R).max(1.0);
        let plot_h = (h - CHART_PAD_T - CHART_PAD_B).max(1.0);
        let log_span = (CHART_MAX_HZ / CHART_MIN_HZ).log2();
        let freq_to_x = |freq: f32| -> f32 {
            let frac = ((freq / CHART_MIN_HZ).log2() / log_span).clamp(0.0, 1.0);
            CHART_PAD_L + frac * plot_w
        };
        let y_zero = chart_db_to_y(0.0, CHART_PAD_T, plot_h);

        let mut shape = Shape::new();

        for &freq in &EQ_FREQUENCIES_HZ {
            let x = freq_to_x(freq);
            shape = shape.line(
                [x, CHART_PAD_T],
                [x, CHART_PAD_T + plot_h],
                1.0,
                LineCap::Butt,
                v_grid_color,
            );
        }

        for db in [12.0_f32, 6.0, 0.0, -6.0, -12.0] {
            let y = chart_db_to_y(db, CHART_PAD_T, plot_h);
            let line_color = if db == 0.0 {
                zero_line_color
            } else if db.abs() >= 12.0 {
                h_grid_major
            } else {
                h_grid_minor
            };
            shape = shape.line(
                [CHART_PAD_L, y],
                [CHART_PAD_L + plot_w, y],
                1.0,
                LineCap::Butt,
                line_color,
            );
        }

        let mut pts = Vec::with_capacity(CURVE_SAMPLES);
        let ratio = CHART_MAX_HZ / CHART_MIN_HZ;
        for i in 0..CURVE_SAMPLES {
            let t = i as f32 / (CURVE_SAMPLES - 1) as f32;
            let freq = CHART_MIN_HZ * ratio.powf(t);
            let raw_db = eq_snapshot.curve_response_db(freq, CURVE_SAMPLE_RATE);
            let db = if raw_db.is_finite() { raw_db } else { 0.0 };
            pts.push([CHART_PAD_L + t * plot_w, chart_db_to_y(db, CHART_PAD_T, plot_h)]);
        }

        let mut tri_pts = Vec::with_capacity((CURVE_SAMPLES - 1) * 6);
        for seg in pts.windows(2) {
            let a = seg[0];
            let b = seg[1];
            let da = a[1] - y_zero;
            let db = b[1] - y_zero;

            if da.abs() < 1e-4 && db.abs() < 1e-4 {
                continue;
            }

            if (da <= 0.0 && db <= 0.0) || (da >= 0.0 && db >= 0.0) {
                let az = [a[0], y_zero];
                let bz = [b[0], y_zero];
                tri_pts.extend_from_slice(&[a, b, bz, a, bz, az]);
            } else {
                let u = (y_zero - a[1]) / (b[1] - a[1]);
                let cross = [a[0] + (b[0] - a[0]) * u, y_zero];
                let az = [a[0], y_zero];
                let bz = [b[0], y_zero];
                tri_pts.extend_from_slice(&[a, cross, az, cross, b, bz]);
            }
        }
        if !tri_pts.is_empty() {
            shape = shape.triangles(tri_pts, [area_fill_color]);
        }

        shape = shape.stroke(pts, 2.25, curve_color);

        for (i, &freq) in EQ_FREQUENCIES_HZ.iter().enumerate() {
            let raw_db = eq_snapshot.curve_response_db(freq, CURVE_SAMPLE_RATE);
            let db = if raw_db.is_finite() { raw_db } else { 0.0 };
            let pt = [freq_to_x(freq), chart_db_to_y(db, CHART_PAD_T, plot_h)];
            let is_band_active = is_enabled && eq_snapshot.bands[i].abs() >= 0.05;
            if is_band_active {
                shape = dot(shape, pt, 7.5, dot_halo_color);
                shape = dot(shape, pt, 4.75, curve_color);
            } else {
                shape = dot(shape, pt, 3.75, dot_idle_color);
            }
        }

        shape
    })
    .key("eq-curve-canvas")
    .label("Frequency response curve")
    .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0));

    let plot_h = CHART_H - CHART_PAD_T - CHART_PAD_B;
    let axis_font = TextStyle {
        size: 9.5,
        line_height: 12.0,
        ..ty::mono_time(k)
    };
    let axis_label = |key: &'static str, label: &'static str, db: f32, color: Color| -> El {
        let y = chart_db_to_y(db, CHART_PAD_T, plot_h) - 6.0;
        text(label)
            .key(key)
            .absolute(0.0, y)
            .w(29.0)
            .align(Align::End)
            .font(axis_font)
            .color(color)
            .single_line()
            .a11y_hidden()
    };

    el().key("eq-curve-card")
        .w_full()
        .h(CHART_H)
        .radius(rad::LG)
        .fill(k.c.bg_deep)
        .border(1.0, k.c.border_muted)
        .clip_rounded(rad::LG)
        .child(curve_canvas)
        .child(axis_label("eq-axis-top", "+12", 12.0, k.c.text_faint))
        .child(axis_label("eq-axis-zero", "0 dB", 0.0, k.c.text_muted))
        .child(axis_label("eq-axis-bot", "-12", -12.0, k.c.text_faint))
}

fn band_sliders_row(s: &AppState, k: &Kit, is_narrow: bool) -> El {
    let mut grid = el()
        .key("eq-bands")
        .role("group")
        .label("Frequency bands")
        .w_full()
        .equal_columns(EQ_BAND_COUNT)
        .gaps(0.0, if is_narrow { 2.0 } else { 4.0 });

    for idx in 0..EQ_BAND_COUNT {
        grid = grid.child(band_slider_column(s, k, idx, is_narrow));
    }

    grid
}

fn band_slider_column(s: &AppState, k: &Kit, idx: usize, is_narrow: bool) -> El {
    let db = s.eq.bands[idx].clamp(EQ_MIN_DB, EQ_MAX_DB);
    let freq_label = EQ_BAND_LABELS[idx];
    let is_enabled = s.eq.enabled;
    let is_nonzero = db.abs() >= 0.05;
    let db_text = format_db(db);
    let shown_db_text = if is_narrow {
        format_db_compact(db)
    } else {
        db_text.clone()
    };

    let readout_font = TextStyle {
        size: if is_narrow { 9.0 } else { 10.5 },
        line_height: 16.0,
        ..ty::mono_time(k)
    };
    let readout_color = if is_enabled && is_nonzero {
        theme::accent_text(k)
    } else if is_enabled {
        k.c.text_muted
    } else {
        k.c.text_faint
    };

    let readout = row()
        .key(format!("eq-band-val-{idx}"))
        .w_full()
        .h(16.0)
        .center()
        .child(
            text(shown_db_text)
                .font(readout_font)
                .color(readout_color)
                .single_line()
                .a11y_hidden(),
        );

    let travel = (FADER_H - KNOB_D).max(1.0);
    let frac = db_to_frac(db);
    let knob_top = frac * travel;
    let knob_center_y = KNOB_R + knob_top;
    let center_y = KNOB_R + 0.5 * travel;

    let rail_x = (KNOB_D - RAIL_W) * 0.5;
    let rail_color = if k.dark { k.c.layer_03 } else { k.c.layer_04 };
    let active_fill_color = if is_enabled {
        theme::accent(k)
    } else {
        k.alpha(k.c.text_muted, 0.45)
    };
    let knob_border = if is_enabled && is_nonzero {
        theme::accent_border(k)
    } else {
        k.c.border_base
    };

    let rail = el()
        .key("rail")
        .size(RAIL_W, travel)
        .absolute(rail_x, KNOB_R)
        .radius(RAIL_W * 0.5)
        .fill(rail_color)
        .a11y_hidden();

    let center_tick = el()
        .key("zero-tick")
        .size(12.0, 1.0)
        .absolute((KNOB_D - 12.0) * 0.5, center_y - 0.5)
        .fill(k.c.border_strong)
        .a11y_hidden();

    let fill_top = center_y.min(knob_center_y);
    let fill_h = (knob_center_y - center_y).abs();

    let knob = k
        .elevate(
            el().key("knob")
                .size(KNOB_D, KNOB_D)
                .absolute(0.0, knob_top)
                .radius(KNOB_R)
                .fill(k.c.knob)
                .border(1.0, knob_border)
                .motion(k.motion.control),
            &k.elevation.knob,
        )
        .a11y_hidden();

    let (shown_fill_h, shown_fill_color) = if fill_h > 0.5 {
        (fill_h, active_fill_color)
    } else {
        (0.0, Color::TRANSPARENT)
    };
    let active_fill = el()
        .key("fill")
        .size(RAIL_W, shown_fill_h)
        .absolute(rail_x, fill_top)
        .radius(RAIL_W * 0.5)
        .fill(shown_fill_color)
        .motion(k.motion.control)
        .transition(Transition::none())
        .a11y_hidden();

    let fader_lane = el()
        .key("lane")
        .size(KNOB_D, FADER_H)
        .child(center_tick)
        .child(rail)
        .child(active_fill)
        .child(knob);

    let track = col()
        .key(format!("eq-band-slider-{idx}"))
        .role("slider")
        .orientation(Orientation::Vertical)
        .label(format!("{freq_label} Hz band"))
        .range_value(f64::from(db), f64::from(EQ_MIN_DB), f64::from(EQ_MAX_DB))
        .range_step(f64::from(KEYBOARD_STEP_DB))
        .a11y_value(format!("{db_text} dB"))
        .focusable(true)
        .w_full()
        .h(FADER_H)
        .items_center()
        .radius(rad::SM)
        .cursor(Cursor::Pointer)
        .child(fader_lane)
        .on_drag(move |s: &mut AppState, d: &mut Drag, tx: &mut Tx| {
            handle_band_drag(idx, s, d, tx);
        })
        .on_double_press_tx(move |s: &mut AppState, tx| {
            tx.instant();
            s.set_eq_band(idx, 0.0, true);
        })
        .on_step(move |s: &mut AppState, delta: i32, tx| {
            tx.instant();
            let raw = s.eq.bands[idx] + delta as f32 * KEYBOARD_STEP_DB;
            let next = round_tenth(raw).clamp(EQ_MIN_DB, EQ_MAX_DB);
            s.set_eq_band(idx, next, true);
        })
        .on_step_limit(move |s: &mut AppState, to_max: bool, tx| {
            tx.instant();
            s.set_eq_band(idx, if to_max { EQ_MAX_DB } else { EQ_MIN_DB }, true);
        })
        .on_set_value(move |s: &mut AppState, val: f64, tx| {
            tx.instant();
            let next = round_tenth(val as f32).clamp(EQ_MIN_DB, EQ_MAX_DB);
            s.set_eq_band(idx, next, true);
        });

    let track = k.focus_ring(
        k.interactive_with(track, k.alpha(k.c.hover, 0.55), Color::TRANSPARENT),
        2.0,
        0.0,
    );

    let freq_font = TextStyle {
        size: if is_narrow { 9.5 } else { 10.5 },
        line_height: 14.0,
        ..ty::mono_time(k)
    };
    let freq_el = text(freq_label)
        .key(format!("eq-band-freq-{idx}"))
        .font(freq_font)
        .color(if is_enabled {
            k.c.text_muted
        } else {
            k.c.text_faint
        })
        .single_line()
        .a11y_hidden();

    col()
        .key(format!("eq-band-col-{idx}"))
        .w_full()
        .items_center()
        .gap(6.0)
        .child(readout)
        .child(track)
        .child(freq_el)
}

fn footer_row(s: &AppState, k: &Kit, is_narrow: bool) -> El {
    let mut left = row()
        .key("eq-footer-left")
        .center_y()
        .gap(sp::SM)
        .child(Keybind::new(&["⌘", "E"]).build(k));

    if !is_narrow {
        left = left.child(
            text("10-Band Parametric")
                .font(k.ty.text_xsmall)
                .color(k.c.text_muted),
        );
    }

    if s.eq.enabled && s.eq.preamp_db.abs() >= 0.05 {
        left = left.child(
            Badge::new(format!("Preamp {:+.1} dB", s.eq.preamp_db))
                .variant(BadgeVariant::Neutral)
                .mono()
                .build(k)
                .key("eq-preamp-badge"),
        );
    }

    let done_btn = Button::new("Done")
        .variant(ButtonVariant::Submit)
        .control_size(ControlSize::Regular)
        .on_press_tx(|s: &mut AppState, tx| {
            tx.instant();
            s.close_eq_panel();
            tx.blur();
        })
        .build(k)
        .key("eq-done")
        .press_scale(theme::PRESS_SCALE_CONTROL);

    row()
        .key("eq-footer")
        .w_full()
        .justify_between()
        .center_y()
        .gap(if is_narrow { sp::SM } else { sp::MD })
        .child(left)
        .child(done_btn)
}

fn encode_drag_pre(db: f32, enabled: bool) -> f32 {
    db + if enabled { 100.0 } else { -100.0 }
}

fn decode_drag_pre(data: f32) -> (f32, bool) {
    if data >= 0.0 {
        (data - 100.0, true)
    } else {
        (data + 100.0, false)
    }
}

fn handle_band_drag(idx: usize, s: &mut AppState, d: &mut Drag, tx: &mut Tx) {
    let travel = (d.h - KNOB_D).max(1.0);
    let start_y = d.start_y;
    let knob_center_for = |db: f32| KNOB_R + db_to_frac(db) * travel;
    let grabbed_knob = |pre_db: f32| (start_y - knob_center_for(pre_db)).abs() <= KNOB_R + KNOB_GRAB_SLOP;
    let grab_offset = |pre_db: f32| {
        if grabbed_knob(pre_db) {
            start_y - knob_center_for(pre_db)
        } else {
            0.0
        }
    };

    match d.phase {
        Phase::Down => {
            let pre_db = s.eq.bands[idx].clamp(EQ_MIN_DB, EQ_MAX_DB);
            d.data = encode_drag_pre(pre_db, s.eq.enabled);
            d.set_data_xy([0.0, 0.0]);
            if !grabbed_knob(pre_db) && d.clicks < 2 {
                let next_db = y_to_db(d.y, d.h, true);
                s.set_eq_band(idx, next_db, false);
            }
        }
        Phase::Move => {
            tx.instant();
            let (pre_db, _) = decode_drag_pre(d.data);
            d.set_data_xy([1.0, 0.0]);
            let next_db = y_to_db(d.y - grab_offset(pre_db), d.h, true);
            s.set_eq_band(idx, next_db, false);
        }
        Phase::Up => {
            let (pre_db, pre_enabled) = decode_drag_pre(d.data);
            let did_move = d.data_xy()[0] > 0.5;
            if d.cancelled() {
                s.restore_eq_drag_cancel(idx, pre_db, pre_enabled);
            } else if grabbed_knob(pre_db) && !did_move {
                // Keep exact pre-drag state on a stationary click on the knob.
            } else if !grabbed_knob(pre_db) && d.clicks >= 2 && !did_move {
                // Double-click on the rail is handled by on_double_press_tx.
            } else {
                let next_db = y_to_db(d.y - grab_offset(pre_db), d.h, true);
                s.set_eq_band(idx, next_db, true);
            }
        }
    }
}

fn chart_db_to_y(db: f32, pad_t: f32, plot_h: f32) -> f32 {
    let clamped = db.clamp(-CHART_DB_LIMIT, CHART_DB_LIMIT);
    pad_t + ((CHART_DB_LIMIT - clamped) / (2.0 * CHART_DB_LIMIT)) * plot_h
}

fn db_to_frac(db: f32) -> f32 {
    let span = EQ_MAX_DB - EQ_MIN_DB;
    if span <= 0.0 {
        return 0.5;
    }
    ((EQ_MAX_DB - db.clamp(EQ_MIN_DB, EQ_MAX_DB)) / span).clamp(0.0, 1.0)
}

fn y_to_db(y: f32, track_h: f32, snap_zero: bool) -> f32 {
    let travel = (track_h - KNOB_D).max(1.0);
    let frac = ((y - KNOB_R) / travel).clamp(0.0, 1.0);
    let raw = EQ_MAX_DB - frac * (EQ_MAX_DB - EQ_MIN_DB);
    if snap_zero && raw.abs() <= ZERO_SNAP_DB {
        0.0
    } else {
        round_tenth(raw).clamp(EQ_MIN_DB, EQ_MAX_DB)
    }
}

fn round_tenth(v: f32) -> f32 {
    let rounded = (v * 10.0).round() / 10.0;
    if rounded.abs() < 0.05 { 0.0 } else { rounded }
}

fn format_db(db: f32) -> String {
    let rounded = round_tenth(db);
    if rounded == 0.0 {
        "0.0".to_string()
    } else if rounded > 0.0 {
        format!("+{rounded:.1}")
    } else {
        format!("{rounded:.1}")
    }
}

fn format_db_compact(db: f32) -> String {
    let rounded = round_tenth(db);
    if rounded == 0.0 {
        "0".to_string()
    } else if (rounded - rounded.round()).abs() < 0.05 || rounded.abs() >= 9.95 {
        let whole = rounded.round() as i32;
        if whole > 0 {
            format!("+{whole}")
        } else {
            format!("{whole}")
        }
    } else if rounded > 0.0 {
        format!("+{rounded:.1}")
    } else {
        format!("{rounded:.1}")
    }
}

fn dot(shape: Shape, at: [f32; 2], diameter: f32, color: Color) -> Shape {
    shape.line(at, [at[0] + 1e-3, at[1]], diameter, LineCap::Round, color)
}
