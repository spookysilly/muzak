use rune::{El, icon};
use rune_kit::{Kit, Toast, ToastEvent, ToastRegion};

use crate::models::ToastTone;
use crate::state::AppState;
use crate::theme::{self, icons};

pub fn overlay(s: &AppState, k: &Kit, overlays: &mut Vec<El>) {
    let entries = s.toasts.entries();

    let mut region = ToastRegion::new()
        .pin(None, None, Some(24.0), Some(100.0))
        .gap(8.0);

    let start = entries.len().saturating_sub(2);
    for entry in &entries[start..] {
        let msg = &entry.options;
        let lead_icon = match msg.tone {
            ToastTone::Success => icon(&icons::CHECK, 15.0).color(k.c.success.icon),
            ToastTone::Neutral => icon(&icons::QUEUE, 15.0).color(theme::accent_icon(k)),
            ToastTone::Danger => icon(&icons::CLOSE, 15.0).color(k.c.danger.icon),
        };
        let is_long_title_only = msg.subtitle.is_none() && msg.title.chars().count() > 22;
        let width = if msg.subtitle.is_some() || is_long_title_only {
            312.0
        } else {
            208.0
        };

        let mut toast = Toast::new(format!("toast-{}", entry.id), msg.title.clone())
            .lead(lead_icon)
            .width(width);
        if is_long_title_only {
            toast = toast.wrap_title(true);
        }
        if let Some(ref sub) = msg.subtitle {
            toast = toast.description(sub.clone());
        }

        region = region.toast(toast.build(k).border(1.0, k.alpha(k.c.std_border, 0.5)));
    }

    let region_el = region.build(k).on_hover_change(|s: &mut AppState, inside, tx| {
        tx.live_only();
        if s.toasts.entries().is_empty() {
            return;
        }
        let ev = if inside {
            ToastEvent::PointerOver { now: tx.clock() }
        } else {
            ToastEvent::PointerLeft { now: tx.clock() }
        };
        s.step_toast_event(ev, tx);
    });
    overlays.push(region_el);
}
