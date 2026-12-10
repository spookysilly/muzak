use rune::{Anim, Curve, El, el};
use rune_kit::{Kit, Menu, MenuItem};

use crate::models::{BrowseKind, ContextMenuTarget, PlaybackStatus, ShareTarget, ToastTone};
use crate::state::AppState;
use crate::theme::{self, icons};

pub fn overlay(s: &AppState, k: &Kit, overlays: &mut Vec<El>) {
    let Some(ref state) = s.context_menu else {
        return;
    };

    let mut menu = Menu::new("item-context")
        .label("Item actions")
        .at(state.point.x, state.point.y)
        .open(true)
        .min_width(216.0)
        .max_width(268.0)
        .padding(4.0)
        .separator_spacing(4.0, 4.0)
        .inner_border(1.0)
        .on_close_tx(|s: &mut AppState, _tx| {
            s.close_context_menu();
        })
        .modal_wheel_outside(true)
        .modal_secondary_repost(true);

    match &state.target {
        ContextMenuTarget::Track {
            track,
            queue_index,
            playlist_browse_id,
        } => {
            let is_current = s.is_track_current_for(track.provider, &track.video_id);
            let is_playing_this = is_current
                && matches!(
                    s.playback.status,
                    PlaybackStatus::Playing | PlaybackStatus::Buffering
                );
            let is_liked = s.is_track_liked_for(track.provider, &track.video_id, track.is_liked);
            let share_target = ShareTarget::from_track(track);
            let queue_index = *queue_index;

            if is_playing_this {
                menu = menu.item(
                    MenuItem::new("Pause")
                        .key("ctx-play-pause")
                        .icon(&icons::PAUSE)
                        .on_select_tx(|s: &mut AppState, tx| {
                            tx.instant();
                            s.close_context_menu();
                            s.pause();
                        }),
                );
            } else if is_current {
                menu = menu.item(
                    MenuItem::new("Play")
                        .key("ctx-play-pause")
                        .icon(&icons::PLAY)
                        .on_select_tx(|s: &mut AppState, tx| {
                            tx.instant();
                            s.close_context_menu();
                            s.play();
                        }),
                );
            } else {
                let play_label = if s.current_track().is_some() {
                    "Play Now"
                } else {
                    "Play"
                };
                let track_play = track.clone();
                menu = menu.item(
                    MenuItem::new(play_label)
                        .key("ctx-play-pause")
                        .icon(&icons::PLAY)
                        .on_select_tx(move |s: &mut AppState, tx| {
                            tx.instant();
                            s.close_context_menu();
                            if let Some(q_idx) = queue_index
                                && s.queue.get(q_idx).is_some_and(|t| {
                                    t.provider == track_play.provider
                                        && t.video_id == track_play.video_id
                                })
                            {
                                s.play_queue_index(q_idx);
                            } else {
                                s.play_track_now(track_play.clone());
                            }
                        }),
                );
            }

            let track_next = track.clone();
            menu = menu.item(
                MenuItem::new("Play Next")
                    .key("ctx-play-next")
                    .icon(&icons::PLAY_NEXT)
                    .on_select_tx(move |s: &mut AppState, tx| {
                        s.close_context_menu();
                        let started = s.play_next(track_next.clone());
                        if !started {
                            s.show_toast(
                                "play-next",
                                "Playing next",
                                Some(track_next.title.clone()),
                                ToastTone::Neutral,
                                tx,
                            );
                        }
                    }),
            );

            let track_queue = track.clone();
            menu = menu.item(
                MenuItem::new("Add to Queue")
                    .key("ctx-add-queue")
                    .icon(&icons::ADD_QUEUE)
                    .on_select_tx(move |s: &mut AppState, tx| {
                        s.close_context_menu();
                        s.enqueue_track(track_queue.clone());
                        s.show_toast(
                            "add-queue",
                            "Added to queue",
                            Some(track_queue.title.clone()),
                            ToastTone::Neutral,
                            tx,
                        );
                    }),
            );

            let track_radio = track.clone();
            menu = menu.item(
                MenuItem::new("Start Radio")
                    .key("ctx-start-radio")
                    .icon(&icons::RADIO)
                    .on_select_tx(move |s: &mut AppState, tx| {
                        tx.instant();
                        s.close_context_menu();
                        s.play_track_with_options(track_radio.clone(), true);
                    }),
            );

            menu = menu.separator_keyed("ctx-sep-like");

            let mut has_middle_group = false;
            if s.is_provider_authenticated(track.provider) || s.is_demo_scene {
                let provider = track.provider;
                let video_id = track.video_id.clone();
                let like_title = track.title.clone();
                menu = menu.item(
                    MenuItem::new(if is_liked { "Remove Like" } else { "Like" })
                        .key("ctx-toggle-like")
                        .icon(if is_liked {
                            &icons::HEART_FILLED
                        } else {
                            &icons::HEART
                        })
                        .on_select_tx(move |s: &mut AppState, tx| {
                            s.close_context_menu();
                            s.toggle_like_track_for(provider, video_id.clone(), is_liked);
                            if !is_liked {
                                s.show_toast(
                                    "like-track",
                                    "Added to Liked Songs",
                                    Some(like_title.clone()),
                                    ToastTone::Success,
                                    tx,
                                );
                            } else {
                                s.show_toast(
                                    "like-track",
                                    "Removed from Liked Songs",
                                    Some(like_title.clone()),
                                    ToastTone::Neutral,
                                    tx,
                                );
                            }
                        }),
                );
                let track_add = track.clone();
                menu = menu.item(
                    MenuItem::new("Add to Playlist...")
                        .key("ctx-add-playlist")
                        .icon(&icons::PLAYLIST_ADD)
                        .on_select_tx(move |s: &mut AppState, tx| {
                            tx.instant();
                            s.close_context_menu();
                            s.open_add_to_playlist_modal(track_add.clone(), tx);
                        }),
                );
                has_middle_group = true;
            }

            if !track.artist.trim().is_empty() {
                let track_artist = track.clone();
                menu = menu.item(
                    MenuItem::new("Go to Artist")
                        .key("ctx-go-artist")
                        .icon(&icons::ARTIST)
                        .on_select_tx(move |s: &mut AppState, tx| {
                            tx.instant();
                            s.close_context_menu();
                            s.open_artist_for_track(&track_artist);
                        }),
                );
                has_middle_group = true;
            }

            if track.album.as_deref().is_some_and(|a| !a.trim().is_empty()) {
                let track_album = track.clone();
                menu = menu.item(
                    MenuItem::new("Go to Album")
                        .key("ctx-go-album")
                        .icon(&icons::ALBUM)
                        .on_select_tx(move |s: &mut AppState, tx| {
                            tx.instant();
                            s.close_context_menu();
                            s.open_album_for_track(&track_album);
                        }),
                );
                has_middle_group = true;
            }

            if has_middle_group {
                menu = menu.separator_keyed("ctx-sep-share");
            }

            menu = menu.item(
                MenuItem::new("Copy Link")
                    .key("ctx-copy-link")
                    .icon(&icons::LINK)
                    .badge("⇧ ⌘ C")
                    .on_select_tx(move |s: &mut AppState, tx| {
                        s.close_context_menu();
                        let _ = s.copy_share_target(&share_target, false, tx);
                    }),
            );

            let mut has_remove_sep = false;
            if let Some(q_idx) = queue_index
                && s.valid_upcoming_queue_index_for(q_idx, track.provider, &track.video_id)
            {
                let remove_provider = track.provider;
                let remove_vid = track.video_id.clone();
                menu = menu.separator_keyed("ctx-sep-remove").item(
                    MenuItem::new("Remove from Queue")
                        .key("ctx-remove-queue")
                        .icon(&icons::TRASH)
                        .danger(true)
                        .on_select_tx(move |s: &mut AppState, tx| {
                            s.close_context_menu();
                            if s.remove_upcoming_queue_track_for(q_idx, remove_provider, &remove_vid) {
                                s.show_toast(
                                    "remove-queue",
                                    "Removed from queue",
                                    None,
                                    ToastTone::Neutral,
                                    tx,
                                );
                            }
                        }),
                );
                has_remove_sep = true;
            }

            if let Some(pl_id) = playlist_browse_id.as_deref()
                && s.is_editable_playlist(track.provider, pl_id)
            {
                let pl_id_clone = pl_id.to_string();
                let track_remove = track.clone();
                if !has_remove_sep {
                    menu = menu.separator_keyed("ctx-sep-remove");
                }
                menu = menu.item(
                    MenuItem::new("Remove from Playlist")
                        .key("ctx-remove-playlist")
                        .icon(&icons::TRASH)
                        .danger(true)
                        .on_select_tx(move |s: &mut AppState, tx| {
                            s.close_context_menu();
                            s.remove_track_from_playlist(
                                pl_id_clone.clone(),
                                track_remove.clone(),
                                tx,
                            );
                        }),
                );
            }
        }
        ContextMenuTarget::Browse(browse) => {
            let browse_open = browse.clone();
            let share_target = ShareTarget::from_browse(browse);
            menu = menu.item(
                MenuItem::new("Open")
                    .key("ctx-open")
                    .icon(&icons::OPEN_ITEM)
                    .on_select_tx(move |s: &mut AppState, tx| {
                        tx.instant();
                        s.close_context_menu();
                        s.open_browse_summary(&browse_open);
                    }),
            );

            if browse.kind == BrowseKind::Album
                && AppState::has_resolvable_artist_for_browse(browse)
            {
                let browse_artist = browse.clone();
                menu = menu.item(
                    MenuItem::new("Go to Artist")
                        .key("ctx-go-artist")
                        .icon(&icons::ARTIST)
                        .on_select_tx(move |s: &mut AppState, tx| {
                            tx.instant();
                            s.close_context_menu();
                            s.open_artist_for_browse(&browse_artist);
                        }),
                );
            }

            menu = menu
                .separator_keyed("ctx-sep-share")
                .item(
                    MenuItem::new("Copy Link")
                        .key("ctx-copy-link")
                        .icon(&icons::LINK)
                        .badge("⇧ ⌘ C")
                        .on_select_tx(move |s: &mut AppState, tx| {
                            s.close_context_menu();
                            let _ = s.copy_share_target(&share_target, false, tx);
                        }),
                );
        }
    }

    let before = overlays.len();
    menu.build_overlay(k, overlays);
    if overlays.len() > before
        && let Some(surface) = overlays.last_mut()
    {
        let built = std::mem::replace(surface, el());
        *surface = built.transition_motion(
            Anim::INSTANT,
            Curve::tween(0.10, theme::STRONG_EASE_OUT),
        );
    }
}
