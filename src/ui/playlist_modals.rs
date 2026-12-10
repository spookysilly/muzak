use rune::{Cursor, El, ScrollSpec, col, el, icon, row, text};
use rune_kit::{
    Badge, BadgeVariant, Button, ButtonVariant, Callout, ControlSize, Dialog, Divider, Kit,
    SegmentedControl, Spinner, State, TextArea, TextInput,
};

use crate::models::{MusicProvider, PlaylistPrivacy};
use crate::state::AppState;
use crate::theme::{self, icons, rad, sp};

pub const CREATE_PLAYLIST_TITLE_KEY: &str = "create-playlist-title";
pub const ADD_TO_PLAYLIST_FILTER_KEY: &str = "add-to-playlist-filter";

pub fn create_playlist_dialog(s: &AppState, k: &Kit, overlays: &mut Vec<El>) {
    let Some(ref modal) = s.create_playlist_modal else {
        return;
    };

    let is_submitting = modal.is_submitting;
    let can_submit = !is_submitting && !s.create_playlist_title_input.text.trim().is_empty();

    let mut body = col()
        .key("create-playlist-body")
        .w_full()
        .px(20.0)
        .pb(16.0)
        .gap(14.0);

    if let Some(ref track) = modal.seed_track {
        let seed_card = row()
            .key("create-playlist-seed-track")
            .w_full()
            .fill(k.c.bg_base)
            .border(1.0, k.c.border_muted)
            .radius(rad::LG)
            .px(10.0)
            .py(8.0)
            .gap(10.0)
            .center_y()
            .child(super::views::cover_art(
                s,
                k,
                track.thumbnail_url.as_deref(),
                32.0,
                k.radius.md,
                "create-playlist-seed-art",
            ))
            .child(
                col()
                    .grow(1.0)
                    .min_w(0.0)
                    .gap(1.0)
                    .child(
                        text(track.title.clone())
                            .font(k.ty.ui_medium)
                            .color(k.c.text_base)
                            .truncate(),
                    )
                    .child(
                        text(track.artist.clone())
                            .font(k.ty.text_xsmall)
                            .color(k.c.text_muted)
                            .truncate(),
                    ),
            )
            .child(
                Badge::new("Adding song")
                    .variant(BadgeVariant::Subtle)
                    .build(k)
                    .key("create-playlist-seed-badge"),
            );
        body = body.child(seed_card);
    }

    let title_input = TextInput::new(&s.create_playlist_title_input)
        .label("Playlist name")
        .placeholder("Playlist name")
        .height(36.0)
        .width(None)
        .autofocus()
        .disabled(is_submitting)
        .invalid(modal.error.is_some())
        .caret_color(theme::accent_text(k))
        .selection_color(theme::accent_soft(k))
        .on_edit(|s: &mut AppState| &mut s.create_playlist_title_input)
        .on_change(|s: &mut AppState, _| {
            if let Some(ref mut m) = s.create_playlist_modal {
                m.error = None;
            }
        })
        .on_submit(|s: &mut AppState, tx| {
            tx.instant();
            s.submit_create_playlist(tx);
        })
        .build(k)
        .key(CREATE_PLAYLIST_TITLE_KEY);

    let name_field = col()
        .key("create-playlist-name-field")
        .w_full()
        .gap(6.0)
        .child(
            text("Name")
                .font(k.ty.small_medium)
                .color(k.c.text_muted),
        )
        .child(title_input);

    let desc_input = TextArea::new(&s.create_playlist_description_input)
        .label("Description")
        .placeholder("Optional description")
        .width(None)
        .rows(2)
        .max_height(72.0)
        .disabled(is_submitting)
        .caret_color(theme::accent_text(k))
        .selection_color(theme::accent_soft(k))
        .on_edit(|s: &mut AppState| &mut s.create_playlist_description_input)
        .on_change(|s: &mut AppState, _| {
            if let Some(ref mut m) = s.create_playlist_modal {
                m.error = None;
            }
        })
        .build(k)
        .key("create-playlist-description");

    let desc_field = col()
        .key("create-playlist-desc-field")
        .w_full()
        .gap(6.0)
        .child(
            text("Description")
                .font(k.ty.small_medium)
                .color(k.c.text_muted),
        )
        .child(desc_input);

    let visibility_control = if modal.provider == MusicProvider::Spotify {
        let labels = [
            PlaylistPrivacy::Private.label(),
            PlaylistPrivacy::Public.label(),
        ];
        let selected = Some(if modal.privacy.is_spotify_public() { 1 } else { 0 });
        let mut control = SegmentedControl::new(&labels, selected)
            .fit()
            .label("Visibility")
            .on_pick(|s: &mut AppState, idx, tx| {
                tx.instant();
                if s.create_playlist_modal
                    .as_ref()
                    .is_some_and(|m| m.is_submitting)
                {
                    return;
                }
                let privacy = if idx == 1 {
                    PlaylistPrivacy::Public
                } else {
                    PlaylistPrivacy::Private
                };
                s.set_create_playlist_privacy(privacy);
            });
        if is_submitting {
            control = control
                .segment_state(0, State::Disabled)
                .segment_state(1, State::Disabled);
        }
        control.build(k).key("create-playlist-privacy-spotify")
    } else {
        let labels: [&str; 3] = PlaylistPrivacy::ALL.map(PlaylistPrivacy::label);
        let mut control = SegmentedControl::new(&labels, Some(modal.privacy.index()))
            .fit()
            .label("Visibility")
            .on_pick(|s: &mut AppState, idx, tx| {
                tx.instant();
                if s.create_playlist_modal
                    .as_ref()
                    .is_some_and(|m| m.is_submitting)
                {
                    return;
                }
                if let Some(privacy) = PlaylistPrivacy::from_index(idx) {
                    s.set_create_playlist_privacy(privacy);
                }
            });
        if is_submitting {
            control = control
                .segment_state(0, State::Disabled)
                .segment_state(1, State::Disabled)
                .segment_state(2, State::Disabled);
        }
        control.build(k).key("create-playlist-privacy-ytm")
    };

    let visibility_row = row()
        .key("create-playlist-visibility-row")
        .w_full()
        .justify_between()
        .center_y()
        .gap(12.0)
        .child(
            text("Visibility")
                .font(k.ty.small_medium)
                .color(k.c.text_muted),
        )
        .child(visibility_control);

    body = body
        .child(name_field)
        .child(desc_field)
        .child(visibility_row);

    if s.has_multiple_connected_providers() && modal.seed_track.is_none() {
        let mut provider_control =
            SegmentedControl::new(&["YouTube Music", "Spotify"], Some(modal.provider.index()))
                .fit()
                .label("Service")
                .on_pick(|s: &mut AppState, idx, tx| {
                    tx.instant();
                    if s.create_playlist_modal
                        .as_ref()
                        .is_some_and(|m| m.is_submitting)
                    {
                        return;
                    }
                    s.set_create_playlist_provider(MusicProvider::from_index(idx));
                });
        if is_submitting {
            provider_control = provider_control
                .segment_state(0, State::Disabled)
                .segment_state(1, State::Disabled);
        }
        let service_row = row()
            .key("create-playlist-service-row")
            .w_full()
            .justify_between()
            .center_y()
            .gap(12.0)
            .child(
                text("Service")
                    .font(k.ty.small_medium)
                    .color(k.c.text_muted),
            )
            .child(provider_control.build(k).key("create-playlist-provider"));
        body = body.child(service_row);
    }

    if let Some(ref err) = modal.error {
        body = body.child(
            Callout::danger()
                .role("alert")
                .description(err.clone())
                .build(k)
                .key("create-playlist-error"),
        );
    }

    let footer_left = if is_submitting {
        row()
            .key("create-playlist-submitting")
            .center_y()
            .child(
                Spinner::new()
                    .size(14.0)
                    .color(theme::accent_icon(k))
                    .build(k),
            )
    } else {
        row().key("create-playlist-footer-spacer")
    };

    let cancel_btn = Button::new("Cancel")
        .variant(ButtonVariant::Neutral)
        .control_size(ControlSize::Regular)
        .disabled(is_submitting)
        .on_press_tx(|s: &mut AppState, tx| {
            tx.instant();
            s.close_create_playlist_modal();
            tx.blur();
        })
        .build(k)
        .key("create-playlist-cancel")
        .press_scale(theme::PRESS_SCALE_CONTROL);

    let submit_btn = Button::new(if is_submitting {
        "Creating..."
    } else {
        "Create"
    })
    .variant(ButtonVariant::Submit)
    .control_size(ControlSize::Regular)
    .disabled(!can_submit)
    .on_press_tx(|s: &mut AppState, tx| {
        tx.instant();
        s.submit_create_playlist(tx);
    })
    .build(k)
    .key("create-playlist-submit")
    .press_scale(theme::PRESS_SCALE_CONTROL);

    let footer_actions = row()
        .key("create-playlist-footer-actions")
        .center_y()
        .gap(sp::SM)
        .child(cancel_btn)
        .child(submit_btn);

    let footer = row()
        .key("create-playlist-footer")
        .w_full()
        .justify_between()
        .center_y()
        .gap(sp::SM)
        .child(footer_left)
        .child(footer_actions);

    Dialog::new("create-playlist", "New Playlist")
        .open(true)
        .width(440.0)
        .fit()
        .close_disabled(is_submitting)
        .on_close(|s: &mut AppState| s.close_create_playlist_modal())
        .child(body)
        .footer(footer)
        .footer_fill(k.c.layer_02)
        .build(k, overlays);
}

pub fn add_to_playlist_dialog(s: &AppState, k: &Kit, overlays: &mut Vec<El>) {
    let Some(ref modal) = s.add_to_playlist_modal else {
        return;
    };

    let is_any_submitting = modal.submitting_playlist_id.is_some();

    let mut track_strip = row()
        .key("add-to-playlist-track")
        .w_full()
        .center_y()
        .gap(10.0)
        .child(super::views::cover_art(
            s,
            k,
            modal.track.thumbnail_url.as_deref(),
            36.0,
            k.radius.md,
            "add-to-playlist-track-art",
        ))
        .child(
            col()
                .grow(1.0)
                .min_w(0.0)
                .gap(1.0)
                .child(
                    text(modal.track.title.clone())
                        .font(k.ty.ui_medium)
                        .color(k.c.text_base)
                        .truncate(),
                )
                .child(
                    text(modal.track.artist.clone())
                        .font(k.ty.text_xsmall)
                        .color(k.c.text_muted)
                        .truncate(),
                ),
        );

    if s.has_multiple_connected_providers() {
        track_strip = track_strip.child(
            Badge::new(modal.track.provider.short_label())
                .variant(BadgeVariant::Subtle)
                .build(k)
                .key("add-to-playlist-provider-badge"),
        );
    }

    let has_query = !s.add_to_playlist_filter_input.text.is_empty();
    let mut filter_input = TextInput::new(&s.add_to_playlist_filter_input)
        .label("Filter playlists")
        .placeholder("Filter playlists...")
        .leading_icon(&icons::SEARCH)
        .leading_icon_size(14.0)
        .height(32.0)
        .width(None)
        .autofocus()
        .disabled(is_any_submitting)
        .caret_color(theme::accent_text(k))
        .selection_color(theme::accent_soft(k))
        .on_edit(|s: &mut AppState| &mut s.add_to_playlist_filter_input);

    if has_query && !is_any_submitting {
        filter_input = filter_input
            .clear_button()
            .clear_button_label("Clear playlist filter")
            .on_action(|s: &mut AppState, tx| {
                tx.instant();
                s.add_to_playlist_filter_input.clear();
            });
    }

    let header_block = col()
        .key("add-to-playlist-header")
        .w_full()
        .px(20.0)
        .pb(12.0)
        .gap(10.0)
        .child(track_strip)
        .child(filter_input.build(k).key(ADD_TO_PLAYLIST_FILTER_KEY));

    let new_tile = el()
        .size(36.0, 36.0)
        .radius(k.radius.md)
        .fill(theme::accent_soft(k))
        .border(1.0, theme::accent_border(k))
        .center()
        .a11y_hidden()
        .child(icon(&icons::PLUS, 16.0).color(theme::accent_icon(k)));

    let mut new_row = row()
        .key("add-to-playlist-new")
        .role("button")
        .label("New Playlist")
        .focusable(!is_any_submitting)
        .press_on_return()
        .disabled(is_any_submitting)
        .w_full()
        .h(52.0)
        .px(8.0)
        .gap(10.0)
        .center_y()
        .radius(rad::LG)
        .child(new_tile)
        .child(
            text("New Playlist...")
                .grow(1.0)
                .min_w(0.0)
                .font(k.ty.ui_medium)
                .color(k.c.text_base)
                .truncate()
                .a11y_hidden(),
        );

    if !is_any_submitting {
        new_row = k
            .focus_ring(k.interactive(new_row), 2.0, 1.0)
            .press_scale(theme::PRESS_SCALE_ROW)
            .cursor(Cursor::Pointer)
            .on_press_tx(|s: &mut AppState, tx| {
                tx.instant();
                s.transition_add_to_create_playlist(tx);
            });
    } else {
        new_row = k.disabled_dim(new_row, true);
    }

    let mut list_col = col()
        .key("add-to-playlist-list")
        .w_full()
        .px(12.0)
        .py(8.0)
        .gap(2.0)
        .child(new_row)
        .child(
            el().key("add-to-playlist-new-divider")
                .w_full()
                .px(8.0)
                .py(4.0)
                .child(Divider::horizontal().build(k)),
        );

    let playlists =
        s.compatible_playlists_for_track(&modal.track, &s.add_to_playlist_filter_input.text);
    if s.is_loading_library_for(modal.track.provider) && !has_query && playlists.is_empty() {
        list_col = list_col.child(
            row()
                .key("add-to-playlist-loading")
                .w_full()
                .py(32.0)
                .center()
                .gap(sp::SM)
                .child(
                    Spinner::new()
                        .size(14.0)
                        .color(theme::accent_icon(k))
                        .build(k),
                )
                .child(
                    text("Loading playlists...")
                        .font(k.ty.ui)
                        .color(k.c.text_muted),
                ),
        );
    } else if playlists.is_empty() {
        let empty_msg = if s.add_to_playlist_filter_input.text.trim().is_empty() {
            "No playlists yet."
        } else {
            "No matching playlists."
        };
        list_col = list_col.child(
            col()
                .key("add-to-playlist-empty")
                .w_full()
                .py(32.0)
                .center()
                .child(text(empty_msg).font(k.ty.ui).color(k.c.text_muted)),
        );
    } else {
        let track_for_add = modal.track.clone();
        for pl in playlists {
            let is_submitting_this =
                modal.submitting_playlist_id.as_deref() == Some(pl.browse_id.as_str());
            let mut meta = col()
                .grow(1.0)
                .min_w(0.0)
                .gap(1.0)
                .child(
                    text(pl.title.clone())
                        .font(k.ty.ui_medium)
                        .color(k.c.text_base)
                        .truncate()
                        .a11y_hidden(),
                );
            if !pl.subtitle.trim().is_empty() {
                meta = meta.child(
                    text(pl.subtitle.trim().to_string())
                        .font(k.ty.text_xsmall)
                        .color(k.c.text_muted)
                        .truncate()
                        .a11y_hidden(),
                );
            }

            let trailing = if is_submitting_this {
                Spinner::new()
                    .size(14.0)
                    .color(theme::accent_icon(k))
                    .build(k)
            } else {
                icon(&icons::PLUS, 14.0)
                    .color(k.c.icon_faint)
                    .a11y_hidden()
            };

            let pl_title = pl.title.clone();
            let row_key = format!("add-pl-row-{}-{}", pl.provider.id(), pl.browse_id);
            let art_key = format!("add-pl-art-{}-{}", pl.provider.id(), pl.browse_id);
            let mut item_row = row()
                .key(row_key)
                .role("button")
                .label(pl_title)
                .focusable(!is_any_submitting)
                .press_on_return()
                .disabled(is_any_submitting)
                .w_full()
                .h(52.0)
                .px(8.0)
                .gap(10.0)
                .center_y()
                .radius(rad::LG)
                .child(super::views::cover_art(
                    s,
                    k,
                    pl.thumbnail_url.as_deref(),
                    36.0,
                    k.radius.md,
                    art_key,
                ))
                .child(meta)
                .child(el().size(20.0, 20.0).center().child(trailing));

            if !is_any_submitting {
                let pl_clone = pl.clone();
                let track_clone = track_for_add.clone();
                item_row = k
                    .focus_ring(k.interactive(item_row), 2.0, 1.0)
                    .press_scale(theme::PRESS_SCALE_ROW)
                    .cursor(Cursor::Pointer)
                    .on_press_tx(move |s: &mut AppState, tx| {
                        s.add_track_to_playlist(pl_clone.clone(), track_clone.clone(), tx);
                    });
            } else {
                item_row = k.disabled_dim(item_row, !is_submitting_this);
            }

            list_col = list_col.child(item_row);
        }
    }

    let scroll_col = col()
        .key("add-to-playlist-scroll")
        .grow(1.0)
        .shrink()
        .min_h(0.0)
        .w_full()
        .scroll(ScrollSpec {
            stick_bottom: false,
        })
        .scroll_edge_fade(12.0)
        .child(list_col);

    let scroll_frame = el()
        .key("add-to-playlist-scroll-frame")
        .grow(1.0)
        .shrink()
        .min_h(0.0)
        .w_full()
        .child(k.scroll_bar(scroll_col));

    let cancel_btn = Button::new("Cancel")
        .variant(ButtonVariant::Neutral)
        .control_size(ControlSize::Regular)
        .disabled(is_any_submitting)
        .on_press_tx(|s: &mut AppState, tx| {
            tx.instant();
            s.close_add_to_playlist_modal();
            tx.blur();
        })
        .build(k)
        .key("add-to-playlist-cancel")
        .press_scale(theme::PRESS_SCALE_CONTROL);

    let footer = row()
        .key("add-to-playlist-footer")
        .w_full()
        .justify_end()
        .center_y()
        .child(cancel_btn);

    let mut dlg = Dialog::new("add-to-playlist", "Add to Playlist")
        .open(true)
        .width(440.0)
        .height(460.0)
        .close_disabled(is_any_submitting)
        .on_close(|s: &mut AppState| s.close_add_to_playlist_modal())
        .child(header_block)
        .child(Divider::horizontal().build(k))
        .child(scroll_frame);

    if let Some(ref err) = modal.error {
        dlg = dlg.child(
            el().key("add-to-playlist-error-wrap")
                .w_full()
                .px(20.0)
                .pb(12.0)
                .child(
                    Callout::danger()
                        .role("alert")
                        .description(err.clone())
                        .build(k)
                        .key("add-to-playlist-error"),
                ),
        );
    }

    dlg.footer(footer)
        .footer_fill(k.c.bg_deep)
        .build(k, overlays);
}
