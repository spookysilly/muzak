use std::sync::Arc;

use rune::{
    Align, Beat, Color, Cursor, Direction, Easing, El, Icon, PointerPress, Sequence, SurfaceFit,
    TextStyle, Tx, col, el, icon, row, text,
};
use rune_kit::{
    Badge, BadgeVariant, Button, ButtonSkin, ButtonVariant, Callout, ControlSize, Divider,
    IconButton, IconButtonVariant, Kit, Link, LinkUnderline, LinkVariant, SegmentedControl,
    Spinner, State,
};

use crate::models::{
    BrowseKind, BrowseSummary, ContextMenuTarget, HomeShelf, MusicProvider, NavTab, PlaybackStatus,
    SearchFilter, SearchResults, ShareTarget, ShelfItem, ShelfLayout, ToastTone, Track,
};
use crate::state::{AppState, SearchLikedMatches};
use crate::theme::{self, icons, rad, sp, ty};

const SEARCH_SUGGESTIONS: &[&str] = &[
    "Daft Punk",
    "Tame Impala",
    "Nujabes",
    "Khruangbin",
    "Radiohead",
];

/// Bottom padding of every page's view container.
pub const VIEW_PAD_B: f32 = 36.0;

pub fn active_view(s: &AppState, k: &Kit, is_compact: bool, content_w: f32) -> El {
    let content = match s.active_tab {
        NavTab::Home => home_view(s, k, is_compact, content_w),
        NavTab::Search => search_view(s, k, is_compact, content_w),
        NavTab::LikedSongs => liked_songs_view(s, k, is_compact, content_w),
        NavTab::Playlists => playlists_view(s, k, is_compact, content_w),
        NavTab::Albums => albums_view(s, k, is_compact, content_w),
        NavTab::Artists => artists_view(s, k, is_compact, content_w),
        NavTab::History => history_view(s, k, is_compact, content_w),
        NavTab::Queue => queue_view(s, k, is_compact, content_w),
        NavTab::Collection => collection_view(s, k, is_compact, content_w),
    };

    col()
        .key("view-container")
        .w_full()
        .px(if is_compact { 16.0 } else { sp::PAGE_X })
        .pt(if is_compact { sp::LG } else { sp::XL })
        .pb(VIEW_PAD_B)
        .gap(if is_compact { sp::LG } else { sp::XL })
        .child(content)
}

pub(crate) fn cover_art(
    s: &AppState,
    k: &Kit,
    url: Option<&str>,
    size: f32,
    radius: f32,
    key: impl Into<String>,
) -> El {
    let base = el()
        .key(key)
        .size(size, size)
        .radius(radius)
        .clip_rounded(radius)
        .fill(k.c.layer_02)
        .border(1.0, k.c.border_muted);

    // ArtworkManager::pixels queues uncached HTTP URLs at high priority on miss.
    if let Some(px) = url.and_then(|u| s.artwork.pixels(u)) {
        base.pixels_fit(px, SurfaceFit::Fill)
    } else {
        let icon_size = (size * 0.36).clamp(14.0, 36.0);
        base.center()
            .child(icon(&icons::MUSIC, icon_size).color(k.c.icon_faint))
    }
}

pub(crate) fn inline_nav_link_tx(
    k: &Kit,
    key: impl Into<String>,
    label: impl Into<String>,
    variant: LinkVariant,
    font: TextStyle,
    help: Option<String>,
    on_navigate: impl Fn(&mut AppState, &mut Tx) + 'static,
) -> El {
    let mut link = Link::new(label)
        .variant(variant)
        .underline(LinkUnderline::Hover)
        .font(font)
        .truncate()
        .on_press_tx(on_navigate);
    if let Some(help_text) = help {
        link = link.help(help_text);
    }
    link.build(k).key(key).dir(Direction::Ltr)
}

pub(crate) fn inline_nav_link(
    k: &Kit,
    key: impl Into<String>,
    label: impl Into<String>,
    variant: LinkVariant,
    font: TextStyle,
    help: Option<String>,
    on_navigate: impl Fn(&mut AppState) + 'static,
) -> El {
    inline_nav_link_tx(k, key, label, variant, font, help, move |s, tx| {
        tx.instant();
        on_navigate(s);
    })
}

pub(crate) type RowPlayAction = Arc<dyn Fn(&mut AppState) + Send + Sync>;

#[allow(clippy::too_many_arguments)]
fn hover_armed_inline_nav_link(
    s: &AppState,
    k: &Kit,
    hover_key: String,
    label: &str,
    font: TextStyle,
    focusable: bool,
    on_row_play: RowPlayAction,
    on_navigate: impl Fn(&mut AppState) + 'static,
) -> El {
    let is_armed = s.is_inline_nav_visually_armed(&hover_key);
    let key_for_hover = hover_key.clone();
    if !is_armed {
        let label_el = text(label.to_string())
            .key("label")
            .font(font)
            .color(k.c.text_muted)
            .dir(Direction::Ltr)
            .align(Align::Start)
            .truncate();
        let label_wrap = el()
            .key("label-wrap")
            .shrink()
            .min_w(0.0)
            .child(label_el);
        return row()
            .key(hover_key)
            .center_y()
            .shrink()
            .min_w(0.0)
            .dir(Direction::Ltr)
            .radius(k.radius.xs)
            .child(label_wrap)
            .on_hover_change(move |s: &mut AppState, inside, tx| {
                s.handle_inline_nav_hover_change(key_for_hover.clone(), inside, tx);
            });
    }

    let key_for_press = hover_key.clone();
    let mut link = Link::new(label)
        .variant(LinkVariant::Neutral)
        .underline(LinkUnderline::Always)
        .font(font)
        .truncate()
        .on_press_tx(move |s: &mut AppState, tx| {
            tx.instant();
            if s.is_inline_nav_armed(&key_for_press) {
                s.clear_inline_nav_hover_with_tx(tx);
                on_navigate(s);
            } else {
                s.clear_inline_nav_hover_with_tx(tx);
                on_row_play(s);
            }
        })
        .build(k)
        .key(hover_key)
        .dir(Direction::Ltr);
    if !focusable {
        link = link.focusable(false);
    }
    link.on_hover_change(move |s: &mut AppState, inside, tx| {
        s.handle_inline_nav_hover_change(key_for_hover.clone(), inside, tx);
    })
}

#[allow(dead_code)]
pub(crate) fn track_subtitle_row(
    s: &AppState,
    k: &Kit,
    track: &Track,
    key_prefix: &str,
    show_source_label: bool,
    focusable: bool,
    on_row_play: Option<RowPlayAction>,
) -> El {
    track_subtitle_row_with_album(
        s,
        k,
        track,
        key_prefix,
        show_source_label,
        true,
        focusable,
        on_row_play,
    )
}

#[allow(clippy::too_many_arguments)]
fn track_subtitle_row_with_album(
    s: &AppState,
    k: &Kit,
    track: &Track,
    key_prefix: &str,
    show_source_label: bool,
    include_album: bool,
    focusable: bool,
    on_row_play: Option<RowPlayAction>,
) -> El {
    let mut line = row()
        .key(format!("{key_prefix}-subtitle"))
        .w_full()
        .min_w(0.0)
        .dir(Direction::Ltr)
        .center_y()
        .gap(4.0);

    let mut has_part = false;
    let artist = track.artist.trim();
    if !artist.is_empty() {
        let track_artist = track.clone();
        let artist_el = if let Some(ref play) = on_row_play {
            let artist_key = format!(
                "{key_prefix}-artist-{}-{}",
                track.provider.id(),
                track.video_id
            );
            hover_armed_inline_nav_link(
                s,
                k,
                artist_key,
                artist,
                k.ty.text_xsmall,
                focusable,
                Arc::clone(play),
                move |s: &mut AppState| s.open_artist_for_track(&track_artist),
            )
        } else {
            let mut artist_link = inline_nav_link(
                k,
                format!("{key_prefix}-artist"),
                artist,
                LinkVariant::Muted,
                k.ty.text_xsmall,
                None,
                move |s: &mut AppState| s.open_artist_for_track(&track_artist),
            );
            if !focusable {
                artist_link = artist_link.focusable(false);
            }
            artist_link
        };
        line = line.child(artist_el);
        has_part = true;
    }

    if include_album
        && let Some(album) = track
            .album
            .as_deref()
            .map(str::trim)
            .filter(|a| !a.is_empty())
    {
        if has_part {
            line = line.child(
                text("·")
                    .font(k.ty.text_xsmall)
                    .color(k.c.text_faint)
                    .single_line(),
            );
        }
        let track_album = track.clone();
        let album_el = if let Some(ref play) = on_row_play {
            let album_key = format!(
                "{key_prefix}-album-{}-{}",
                track.provider.id(),
                track.video_id
            );
            hover_armed_inline_nav_link(
                s,
                k,
                album_key,
                album,
                k.ty.text_xsmall,
                focusable,
                Arc::clone(play),
                move |s: &mut AppState| s.open_album_for_track(&track_album),
            )
            .shrink_by(12.0)
        } else {
            let mut album_link = inline_nav_link(
                k,
                format!("{key_prefix}-album"),
                album,
                LinkVariant::Muted,
                k.ty.text_xsmall,
                None,
                move |s: &mut AppState| s.open_album_for_track(&track_album),
            )
            .shrink_by(12.0);
            if !focusable {
                album_link = album_link.focusable(false);
            }
            album_link
        };
        line = line.child(album_el);
        has_part = true;
    }

    let already_mentions_provider = subtitle_contains_provider(artist)
        || track
            .album
            .as_deref()
            .is_some_and(subtitle_contains_provider);
    if show_source_label && !already_mentions_provider {
        let label = if has_part {
            format!("· {}", track.provider.short_label())
        } else {
            track.provider.short_label().to_string()
        };
        line = line.child(
            text(label)
                .font(k.ty.text_xsmall)
                .color(k.c.text_faint)
                .single_line(),
        );
    }

    line
}

fn home_view(s: &AppState, k: &Kit, is_compact: bool, content_w: f32) -> El {
    let mut root = col()
        .key("home-view")
        .w_full()
        .gap(if is_compact { sp::LG } else { sp::XL });

    root = root.child(
        row()
            .key("home-header")
            .w_full()
            .justify_between()
            .center_y()
            .child(
                text("Listen Now")
                    .key("home-title")
                    .font(ty::DISPLAY)
                    .color(k.c.text_base),
            ),
    );

    if s.is_loading_home && s.home_shelves.is_empty() {
        return root.child(loading_callout(k, "home-loading", "Loading recommendations..."));
    }

    if let Some(ref err) = s.home_error
        && s.home_shelves.is_empty()
    {
        return root.child(error_callout(
            k,
            "home-error",
            err.clone(),
            Some(error_action_for_message(
                err,
                ("Retry", |s: &mut AppState| s.load_home()),
            )),
        ));
    }

    if s.home_shelves.is_empty() {
        return root.child(empty_callout(
            k,
            "home-empty",
            "No recommendations available.",
            Some(("Reload", |s: &mut AppState| s.load_home())),
        ));
    }

    for (shelf_idx, shelf) in s.home_shelves.iter().enumerate() {
        root = root.child(home_shelf(s, k, shelf, shelf_idx, is_compact, content_w));
    }

    root
}

fn card_grid_metrics(content_w: f32, is_compact: bool) -> (usize, f32, f32) {
    let gap = if is_compact { 14.0 } else { 18.0 };
    let cols: usize = if content_w >= 1120.0 {
        6
    } else if content_w >= 860.0 {
        5
    } else if content_w >= 580.0 {
        4
    } else if content_w >= 420.0 {
        3
    } else {
        2
    };
    let usable = (content_w - 2.0).max(0.0);
    let total_gap = gap * (cols.saturating_sub(1) as f32);
    let card_w = ((usable - total_gap) / cols as f32).floor().max(112.0);
    (cols, card_w, gap)
}

fn home_shelf(
    s: &AppState,
    k: &Kit,
    shelf: &HomeShelf,
    shelf_idx: usize,
    is_compact: bool,
    content_w: f32,
) -> El {
    let track_cols = if content_w >= 760.0 { 2 } else { 1 };
    let (card_cols, card_w, card_gap) = card_grid_metrics(content_w, is_compact);
    let default_limit = match shelf.layout {
        ShelfLayout::TrackList => {
            if track_cols == 2 {
                8
            } else {
                6
            }
        }
        ShelfLayout::CardGrid => card_cols,
    };
    let is_expanded = s.is_home_shelf_expanded(shelf_idx);
    let can_toggle = shelf.items.len() > default_limit;
    let visible_count = if is_expanded {
        shelf.items.len()
    } else {
        shelf.items.len().min(default_limit)
    };

    let mut header = row()
        .key(format!("home-shelf-header-{shelf_idx}"))
        .w_full()
        .justify_between()
        .center_y()
        .gap(sp::SM)
        .child(
            text(shelf.title.clone())
                .key(format!("home-shelf-title-{shelf_idx}"))
                .grow(1.0)
                .min_w(0.0)
                .dir(Direction::Ltr)
                .align(Align::Start)
                .font(ty::HEADING)
                .color(k.c.text_base)
                .truncate(),
        );

    if can_toggle {
        let toggle_label = if is_expanded { "Show less" } else { "Show all" };
        header = header.child(
            Button::new(toggle_label)
                .variant(ButtonVariant::GhostMuted)
                .control_size(ControlSize::Regular)
                .on_press_tx(move |s: &mut AppState, tx| {
                    tx.instant();
                    s.toggle_home_shelf_expanded(shelf_idx);
                })
                .build(k)
                .key(format!("home-shelf-toggle-{shelf_idx}"))
                .press_scale(theme::PRESS_SCALE_CONTROL),
        );
    }

    let mut section = col()
        .key(format!("home-shelf-{shelf_idx}"))
        .w_full()
        .gap(sp::MD)
        .child(header);

    match shelf.layout {
        ShelfLayout::TrackList => {
            let show_source = s.show_source_labels();
            let mut grid = el()
                .key(format!("home-shelf-tracks-{shelf_idx}"))
                .w_full()
                .equal_columns(track_cols)
                .gaps(sp::XS, if track_cols == 2 { sp::LG } else { 0.0 });

            for (item_idx, item) in shelf.items[..visible_count].iter().enumerate() {
                if let ShelfItem::Track(track) = item {
                    let track_for_play = track.clone();
                    grid = grid.child(track_list_row(
                        s,
                        k,
                        track,
                        None,
                        None,
                        None,
                        44.0,
                        format!("qp-{shelf_idx}-{item_idx}"),
                        show_source,
                        TrackRowLayout::compact(),
                        None,
                        move |s: &mut AppState| s.play_track_now(track_for_play.clone()),
                    ));
                }
            }
            section = section.child(grid);
        }
        ShelfLayout::CardGrid => {
            let mut cards = el()
                .key(format!("home-shelf-cards-{shelf_idx}"))
                .w_full()
                .equal_columns(card_cols)
                .gaps(if is_compact { 14.0 } else { 20.0 }, card_gap);

            for (item_idx, item) in shelf.items[..visible_count].iter().enumerate() {
                cards = cards.child(shelf_card(
                    s,
                    k,
                    item,
                    format!("card-{shelf_idx}-{item_idx}"),
                    card_w,
                ));
            }
            section = section.child(cards);
        }
    }

    section
}

fn shelf_card(
    s: &AppState,
    k: &Kit,
    item: &ShelfItem,
    key: String,
    card_w: f32,
) -> El {
    let title = item.title().to_string();
    let subtitle = item.subtitle().trim().to_string();
    let provider = shelf_item_provider(item);
    let show_source = s.show_source_labels() && !subtitle_contains_provider(&subtitle);
    let thumb = item.thumbnail_url();
    let is_artist = matches!(item, ShelfItem::Browse(b) if b.kind == BrowseKind::Artist);
    let art_size = (card_w - 8.0).max(96.0);
    let art_radius = if is_artist {
        art_size * 0.5
    } else {
        k.radius.lg
    };

    let art = k.elevate(
        cover_art(s, k, thumb, art_size, art_radius, format!("{key}-art")),
        &k.elevation.raised,
    );
    let subtitle_el = if show_source {
        let mut line = row().w_full().min_w(0.0).center_y().gap(4.0);
        if !subtitle.is_empty() {
            line = line
                .child(
                    text(subtitle)
                        .shrink()
                        .min_w(0.0)
                        .dir(Direction::Ltr)
                        .align(Align::Start)
                        .font(k.ty.text_xsmall)
                        .color(k.c.text_muted)
                        .truncate(),
                )
                .child(
                    text(format!("· {}", provider.short_label()))
                        .font(k.ty.text_xsmall)
                        .color(k.c.text_faint)
                        .single_line(),
                );
        } else {
            line = line.child(
                text(provider.short_label())
                    .font(k.ty.text_xsmall)
                    .color(k.c.text_faint)
                    .single_line(),
            );
        }
        line
    } else {
        text(subtitle)
            .w_full()
            .dir(Direction::Ltr)
            .align(Align::Start)
            .font(k.ty.text_xsmall)
            .color(k.c.text_muted)
            .truncate()
    };
    let meta = col()
        .w_full()
        .min_w(0.0)
        .px(2.0)
        .gap(2.0)
        .child(
            text(title.clone())
                .w_full()
                .dir(Direction::Ltr)
                .align(Align::Start)
                .font(k.ty.ui_medium)
                .color(k.c.text_base)
                .truncate(),
        )
        .child(subtitle_el);

    let card = k.interactive(
        k.focus_ring(
            col()
                .key(key.clone())
                .role("button")
                .label(title)
                .focusable(true)
                .press_on_return()
                .w_full()
                .min_w(0.0)
                .padding(4.0)
                .pb(sp::SM)
                .gap(9.0)
                .radius(rad::LG)
                .press_scale(theme::PRESS_SCALE_ROW)
                .cursor(Cursor::Pointer)
                .child(art)
                .child(meta),
            2.0,
            2.0,
        ),
    );

    match item.clone() {
        ShelfItem::Track(track) => {
            let track_play = track.clone();
            attach_track_interactions(
                card.on_press(move |s: &mut AppState| {
                    s.play_track_now(track_play.clone());
                }),
                track,
                None,
                None,
                true,
                key,
                true,
                false,
            )
        }
        ShelfItem::Browse(browse) => {
            let browse_open = browse.clone();
            attach_browse_interactions(
                card.on_press_tx(move |s: &mut AppState, tx| {
                    tx.instant();
                    s.open_browse_summary(&browse_open);
                }),
                browse,
                key,
                true,
            )
        }
    }
}

fn browse_card(
    s: &AppState,
    k: &Kit,
    browse: &BrowseSummary,
    key: String,
    card_w: f32,
) -> El {
    shelf_card(s, k, &ShelfItem::Browse(browse.clone()), key, card_w)
}

fn search_view(s: &AppState, k: &Kit, is_compact: bool, content_w: f32) -> El {
    let mut root = col().key("search-view").w_full().gap(20.0);

    let filter_row = if is_compact {
        let mut pills = row()
            .key("search-filters")
            .role("tablist")
            .label("Search filter")
            .w_full()
            .flex_wrap()
            .gaps(6.0, 6.0);

        for filter in SearchFilter::ALL {
            let is_selected = filter == s.search_filter;
            let (fill, border_color, ink) = if is_selected {
                (
                    theme::accent_soft(k),
                    theme::accent(k),
                    theme::accent_text(k),
                )
            } else {
                (k.c.layer_01, k.c.border_base, k.c.text_muted)
            };
            let font = if is_selected {
                k.ty.small_medium
            } else {
                k.ty.small
            };
            let pill = row()
                .key(format!("search-filter-{}", filter.label()))
                .role("tab")
                .label(filter.label())
                .focusable(true)
                .press_on_return()
                .checked(is_selected)
                .h(28.0)
                .px(12.0)
                .center()
                .radius(14.0)
                .fill(fill)
                .border(1.0, border_color)
                .press_scale(theme::PRESS_SCALE_CONTROL)
                .cursor(Cursor::Pointer)
                .child(
                    text(filter.label())
                        .font(font)
                        .color(ink)
                        .single_line()
                        .a11y_hidden(),
                )
                .on_press_tx(move |s: &mut AppState, tx| {
                    tx.instant();
                    s.set_search_filter(filter);
                });
            pills = pills.child(k.focus_ring(k.interactive(pill), 2.0, 1.0));
        }

        row().key("search-filters-row").w_full().child(pills)
    } else {
        let selected_idx = SearchFilter::ALL
            .iter()
            .position(|&filter| filter == s.search_filter);
        let filter_labels: [&str; 5] = SearchFilter::ALL.map(SearchFilter::label);
        let filter_bar = SegmentedControl::new(&filter_labels, selected_idx)
            .label("Search filter")
            .as_tabs()
            .fit()
            .on_pick(|s: &mut AppState, idx, _tx| {
                if let Some(&filter) = SearchFilter::ALL.get(idx) {
                    s.set_search_filter(filter);
                }
            })
            .build(k)
            .key("search-filters");

        row().key("search-filters-row").w_full().child(filter_bar)
    };

    root = root.child(filter_row);

    if s.is_searching && s.search_results.is_none() {
        return root.child(loading_callout(k, "search-loading", "Searching..."));
    }

    if let Some(ref err) = s.search_error
        && s.search_results.is_none()
    {
        return root.child(error_callout(
            k,
            "search-error",
            err.clone(),
            Some(error_action_for_message(
                err,
                ("Retry", |s: &mut AppState| s.submit_search()),
            )),
        ));
    }

    let Some(ref results) = s.search_results else {
        return root.child(search_idle_state(k));
    };

    let liked_matches = (matches!(s.search_filter, SearchFilter::All | SearchFilter::Songs)
        && matches!(results.filter, SearchFilter::All | SearchFilter::Songs))
        .then(|| s.liked_matches_for_search(results))
        .flatten();

    if results.is_empty() && liked_matches.is_none() {
        return root.child(empty_callout(
            k,
            "search-empty",
            format!("No results for \"{}\".", results.query),
            None,
        ));
    }

    root.child(search_results_body(
        s,
        k,
        results,
        liked_matches.as_ref(),
        is_compact,
        content_w,
    ))
}

fn search_idle_state(k: &Kit) -> El {
    let mut chips = row()
        .key("search-suggestions")
        .w_full()
        .flex_wrap()
        .gap(sp::SM);
    for &suggestion in SEARCH_SUGGESTIONS {
        chips = chips.child(
            Button::new(suggestion)
                .variant(ButtonVariant::Neutral)
                .control_size(ControlSize::Large)
                .on_press_tx(move |s: &mut AppState, tx| {
                    tx.instant();
                    s.run_quick_search(suggestion);
                })
                .build(k)
                .key(format!("suggest-{suggestion}"))
                .press_scale(theme::PRESS_SCALE_CONTROL),
        );
    }

    col()
        .key("search-idle")
        .w_full()
        .pt(sp::SM)
        .gap(sp::LG)
        .child(
            text("Search")
                .font(ty::HEADING)
                .color(k.c.text_base),
        )
        .child(chips)
}

fn search_results_body(
    s: &AppState,
    k: &Kit,
    results: &SearchResults,
    liked_matches: Option<&SearchLikedMatches>,
    is_compact: bool,
    content_w: f32,
) -> El {
    let mut body = col()
        .key("search-results-body")
        .w_full()
        .gap(if is_compact { sp::LG } else { sp::XL });

    let visible_liked_tracks: &[Track] = if let Some(liked) = liked_matches {
        let visible_count = if s.search_liked_songs_expanded {
            liked.tracks.len()
        } else {
            liked.tracks.len().min(5)
        };
        &liked.tracks[..visible_count]
    } else {
        &[]
    };

    if let Some(liked) = liked_matches {
        let is_expanded = s.search_liked_songs_expanded;
        let can_toggle = liked.tracks.len() > 5;

        let mut liked_header = row()
            .key("search-liked-header")
            .w_full()
            .justify_between()
            .center_y()
            .gap(sp::SM)
            .child(
                text(liked.heading.clone())
                    .grow(1.0)
                    .min_w(0.0)
                    .dir(Direction::Ltr)
                    .align(Align::Start)
                    .font(ty::SECTION)
                    .color(k.c.text_base)
                    .truncate(),
            );

        if can_toggle {
            let toggle_label = if is_expanded { "Show less" } else { "Show all" };
            liked_header = liked_header.child(
                Button::new(toggle_label)
                    .variant(ButtonVariant::GhostMuted)
                    .control_size(ControlSize::Regular)
                    .on_press_tx(|s: &mut AppState, tx| {
                        tx.instant();
                        s.toggle_search_liked_songs_expanded();
                    })
                    .build(k)
                    .key("search-liked-toggle")
                    .press_scale(theme::PRESS_SCALE_CONTROL),
            );
        }

        let show_source = s.show_source_labels();
        let mut list = col().key("search-liked-list").w_full().gap(2.0);
        for (idx, track) in visible_liked_tracks.iter().enumerate() {
            list = list.child(track_list_row(
                s,
                k,
                track,
                None,
                None,
                None,
                40.0,
                format!("search-liked-{idx}"),
                show_source,
                TrackRowLayout::compact(),
                None,
                move |s: &mut AppState| {
                    let tracks = s
                        .search_results
                        .as_ref()
                        .and_then(|res| s.liked_matches_for_search(res))
                        .map(|m| m.tracks);
                    if let Some(tracks) = tracks {
                        s.play_tracks_from(tracks, idx);
                    }
                },
            ));
        }

        body = body.child(
            col()
                .key("search-liked-section")
                .w_full()
                .gap(sp::SM)
                .child(liked_header)
                .child(list),
        );
    }

    if let Some(ref top) = results.top_result {
        body = body.child(
            col()
                .key("search-top-section")
                .w_full()
                .gap(sp::MD)
                .child(
                    text("Top Result")
                        .font(ty::SECTION)
                        .color(k.c.text_base),
                )
                .child(top_result_card(s, k, top, is_compact)),
        );
    }

    let filtered_songs: Vec<Track> = if !visible_liked_tracks.is_empty() {
        results
            .songs
            .iter()
            .filter(|track| !AppState::is_track_in_list(track, visible_liked_tracks))
            .cloned()
            .collect()
    } else {
        results.songs.clone()
    };

    if !filtered_songs.is_empty() {
        let show_source = s.show_source_labels();
        let songs_all: std::sync::Arc<[Track]> = filtered_songs.clone().into();
        let mut list = col().key("search-songs-list").w_full().gap(2.0);
        for (idx, track) in filtered_songs.iter().enumerate() {
            let queue_arc = std::sync::Arc::clone(&songs_all);
            list = list.child(track_list_row(
                s,
                k,
                track,
                None,
                None,
                None,
                40.0,
                format!("search-song-{idx}"),
                show_source,
                TrackRowLayout::compact(),
                None,
                move |s: &mut AppState| s.play_tracks_from(queue_arc.to_vec(), idx),
            ));
        }
        body = body.child(
            col()
                .key("search-songs-section")
                .w_full()
                .gap(sp::SM)
                .child(
                    text("Songs")
                        .font(ty::SECTION)
                        .color(k.c.text_base),
                )
                .child(list),
        );
    }

    if !results.albums.is_empty() {
        body = body.child(browse_grid_section(
            s,
            k,
            "search-albums",
            "Albums",
            &results.albums,
            is_compact,
            content_w,
        ));
    }

    if !results.artists.is_empty() {
        body = body.child(browse_grid_section(
            s,
            k,
            "search-artists",
            "Artists",
            &results.artists,
            is_compact,
            content_w,
        ));
    }

    if !results.playlists.is_empty() {
        body = body.child(browse_grid_section(
            s,
            k,
            "search-playlists",
            "Playlists",
            &results.playlists,
            is_compact,
            content_w,
        ));
    }

    body
}

fn top_result_card(s: &AppState, k: &Kit, item: &ShelfItem, is_compact: bool) -> El {
    let kind_label = match item {
        ShelfItem::Track(_) => "Song",
        ShelfItem::Browse(b) => b.kind.label(),
    };
    let is_artist = matches!(item, ShelfItem::Browse(b) if b.kind == BrowseKind::Artist);
    let art_size = if is_compact { 60.0 } else { 80.0 };
    let art_radius = if is_artist {
        art_size * 0.5
    } else {
        k.radius.lg
    };

    let raw_subtitle = item.subtitle().trim();
    let trimmed_subtitle = raw_subtitle
        .strip_prefix(kind_label)
        .map(|rest| rest.trim_start_matches([' ', '·', '•', '-', '—']).trim())
        .unwrap_or(raw_subtitle);
    let subtitle = append_source_label(
        trimmed_subtitle,
        shelf_item_provider(item),
        s.show_source_labels(),
    );

    let cta_skin = ButtonSkin::for_variant(k, ButtonVariant::Submit);
    let mut cta_pill = row()
        .key("top-result-action")
        .h(28.0)
        .px(14.0)
        .gap(6.0)
        .center()
        .radius(k.radius.lg)
        .a11y_hidden();
    cta_pill = match item {
        ShelfItem::Track(_) => cta_pill
            .child(icon(&icons::PLAY, 14.0).color(cta_skin.icon))
            .child(text("Play").font(k.ty.ui_medium).color(cta_skin.ink)),
        ShelfItem::Browse(_) => cta_pill
            .child(text("Open").font(k.ty.ui_medium).color(cta_skin.ink))
            .child(icon(&icons::CHEVRON_RIGHT, 14.0).color(cta_skin.icon)),
    };
    let cta_pill = cta_skin.paint(k, cta_pill, State::Rest, false);

    let mut meta = col()
        .grow(1.0)
        .min_w(0.0)
        .gap(4.0)
        .child(
            row()
                .gap(6.0)
                .center_y()
                .child(Badge::new(kind_label).variant(BadgeVariant::Subtle).build(k)),
        )
        .child(
            text(item.title().to_string())
                .w_full()
                .dir(Direction::Ltr)
                .align(Align::Start)
                .font(ty::HEADING)
                .color(k.c.text_base)
                .truncate(),
        );
    if !subtitle.is_empty() {
        meta = meta.child(
            text(subtitle)
                .w_full()
                .dir(Direction::Ltr)
                .align(Align::Start)
                .font(k.ty.ui)
                .color(k.c.text_muted)
                .truncate(),
        );
    }

    let item_for_card = item.clone();
    let card_pad = if is_compact { sp::MD } else { sp::LG };

    let card = k.elevate(
        k.interactive(
            k.focus_ring(
                row()
                    .key("top-result-card")
                    .role("button")
                    .label(item.title().to_string())
                    .focusable(true)
                    .press_on_return()
                    .w_full()
                    .padding(card_pad)
                    .gap(card_pad)
                    .center_y()
                    .radius(rad::LG)
                    .fill(k.c.layer_01)
                    .border(1.0, k.c.border_muted)
                    .press_scale(theme::PRESS_SCALE_ROW)
                    .cursor(Cursor::Pointer)
                    .on_press_tx(move |s: &mut AppState, tx| {
                        activate_shelf_item(s, tx, item_for_card.clone());
                    })
                    .child(k.elevate(
                        cover_art(
                            s,
                            k,
                            item.thumbnail_url(),
                            art_size,
                            art_radius,
                            "top-result-art",
                        ),
                        &k.elevation.raised,
                    ))
                    .child(meta)
                    .child(cta_pill),
                2.0,
                2.0,
            ),
        ),
        &k.elevation.raised,
    );

    match item {
        ShelfItem::Track(track) => attach_track_interactions(
            card,
            track.clone(),
            None,
            None,
            true,
            "top-result-card".to_string(),
            true,
            false,
        ),
        ShelfItem::Browse(browse) => {
            attach_browse_interactions(card, browse.clone(), "top-result-card".to_string(), true)
        }
    }
}

fn activate_shelf_item(s: &mut AppState, tx: &mut Tx, item: ShelfItem) {
    match item {
        ShelfItem::Track(track) => s.play_track_now(track),
        ShelfItem::Browse(browse) => {
            tx.instant();
            s.open_browse_summary(&browse);
        }
    }
}

fn browse_grid_section(
    s: &AppState,
    k: &Kit,
    key_prefix: &'static str,
    heading: &'static str,
    items: &[BrowseSummary],
    is_compact: bool,
    content_w: f32,
) -> El {
    let (cols, card_w, col_gap) = card_grid_metrics(content_w, is_compact);
    let mut cards = el()
        .key(format!("{key_prefix}-grid"))
        .w_full()
        .equal_columns(cols)
        .gaps(if is_compact { 14.0 } else { 20.0 }, col_gap);

    for (idx, item) in items.iter().enumerate() {
        cards = cards.child(browse_card(
            s,
            k,
            item,
            format!("{key_prefix}-{idx}"),
            card_w,
        ));
    }

    col()
        .key(format!("{key_prefix}-section"))
        .w_full()
        .gap(sp::MD)
        .child(
            text(heading)
                .font(ty::SECTION)
                .color(k.c.text_base),
        )
        .child(cards)
}

fn primary_artist_prefix(artist: &str) -> Option<&str> {
    let lower = artist.to_ascii_lowercase();
    let split_at = [", ", " feat. ", " ft. ", " (feat. ", " (ft. "]
        .into_iter()
        .filter_map(|delim| lower.find(delim))
        .min()?;
    let prefix = artist[..split_at].trim();
    (!prefix.is_empty()).then_some(prefix)
}

fn strip_artist_prefix<'a>(seg: &'a str, artist: &str) -> Option<&'a str> {
    if seg.len() > artist.len()
        && seg.is_char_boundary(artist.len())
        && seg[..artist.len()].eq_ignore_ascii_case(artist)
    {
        let after = seg[artist.len()..].trim_start();
        if after.starts_with(['-', '—', '–', ':']) {
            return Some(after.trim_start_matches(['-', '—', '–', ':']).trim());
        }
    }
    None
}

fn album_subtitle_remainder(subtitle: &str, artist_name: &str) -> Option<String> {
    let artist_trimmed = artist_name.trim();
    let primary_artist = (!artist_trimmed.is_empty())
        .then(|| primary_artist_prefix(artist_trimmed))
        .flatten()
        .filter(|p| !p.eq_ignore_ascii_case(artist_trimmed));
    let mut parts: Vec<&str> = Vec::new();
    for segment in subtitle.split(['·', '•']) {
        let mut seg = segment.trim();
        if seg.is_empty() || seg.eq_ignore_ascii_case("Album") {
            continue;
        }
        if !artist_trimmed.is_empty() {
            if seg.eq_ignore_ascii_case(artist_trimmed)
                || primary_artist.is_some_and(|p| seg.eq_ignore_ascii_case(p))
            {
                continue;
            }
            if let Some(stripped) = strip_artist_prefix(seg, artist_trimmed)
                .or_else(|| primary_artist.and_then(|p| strip_artist_prefix(seg, p)))
            {
                seg = stripped;
                if seg.is_empty() || seg.eq_ignore_ascii_case("Album") {
                    continue;
                }
            }
        }
        parts.push(seg);
    }
    (!parts.is_empty()).then(|| parts.join(" · "))
}

fn collection_view(s: &AppState, k: &Kit, is_compact: bool, content_w: f32) -> El {
    let mut root = col().key("collection-view").w_full().gap(20.0);

    let back_btn = Button::new("Back")
        .icon(&icons::BACK)
        .help("Back  ⌘[")
        .variant(ButtonVariant::Neutral)
        .control_size(ControlSize::Regular)
        .on_press_tx(|s: &mut AppState, tx| {
            tx.instant();
            s.navigate_back();
        })
        .build(k)
        .key("collection-back")
        .press_scale(theme::PRESS_SCALE_CONTROL);

    root = root.child(row().key("collection-nav-row").w_full().child(back_btn));

    let Some(ref detail) = s.collection else {
        if s.active_collection_provider == Some(MusicProvider::Spotify)
            && !s.spotify_authenticated
            && !s.is_demo_scene
        {
            let connect_btn = Button::new("Connect Spotify")
                .variant(ButtonVariant::Submit)
                .control_size(ControlSize::Regular)
                .on_press_tx(|s: &mut AppState, tx| {
                    tx.instant();
                    s.open_accounts_modal();
                })
                .build(k)
                .key("collection-connect-spotify")
                .press_scale(theme::PRESS_SCALE_CONTROL);

            return root.child(
                el().w_full().max_w(480.0).child(
                    Callout::neutral()
                        .icon(&icons::MUSIC)
                        .title("Spotify account required")
                        .action(connect_btn)
                        .build(k)
                        .key("collection-spotify-connect"),
                ),
            );
        }

        if s.is_loading_collection {
            return root.child(loading_callout(k, "collection-loading", "Loading tracks..."));
        }

        if let Some(ref err) = s.collection_error {
            return root.child(error_callout(
                k,
                "collection-error",
                err.clone(),
                Some(error_action_for_message(
                    err,
                    ("Retry", |s: &mut AppState| s.retry_active_collection()),
                )),
            ));
        }

        return root.child(empty_callout(
            k,
            "collection-empty",
            "No collection selected.",
            None,
        ));
    };

    let is_artist = detail.kind == BrowseKind::Artist;
    let art_size = if is_artist {
        if is_compact { 96.0 } else { 128.0 }
    } else if is_compact {
        112.0
    } else {
        140.0
    };
    let art_radius = if is_artist {
        art_size * 0.5
    } else {
        rad::LG
    };

    let artist_liked_tracks = if is_artist {
        s.liked_songs_for_artist(Some((detail.provider, &detail.browse_id)), &detail.title)
    } else {
        Vec::new()
    };
    let can_play = !detail.tracks.is_empty() || (is_artist && !artist_liked_tracks.is_empty());
    let play_btn = Button::new("Play")
        .icon(&icons::PLAY)
        .variant(ButtonVariant::Submit)
        .control_size(ControlSize::Large)
        .disabled(!can_play)
        .on_press(|s: &mut AppState| {
            let Some(detail) = s.collection.as_ref() else {
                return;
            };
            let tracks = if detail.kind == BrowseKind::Artist && detail.tracks.is_empty() {
                s.liked_songs_for_artist(
                    Some((detail.provider, &detail.browse_id)),
                    &detail.title,
                )
            } else {
                detail.tracks.clone()
            };
            if !tracks.is_empty() {
                s.play_tracks_from(tracks, 0);
            }
        })
        .build(k)
        .key("collection-play-all")
        .press_scale(theme::PRESS_SCALE_CONTROL);

    let mut badges = row()
        .flex_wrap()
        .gaps(6.0, 6.0)
        .center_y()
        .child(
            Badge::new(detail.kind.label())
                .variant(BadgeVariant::Accent)
                .build(k),
        );

    if is_artist {
        if !detail.tracks.is_empty() {
            let songs_label = format!(
                "{} {}",
                detail.tracks.len(),
                if detail.tracks.len() == 1 {
                    "song"
                } else {
                    "songs"
                }
            );
            badges = badges.child(
                Badge::new(songs_label)
                    .variant(BadgeVariant::Subtle)
                    .mono()
                    .build(k),
            );
        }
        if !detail.albums.is_empty() {
            let releases_label = format!(
                "{} {}",
                detail.albums.len(),
                if detail.albums.len() == 1 {
                    "release"
                } else {
                    "releases"
                }
            );
            badges = badges.child(
                Badge::new(releases_label)
                    .variant(BadgeVariant::Subtle)
                    .mono()
                    .build(k),
            );
        }
    } else if !detail.tracks.is_empty()
        || (!s.is_loading_collection && s.collection_error.is_none())
    {
        let track_count_text = format!(
            "{} {}",
            detail.tracks.len(),
            if detail.tracks.len() == 1 {
                "track"
            } else {
                "tracks"
            }
        );
        badges = badges.child(
            Badge::new(track_count_text)
                .variant(BadgeVariant::Subtle)
                .mono()
                .build(k),
        );
    }

    let mut meta = col()
        .grow(1.0)
        .min_w(0.0)
        .gap(6.0)
        .child(badges)
        .child(
            text(detail.title.clone())
                .font(if is_compact { ty::HEADING } else { ty::DISPLAY })
                .color(k.c.text_base)
                .dir(Direction::Ltr)
                .align(Align::Start)
                .w_full()
                .wrap(),
        );

    if detail.kind == BrowseKind::Album
        && let Some(artist_name) = detail
            .artist_name
            .as_deref()
            .map(str::trim)
            .filter(|a| !a.is_empty())
    {
        let provider = detail.provider;
        let artist_owned = artist_name.to_string();
        let artist_browse_id = detail.artist_browse_id.clone();
        let artist_link = inline_nav_link(
            k,
            "collection-artist-link",
            artist_name,
            LinkVariant::Neutral,
            k.ty.ui_medium,
            None,
            move |s: &mut AppState| {
                s.open_artist_by_ref(provider, artist_owned.clone(), artist_browse_id.clone());
            },
        );
        let mut artist_row = row()
            .key("collection-artist-row")
            .w_full()
            .min_w(0.0)
            .center_y()
            .gap(6.0)
            .child(artist_link);
        if let Some(extra) = album_subtitle_remainder(&detail.subtitle, artist_name) {
            artist_row = artist_row
                .child(
                    text("·")
                        .font(k.ty.ui)
                        .color(k.c.text_faint)
                        .single_line(),
                )
                .child(
                    text(extra)
                        .shrink()
                        .min_w(0.0)
                        .dir(Direction::Ltr)
                        .align(Align::Start)
                        .font(k.ty.ui)
                        .color(k.c.text_muted)
                        .truncate(),
                );
        }
        meta = meta.child(artist_row);
    } else if !detail.subtitle.trim().is_empty() {
        meta = meta.child(
            text(detail.subtitle.trim().to_string())
                .font(k.ty.ui)
                .color(k.c.text_muted)
                .dir(Direction::Ltr)
                .align(Align::Start)
                .w_full()
                .truncate(),
        );
    }

    meta = meta.child(row().pt(sp::SM).gap(sp::MD).center_y().child(play_btn));

    let header = row()
        .key("collection-header")
        .w_full()
        .gap(if is_compact { sp::LG } else { sp::XL })
        .center_y()
        .child(k.elevate(
            cover_art(
                s,
                k,
                detail.thumbnail_url.as_deref(),
                art_size,
                art_radius,
                "collection-art",
            ),
            &k.elevation.floating,
        ))
        .child(meta);

    let non_artist_table = !is_artist
        && !detail.tracks.is_empty()
        && TrackRowLayout::table(is_compact, content_w, false).is_table;
    root = root.child(header);
    if !non_artist_table {
        root = root.child(Divider::horizontal().build(k));
    }

    if s.is_loading_collection && detail.tracks.is_empty() && detail.albums.is_empty() {
        return root.child(loading_callout(
            k,
            "collection-loading",
            if is_artist {
                "Loading artist..."
            } else {
                "Loading tracks..."
            },
        ));
    }

    if let Some(ref err) = s.collection_error
        && detail.tracks.is_empty()
        && detail.albums.is_empty()
    {
        return root.child(error_callout(
            k,
            "collection-error",
            err.clone(),
            Some(error_action_for_message(
                err,
                ("Retry", |s: &mut AppState| s.retry_active_collection()),
            )),
        ));
    }

    if is_artist {
        if !artist_liked_tracks.is_empty() {
            let is_expanded = s.artist_liked_songs_expanded;
            let can_toggle = artist_liked_tracks.len() > 5;
            let visible_count = if is_expanded {
                artist_liked_tracks.len()
            } else {
                artist_liked_tracks.len().min(5)
            };

            let mut liked_header = row()
                .key("artist-liked-songs-header")
                .w_full()
                .justify_between()
                .center_y()
                .gap(sp::SM)
                .child(
                    text("Liked Songs")
                        .font(ty::SECTION)
                        .color(k.c.text_base),
                );

            if can_toggle {
                let toggle_label = if is_expanded { "Show less" } else { "Show all" };
                liked_header = liked_header.child(
                    Button::new(toggle_label)
                        .variant(ButtonVariant::GhostMuted)
                        .control_size(ControlSize::Regular)
                        .on_press_tx(|s: &mut AppState, tx| {
                            tx.instant();
                            s.toggle_artist_liked_songs_expanded();
                        })
                        .build(k)
                        .key("artist-liked-songs-toggle")
                        .press_scale(theme::PRESS_SCALE_CONTROL),
                );
            }

            let show_source = s.show_source_labels();
            let table_layout = TrackRowLayout::table(is_compact, content_w, false);
            let mut list = col().key("artist-liked-tracks").w_full().gap(2.0);
            if table_layout.is_table {
                list = list.child(track_table_header(
                    k,
                    "artist-liked-table-header",
                    table_layout,
                ));
            }
            for (idx, track) in artist_liked_tracks[..visible_count].iter().enumerate() {
                list = list.child(track_list_row(
                    s,
                    k,
                    track,
                    Some(idx + 1),
                    None,
                    None,
                    40.0,
                    format!("artist-liked-track-{idx}"),
                    show_source,
                    table_layout,
                    None,
                    move |s: &mut AppState| {
                        let tracks = s.collection.as_ref().map(|d| {
                            s.liked_songs_for_artist(
                                Some((d.provider, &d.browse_id)),
                                &d.title,
                            )
                        });
                        if let Some(tracks) = tracks {
                            s.play_tracks_from(tracks, idx);
                        }
                    },
                ));
            }

            root = root.child(
                col()
                    .key("artist-liked-songs-section")
                    .w_full()
                    .gap(sp::SM)
                    .child(liked_header)
                    .child(list),
            );
        }

        if !detail.tracks.is_empty() {
            let is_expanded = s.artist_top_songs_expanded;
            let has_more_remote = detail
                .more_tracks_browse_id
                .as_deref()
                .is_some_and(|id| !id.trim().is_empty());
            let can_toggle = detail.tracks.len() > 5 || has_more_remote;
            let visible_count = if is_expanded {
                detail.tracks.len()
            } else {
                detail.tracks.len().min(5)
            };

            let mut top_header = row()
                .key("artist-top-songs-header")
                .w_full()
                .justify_between()
                .center_y()
                .gap(sp::SM)
                .child(
                    text("Top Songs")
                        .font(ty::SECTION)
                        .color(k.c.text_base),
                );

            if s.is_loading_artist_more_tracks {
                top_header = top_header.child(
                    text("Loading...")
                        .key("artist-top-songs-loading")
                        .font(k.ty.small_medium)
                        .color(k.c.text_muted)
                        .single_line(),
                );
            } else if can_toggle {
                let toggle_label = if is_expanded { "Show less" } else { "Show all" };
                top_header = top_header.child(
                    Button::new(toggle_label)
                        .variant(ButtonVariant::GhostMuted)
                        .control_size(ControlSize::Regular)
                        .on_press_tx(|s: &mut AppState, tx| {
                            tx.instant();
                            s.toggle_artist_top_songs_expanded();
                        })
                        .build(k)
                        .key("artist-top-songs-toggle")
                        .press_scale(theme::PRESS_SCALE_CONTROL),
                );
            }

            let table_layout = TrackRowLayout::table(is_compact, content_w, false);
            let mut list = col().key("collection-tracks").w_full().gap(2.0);
            if table_layout.is_table {
                list = list.child(track_table_header(
                    k,
                    "artist-top-table-header",
                    table_layout,
                ));
            }
            for (idx, track) in detail.tracks[..visible_count].iter().enumerate() {
                list = list.child(track_list_row(
                    s,
                    k,
                    track,
                    Some(idx + 1),
                    None,
                    None,
                    40.0,
                    format!("col-track-{idx}"),
                    false,
                    table_layout,
                    None,
                    move |s: &mut AppState| {
                        if let Some(tracks) = s.collection.as_ref().map(|d| d.tracks.clone()) {
                            s.play_tracks_from(tracks, idx);
                        }
                    },
                ));
            }

            root = root.child(
                col()
                    .key("artist-top-songs-section")
                    .w_full()
                    .gap(sp::SM)
                    .child(top_header)
                    .child(list),
            );
        }

        if !detail.albums.is_empty() {
            root = root.child(browse_grid_section(
                s,
                k,
                "artist-albums",
                "Albums & Singles",
                &detail.albums,
                is_compact,
                content_w,
            ));
        }

        if artist_liked_tracks.is_empty() && detail.tracks.is_empty() && detail.albums.is_empty() {
            root = root.child(empty_callout(
                k,
                "collection-empty-tracks",
                "No songs or releases found.",
                None,
            ));
        }

        return root;
    }

    if detail.tracks.is_empty() {
        return root.child(empty_callout(
            k,
            "collection-empty-tracks",
            "No tracks found.",
            None,
        ));
    }

    let playlist_browse_id =
        (detail.kind == BrowseKind::Playlist).then(|| detail.browse_id.clone());
    let mut table_layout = TrackRowLayout::table(is_compact, content_w, false);
    if detail.kind == BrowseKind::Album {
        table_layout = table_layout.without_album_col();
    }
    let mut list = col().key("collection-tracks").w_full().gap(2.0);
    if table_layout.is_table {
        list = list.child(track_table_header(
            k,
            "collection-table-header",
            table_layout,
        ));
    }
    for (idx, track) in detail.tracks.iter().enumerate() {
        list = list.child(track_list_row(
            s,
            k,
            track,
            Some(idx + 1),
            None,
            playlist_browse_id.clone(),
            40.0,
            format!("col-track-{idx}"),
            false,
            table_layout,
            None,
            move |s: &mut AppState| {
                if let Some(tracks) = s.collection.as_ref().map(|d| d.tracks.clone()) {
                    s.play_tracks_from(tracks, idx);
                }
            },
        ));
    }

    root.child(list)
}

fn liked_songs_view(s: &AppState, k: &Kit, is_compact: bool, content_w: f32) -> El {
    let mut root = col().key("liked-view").w_full().gap(20.0);

    if !s.has_any_connected_provider() && !s.is_demo_scene {
        return root.child(library_signed_out_card(
            k,
            "liked-sign-in",
            "Liked Songs",
            &icons::HEART,
        ));
    }

    let mut header = row()
        .key("liked-header")
        .w_full()
        .flex_wrap()
        .gaps(sp::SM, sp::MD)
        .justify_between()
        .center_y()
        .child(
            row()
                .min_w(0.0)
                .center_y()
                .gap(sp::MD)
                .child(
                    text("Liked Songs")
                        .font(ty::DISPLAY)
                        .color(k.c.text_base),
                )
                .child(
                    Badge::new(s.library.liked_songs.len().to_string())
                        .variant(BadgeVariant::Subtle)
                        .mono()
                        .standard()
                        .build(k),
                ),
        );

    if !s.library.liked_songs.is_empty() {
        header = header.child(
            Button::new("Play All")
                .icon(&icons::PLAY)
                .variant(ButtonVariant::Submit)
                .control_size(ControlSize::Large)
                .on_press(|s: &mut AppState| {
                    let tracks = s.library.liked_songs.clone();
                    s.play_tracks_from(tracks, 0);
                })
                .build(k)
                .key("liked-play-all")
                .press_scale(theme::PRESS_SCALE_CONTROL),
        );
    }
    root = root.child(header);

    if s.is_loading_library && s.library.liked_songs.is_empty() {
        return root.child(loading_callout(k, "liked-loading", "Loading liked songs..."));
    }

    if let Some(ref err) = s.library_error
        && s.library.liked_songs.is_empty()
    {
        return root.child(error_callout(
            k,
            "liked-error",
            err.clone(),
            Some(error_action_for_message(
                err,
                ("Retry", |s: &mut AppState| s.load_library()),
            )),
        ));
    }

    if s.library.liked_songs.is_empty() {
        return root.child(empty_callout(
            k,
            "liked-empty",
            "No liked songs.",
            Some(("Refresh", |s: &mut AppState| s.load_library())),
        ));
    }

    let show_source = s.show_source_labels();
    let table_layout = TrackRowLayout::table(is_compact, content_w, false);
    let mut list = col().key("liked-list").w_full().gap(2.0);
    if table_layout.is_table {
        list = list.child(track_table_header(k, "liked-table-header", table_layout));
    }
    for (idx, track) in s.library.liked_songs.iter().enumerate() {
        list = list.child(track_list_row(
            s,
            k,
            track,
            Some(idx + 1),
            None,
            None,
            40.0,
            format!("liked-track-{idx}"),
            show_source,
            table_layout,
            None,
            move |s: &mut AppState| {
                let tracks = s.library.liked_songs.clone();
                s.play_tracks_from(tracks, idx);
            },
        ));
    }

    if table_layout.is_table {
        root.child(list)
    } else {
        root.child(Divider::horizontal().build(k)).child(list)
    }
}

fn playlists_view(s: &AppState, k: &Kit, is_compact: bool, content_w: f32) -> El {
    let mut root = col().key("playlists-view").w_full().gap(20.0);

    if !s.has_any_connected_provider() && !s.is_demo_scene {
        return root.child(library_signed_out_card(
            k,
            "playlists-sign-in",
            "Playlists",
            &icons::PLAYLIST,
        ));
    }

    let mut header = row()
        .key("playlists-header")
        .w_full()
        .flex_wrap()
        .gaps(sp::SM, sp::MD)
        .justify_between()
        .center_y()
        .child(
            row()
                .min_w(0.0)
                .center_y()
                .gap(sp::MD)
                .child(
                    text("Playlists")
                        .key("playlists-title")
                        .font(ty::DISPLAY)
                        .color(k.c.text_base),
                )
                .child(
                    Badge::new(s.library.playlists.len().to_string())
                        .variant(BadgeVariant::Subtle)
                        .mono()
                        .standard()
                        .build(k),
                ),
        );

    if !s.library.playlists.is_empty() {
        header = header.child(
            Button::new("New Playlist")
                .icon(&icons::PLUS)
                .variant(ButtonVariant::Submit)
                .control_size(ControlSize::Regular)
                .shortcut("shift+cmd+n")
                .on_press_tx(|s: &mut AppState, tx| {
                    tx.instant();
                    s.open_create_playlist_modal(None, tx);
                })
                .build(k)
                .key("playlists-new-btn")
                .press_scale(theme::PRESS_SCALE_CONTROL),
        );
    }
    root = root.child(header);

    if s.is_loading_library && s.library.playlists.is_empty() {
        return root.child(loading_callout(k, "playlists-loading", "Loading playlists..."));
    }

    if let Some(ref err) = s.library_error
        && s.library.playlists.is_empty()
    {
        return root.child(error_callout(
            k,
            "playlists-error",
            err.clone(),
            Some(error_action_for_message(
                err,
                ("Retry", |s: &mut AppState| s.load_library()),
            )),
        ));
    }

    if s.library.playlists.is_empty() {
        let create_btn = Button::new("New Playlist")
            .icon(&icons::PLUS)
            .variant(ButtonVariant::Submit)
            .control_size(ControlSize::Regular)
            .on_press_tx(|s: &mut AppState, tx| {
                tx.instant();
                s.open_create_playlist_modal(None, tx);
            })
            .build(k)
            .key("playlists-empty-new")
            .press_scale(theme::PRESS_SCALE_CONTROL);
        let refresh_btn = Button::new("Refresh")
            .variant(ButtonVariant::Neutral)
            .control_size(ControlSize::Regular)
            .on_press(|s: &mut AppState| s.load_library())
            .build(k)
            .key("playlists-empty-refresh")
            .press_scale(theme::PRESS_SCALE_CONTROL);

        return root.child(
            el().w_full().max_w(520.0).child(
                Callout::neutral()
                    .description("No playlists.")
                    .action(create_btn)
                    .action(refresh_btn)
                    .build(k)
                    .key("playlists-empty"),
            ),
        );
    }

    let (cols, card_w, col_gap) = card_grid_metrics(content_w, is_compact);
    let mut grid = el()
        .key("playlists-grid")
        .w_full()
        .equal_columns(cols)
        .gaps(if is_compact { 14.0 } else { 20.0 }, col_gap);
    for (idx, playlist) in s.library.playlists.iter().enumerate() {
        grid = grid.child(browse_card(
            s,
            k,
            playlist,
            format!("lib-playlist-{idx}"),
            card_w,
        ));
    }

    root.child(grid)
}

fn albums_view(s: &AppState, k: &Kit, is_compact: bool, content_w: f32) -> El {
    let mut root = col().key("albums-view").w_full().gap(20.0);

    if !s.has_any_connected_provider() && !s.is_demo_scene {
        return root.child(library_signed_out_card(
            k,
            "albums-sign-in",
            "Albums",
            &icons::ALBUM,
        ));
    }

    let header = row()
        .key("albums-header")
        .w_full()
        .flex_wrap()
        .gaps(sp::SM, sp::MD)
        .justify_between()
        .center_y()
        .child(
            row()
                .min_w(0.0)
                .center_y()
                .gap(sp::MD)
                .child(
                    text("Albums")
                        .key("albums-title")
                        .font(ty::DISPLAY)
                        .color(k.c.text_base),
                )
                .child(
                    Badge::new(s.library.albums.len().to_string())
                        .variant(BadgeVariant::Subtle)
                        .mono()
                        .standard()
                        .build(k),
                ),
        );
    root = root.child(header);

    if s.is_loading_library && s.library.albums.is_empty() {
        return root.child(loading_callout(k, "albums-loading", "Loading albums..."));
    }

    if let Some(ref err) = s.library_error
        && s.library.albums.is_empty()
    {
        return root.child(error_callout(
            k,
            "albums-error",
            err.clone(),
            Some(error_action_for_message(
                err,
                ("Retry", |s: &mut AppState| s.load_library()),
            )),
        ));
    }

    if s.library.albums.is_empty() {
        return root.child(empty_callout(
            k,
            "albums-empty",
            "No albums.",
            Some(("Refresh", |s: &mut AppState| s.load_library())),
        ));
    }

    let (cols, card_w, col_gap) = card_grid_metrics(content_w, is_compact);
    let mut grid = el()
        .key("albums-grid")
        .w_full()
        .equal_columns(cols)
        .gaps(if is_compact { 14.0 } else { 20.0 }, col_gap);
    for (idx, album) in s.library.albums.iter().enumerate() {
        grid = grid.child(browse_card(
            s,
            k,
            album,
            format!("lib-album-{idx}"),
            card_w,
        ));
    }

    root.child(grid)
}

fn artists_view(s: &AppState, k: &Kit, is_compact: bool, content_w: f32) -> El {
    let mut root = col().key("artists-view").w_full().gap(20.0);

    if !s.has_any_connected_provider() && !s.is_demo_scene {
        return root.child(library_signed_out_card(
            k,
            "artists-sign-in",
            "Artists",
            &icons::ARTIST,
        ));
    }

    let header = row()
        .key("artists-header")
        .w_full()
        .flex_wrap()
        .gaps(sp::SM, sp::MD)
        .justify_between()
        .center_y()
        .child(
            row()
                .min_w(0.0)
                .center_y()
                .gap(sp::MD)
                .child(
                    text("Artists")
                        .key("artists-title")
                        .font(ty::DISPLAY)
                        .color(k.c.text_base),
                )
                .child(
                    Badge::new(s.library.artists.len().to_string())
                        .variant(BadgeVariant::Subtle)
                        .mono()
                        .standard()
                        .build(k),
                ),
        );
    root = root.child(header);

    if s.is_loading_library && s.library.artists.is_empty() {
        return root.child(loading_callout(k, "artists-loading", "Loading artists..."));
    }

    if let Some(ref err) = s.library_error
        && s.library.artists.is_empty()
    {
        return root.child(error_callout(
            k,
            "artists-error",
            err.clone(),
            Some(error_action_for_message(
                err,
                ("Retry", |s: &mut AppState| s.load_library()),
            )),
        ));
    }

    if s.library.artists.is_empty() {
        return root.child(empty_callout(
            k,
            "artists-empty",
            "No artists.",
            Some(("Refresh", |s: &mut AppState| s.load_library())),
        ));
    }

    let (cols, card_w, col_gap) = card_grid_metrics(content_w, is_compact);
    let mut grid = el()
        .key("artists-grid")
        .w_full()
        .equal_columns(cols)
        .gaps(if is_compact { 14.0 } else { 20.0 }, col_gap);
    for (idx, artist) in s.library.artists.iter().enumerate() {
        grid = grid.child(browse_card(
            s,
            k,
            artist,
            format!("lib-artist-{idx}"),
            card_w,
        ));
    }

    root.child(grid)
}

fn history_view(s: &AppState, k: &Kit, is_compact: bool, _content_w: f32) -> El {
    let mut root = col().key("history-view").w_full().gap(20.0);
    let total_tracks = s.history_track_count();

    let mut title_row = row()
        .min_w(0.0)
        .center_y()
        .gap(sp::MD)
        .child(
            text("History")
                .key("history-title")
                .font(ty::DISPLAY)
                .color(k.c.text_base),
        );
    if total_tracks > 0 {
        title_row = title_row.child(
            Badge::new(total_tracks.to_string())
                .variant(BadgeVariant::Subtle)
                .mono()
                .standard()
                .build(k),
        );
    }

    let mut actions = row()
        .key("history-actions")
        .min_w(0.0)
        .flex_wrap()
        .gaps(sp::XS, sp::SM)
        .center_y();
    let mut has_actions = false;

    let has_any_connected = s.has_any_connected_provider();

    if !s.local_history.is_empty() {
        let clear_label = if has_any_connected {
            "Clear local"
        } else {
            "Clear"
        };
        actions = actions.child(
            Button::new(clear_label)
                .icon(&icons::TRASH)
                .variant(ButtonVariant::Neutral)
                .control_size(ControlSize::Regular)
                .on_press_tx(|s: &mut AppState, tx| {
                    s.clear_local_history();
                    s.show_toast(
                        "clear-history",
                        "Cleared local history",
                        None,
                        ToastTone::Neutral,
                        tx,
                    );
                })
                .build(k)
                .key("history-clear-local")
                .press_scale(theme::PRESS_SCALE_CONTROL),
        );
        has_actions = true;
    }

    if has_any_connected && !s.history_sections.is_empty() {
        let mut refresh_btn = Button::new("Refresh")
            .variant(ButtonVariant::Neutral)
            .control_size(ControlSize::Regular)
            .disabled(s.is_loading_history)
            .on_press(|s: &mut AppState| s.load_history());
        if s.is_loading_history {
            refresh_btn = refresh_btn.leading(
                Spinner::new()
                    .size(13.0)
                    .color(theme::accent_icon(k))
                    .build(k),
            );
        } else {
            refresh_btn = refresh_btn.icon(&icons::REFRESH);
        }
        actions = actions.child(
            refresh_btn
                .build(k)
                .key("history-refresh")
                .press_scale(theme::PRESS_SCALE_CONTROL),
        );
        has_actions = true;
    }

    let mut header = row()
        .key("history-header")
        .w_full()
        .flex_wrap()
        .gaps(sp::SM, sp::MD)
        .justify_between()
        .center_y()
        .child(title_row);
    if has_actions {
        header = header.child(actions);
    }
    root = root.child(header);

    if s.is_loading_history && s.history_sections.is_empty() {
        return root.child(loading_callout(
            k,
            "history-loading",
            "Loading listening history...",
        ));
    }

    if let Some(ref err) = s.history_error
        && s.history_sections.is_empty()
    {
        return root.child(error_callout(
            k,
            "history-error",
            err.clone(),
            Some(error_action_for_message(
                err,
                ("Retry", |s: &mut AppState| s.load_history()),
            )),
        ));
    }

    if s.history_sections.is_empty() {
        if !has_any_connected && !s.is_demo_scene {
            let connect_btn = Button::new("Connect Account")
                .icon(&icons::KEY)
                .variant(ButtonVariant::Submit)
                .control_size(ControlSize::Large)
                .on_press_tx(|s: &mut AppState, tx| {
                    tx.instant();
                    s.open_accounts_modal();
                })
                .build(k)
                .key("history-connect-btn")
                .press_scale(theme::PRESS_SCALE_CONTROL);

            return root.child(
                el().w_full().max_w(480.0).child(
                    Callout::neutral()
                        .title("Listening History")
                        .icon(&icons::HISTORY)
                        .description(
                            "Songs you play appear here. Connect an account to sync listening history.",
                        )
                        .action(connect_btn)
                        .build(k)
                        .key("history-sign-in-callout"),
                ),
            );
        }

        return root.child(empty_callout(
            k,
            "history-empty",
            "No listening history.",
            Some(("Refresh", |s: &mut AppState| s.load_history())),
        ));
    }

    if !has_any_connected && !s.is_demo_scene {
        let sign_in_btn = Button::new("Sign In")
            .variant(ButtonVariant::Neutral)
            .control_size(ControlSize::Regular)
            .on_press_tx(|s: &mut AppState, tx| {
                tx.instant();
                s.open_accounts_modal();
            })
            .build(k)
            .key("history-signin-banner-btn")
            .press_scale(theme::PRESS_SCALE_CONTROL);

        root = root.child(
            Callout::neutral()
                .icon(&icons::KEY)
                .description("Showing local plays. Connect an account to sync listening history.")
                .trailing(sign_in_btn)
                .build(k)
                .key("history-signin-banner")
                .w_full(),
        );
    } else if let Some(ref err) = s.history_error {
        root = root.child(error_callout(
            k,
            "history-inline-error",
            err.clone(),
            Some(error_action_for_message(
                err,
                ("Retry", |s: &mut AppState| s.load_history()),
            )),
        ));
    }

    root = root.child(Divider::horizontal().build(k));

    let has_mixed_history = has_mixed_providers(
        s.history_sections
            .iter()
            .flat_map(|sec| sec.tracks.iter()),
    );

    let mut sections_col = col()
        .key("history-sections")
        .w_full()
        .gap(if is_compact { sp::LG } else { sp::XL });

    let art_size = if is_compact { 38.0 } else { 40.0 };
    for (sec_idx, section) in s.history_sections.iter().enumerate() {
        let section_header = row()
            .key(format!("history-section-header-{sec_idx}"))
            .w_full()
            .min_w(0.0)
            .center_y()
            .gap(sp::SM)
            .child(
                text(section.title.clone())
                    .min_w(0.0)
                    .dir(Direction::Ltr)
                    .align(Align::Start)
                    .font(ty::SECTION)
                    .color(k.c.text_base)
                    .truncate(),
            )
            .child(
                Badge::new(section.tracks.len().to_string())
                    .variant(BadgeVariant::Subtle)
                    .mono()
                    .build(k),
            );

        let mut list = col()
            .key(format!("history-section-list-{sec_idx}"))
            .w_full()
            .gap(2.0);
        for (idx, track) in section.tracks.iter().enumerate() {
            let track_for_play = track.clone();
            let show_source = has_mixed_history || s.show_source_labels();
            list = list.child(track_list_row(
                s,
                k,
                track,
                None,
                None,
                None,
                art_size,
                format!("history-{sec_idx}-{idx}"),
                show_source,
                TrackRowLayout::compact(),
                None,
                move |s: &mut AppState| s.play_track_now(track_for_play.clone()),
            ));
        }

        sections_col = sections_col.child(
            col()
                .key(format!("history-section-{sec_idx}"))
                .w_full()
                .gap(sp::SM)
                .child(section_header)
                .child(list),
        );
    }

    root.child(sections_col)
}

fn library_signed_out_card(
    k: &Kit,
    key: &'static str,
    title: &'static str,
    ic: &'static Icon,
) -> El {
    let connect_btn = Button::new("Connect Account")
        .icon(&icons::KEY)
        .variant(ButtonVariant::Submit)
        .control_size(ControlSize::Large)
        .on_press_tx(|s: &mut AppState, tx| {
            tx.instant();
            s.open_accounts_modal();
        })
        .build(k)
        .key(format!("{key}-connect-btn"))
        .press_scale(theme::PRESS_SCALE_CONTROL);

    let callout = el()
        .w_full()
        .max_w(480.0)
        .child(
            Callout::neutral()
                .title("Library Access")
                .icon(ic)
                .description("Connect YouTube Music or Spotify to view your saved library.")
                .action(connect_btn)
                .build(k)
                .key(format!("{key}-callout")),
        );

    col()
        .key(key)
        .w_full()
        .gap(20.0)
        .child(
            text(title)
                .font(ty::DISPLAY)
                .color(k.c.text_base),
        )
        .child(callout)
}

fn queue_view(s: &AppState, k: &Kit, is_compact: bool, content_w: f32) -> El {
    let mut root = col().key("queue-view").w_full().gap(20.0);

    let has_upcoming = s
        .queue_index
        .is_some_and(|idx| idx + 1 < s.queue.len());

    let mut header = row()
        .key("queue-header")
        .w_full()
        .flex_wrap()
        .gaps(sp::SM, sp::MD)
        .justify_between()
        .center_y()
        .child(
            text("Up Next")
                .font(ty::DISPLAY)
                .color(k.c.text_base),
        );

    if has_upcoming {
        header = header.child(
            Button::new("Clear upcoming")
                .icon(&icons::TRASH)
                .variant(ButtonVariant::Neutral)
                .control_size(ControlSize::Regular)
                .on_press(|s: &mut AppState| s.clear_upcoming_queue())
                .build(k)
                .key("queue-clear-upcoming")
                .press_scale(theme::PRESS_SCALE_CONTROL),
        );
    }
    root = root.child(header);

    if s.queue.is_empty() {
        return root.child(empty_callout(k, "queue-empty", "Queue is empty.", None));
    }

    let has_mixed_queue = has_mixed_providers(s.queue.iter());

    if let Some(cur_idx) = s.queue_index
        && let Some(track) = s.queue.get(cur_idx)
    {
        let status_badge = match s.playback.status {
            PlaybackStatus::Buffering => Some(
                row()
                    .center_y()
                    .gap(6.0)
                    .child(Spinner::new().size(12.0).color(theme::accent_icon(k)).build(k))
                    .child(Badge::new("Buffering").variant(BadgeVariant::Subtle).build(k)),
            ),
            PlaybackStatus::Paused => Some(
                Badge::new("Paused")
                    .variant(BadgeVariant::Neutral)
                    .build(k),
            ),
            PlaybackStatus::Error => Some(
                Badge::new("Error")
                    .variant(BadgeVariant::Danger)
                    .build(k),
            ),
            PlaybackStatus::Playing | PlaybackStatus::Ended | PlaybackStatus::Stopped => None,
        };

        let mut now_heading = row()
            .key("queue-now-heading")
            .w_full()
            .center_y()
            .gap(sp::SM)
            .child(
                text("Now Playing")
                    .font(ty::SECTION)
                    .color(k.c.text_base),
            );
        if let Some(badge) = status_badge {
            now_heading = now_heading.child(badge);
        }

        let upcoming_start = cur_idx + 1;
        let has_upcoming_rows = upcoming_start < s.queue.len();
        let queue_layout = TrackRowLayout::table(is_compact, content_w, has_upcoming_rows);
        let show_source = has_mixed_queue || s.show_source_labels();
        let mut now_list = col().key("queue-now-list").w_full().gap(2.0);
        if queue_layout.is_table {
            now_list = now_list.child(track_table_header(
                k,
                "queue-now-table-header",
                queue_layout,
            ));
        }
        now_list = now_list.child(track_list_row(
            s,
            k,
            track,
            Some(1),
            Some(cur_idx),
            None,
            if is_compact { 40.0 } else { 42.0 },
            "queue-now-playing".to_string(),
            show_source,
            queue_layout,
            None,
            move |s: &mut AppState| s.toggle_play_pause(),
        ));

        root = root.child(
            col()
                .key("queue-now-section")
                .w_full()
                .gap(sp::SM)
                .child(now_heading)
                .child(now_list),
        );

        if has_upcoming_rows {
            let upcoming_layout = queue_layout;
            let mut list = col().key("queue-upcoming-list").w_full().gap(2.0);
            if upcoming_layout.is_table {
                list = list.child(track_table_header(
                    k,
                    "queue-upcoming-table-header",
                    upcoming_layout,
                ));
            }
            for (offset, track) in s.queue[upcoming_start..].iter().enumerate() {
                let q_index = upcoming_start + offset;
                let remove_btn = IconButton::new(&icons::CLOSE)
                    .variant(IconButtonVariant::GhostDanger)
                    .control_size(ControlSize::Regular)
                    .label(format!("Remove {} from queue", track.title))
                    .help("Remove from queue")
                    .on_press(move |s: &mut AppState| s.remove_from_queue(q_index))
                    .build(k)
                    .key(format!("queue-remove-{q_index}"))
                    .press_scale(theme::PRESS_SCALE_CONTROL);

                list = list.child(track_list_row(
                    s,
                    k,
                    track,
                    Some(offset + 1),
                    Some(q_index),
                    None,
                    40.0,
                    format!("queue-row-{q_index}"),
                    show_source,
                    upcoming_layout,
                    Some(remove_btn),
                    move |s: &mut AppState| s.play_queue_index(q_index),
                ));
            }
            root = root
                .child(Divider::horizontal().build(k))
                .child(
                    col()
                        .key("queue-upcoming-section")
                        .w_full()
                        .gap(sp::SM)
                        .child(
                            text("Next in Queue")
                                .font(ty::SECTION)
                                .color(k.c.text_base),
                        )
                        .child(list),
                );
        }
    }

    root
}

#[derive(Clone, Copy)]
struct TrackRowLayout {
    is_table: bool,
    show_album_col: bool,
    show_album_in_subtitle: bool,
    has_extra_action: bool,
}

impl TrackRowLayout {
    fn table(is_compact: bool, content_w: f32, has_extra_action: bool) -> Self {
        let is_table = !is_compact && content_w >= 540.0;
        let show_album_col = is_table && content_w >= 640.0;
        Self {
            is_table,
            show_album_col,
            show_album_in_subtitle: !show_album_col,
            has_extra_action,
        }
    }

    fn compact() -> Self {
        Self {
            is_table: false,
            show_album_col: false,
            show_album_in_subtitle: true,
            has_extra_action: false,
        }
    }

    fn without_album_col(mut self) -> Self {
        self.show_album_col = false;
        self.show_album_in_subtitle = false;
        self
    }
}

const LEVEL_BAR_0: &[Beat] = &[
    Beat::new(0.0).translate(0.0, 7.0),
    Beat::new(0.24).translate(0.0, 1.5).easing(Easing::EASE_IN_OUT),
    Beat::new(0.48).translate(0.0, 8.5).easing(Easing::EASE_IN_OUT),
    Beat::new(0.72).translate(0.0, 3.0).easing(Easing::EASE_IN_OUT),
    Beat::new(0.92).translate(0.0, 7.0).easing(Easing::EASE_IN_OUT),
];

const LEVEL_BAR_1: &[Beat] = &[
    Beat::new(0.0).translate(0.0, 2.0),
    Beat::new(0.28).translate(0.0, 7.5).easing(Easing::EASE_IN_OUT),
    Beat::new(0.56).translate(0.0, 0.5).easing(Easing::EASE_IN_OUT),
    Beat::new(0.86).translate(0.0, 6.5).easing(Easing::EASE_IN_OUT),
    Beat::new(1.14).translate(0.0, 2.0).easing(Easing::EASE_IN_OUT),
];

const LEVEL_BAR_2: &[Beat] = &[
    Beat::new(0.0).translate(0.0, 5.0),
    Beat::new(0.20).translate(0.0, 8.5).easing(Easing::EASE_IN_OUT),
    Beat::new(0.42).translate(0.0, 2.0).easing(Easing::EASE_IN_OUT),
    Beat::new(0.60).translate(0.0, 7.0).easing(Easing::EASE_IN_OUT),
    Beat::new(0.78).translate(0.0, 5.0).easing(Easing::EASE_IN_OUT),
];

fn playing_level_indicator(k: &Kit, key_prefix: &str, animate: bool) -> El {
    let ink = theme::accent_icon(k);
    let specs: [(&'static [Beat], f32); 3] = [
        (LEVEL_BAR_0, 5.0),
        (LEVEL_BAR_1, 10.0),
        (LEVEL_BAR_2, 7.0),
    ];

    let mut bars = row()
        .key(format!("{key_prefix}-level-bars"))
        .size(14.0, 12.0)
        .justify_center()
        .items_end()
        .gap(2.0)
        .a11y_hidden();

    for (i, (beats, static_h)) in specs.into_iter().enumerate() {
        if animate {
            let fill_bar = el()
                .key(format!("{key_prefix}-bar-{i}"))
                .w(2.0)
                .h(12.0)
                .radius(1.0)
                .fill(ink)
                .a11y_hidden()
                .sequence(Sequence::new(beats).repeating());
            let slot = el()
                .key(format!("{key_prefix}-bar-slot-{i}"))
                .w(2.0)
                .h(12.0)
                .clip_rounded(1.0)
                .a11y_hidden()
                .child(fill_bar);
            bars = bars.child(slot);
        } else {
            let bar = el()
                .key(format!("{key_prefix}-bar-{i}"))
                .w(2.0)
                .h(static_h)
                .radius(1.0)
                .fill(ink)
                .a11y_hidden();
            bars = bars.child(bar);
        }
    }

    bars
}

fn track_table_header(k: &Kit, key: impl Into<String>, layout: TrackRowLayout) -> El {
    let header_font = TextStyle {
        size: 11.0,
        weight: 500.0,
        line_height: 14.0,
        ..k.ty.small
    };
    let trailing_w = if layout.has_extra_action { 92.0 } else { 60.0 };

    let mut main_cols = row()
        .grow(1.0)
        .min_w(0.0)
        .center_y()
        .gap(12.0)
        .child(
            text("Title")
                .grow(if layout.show_album_col { 1.5 } else { 1.0 })
                .min_w(0.0)
                .dir(Direction::Ltr)
                .align(Align::Start)
                .font(header_font)
                .color(k.c.text_faint)
                .single_line(),
        );

    if layout.show_album_col {
        main_cols = main_cols.child(
            text("Album")
                .grow(1.0)
                .min_w(0.0)
                .dir(Direction::Ltr)
                .align(Align::Start)
                .font(header_font)
                .color(k.c.text_faint)
                .single_line(),
        );
    }

    row()
        .key(key)
        .w_full()
        .min_w(0.0)
        .px(12.0)
        .pt(2.0)
        .pb(8.0)
        .mb(2.0)
        .gap(12.0)
        .center_y()
        .border_sides([0.0, 0.0, 1.0, 0.0], k.alpha(k.c.border_muted, 0.55))
        .child(
            text("#")
                .w(36.0)
                .align(Align::Center)
                .font(header_font)
                .color(k.c.text_faint)
                .single_line(),
        )
        .child(main_cols)
        .child(el().w(trailing_w).h(14.0).a11y_hidden())
        .child(
            text("Time")
                .w(48.0)
                .align(Align::End)
                .font(header_font)
                .color(k.c.text_faint)
                .single_line(),
        )
}

#[allow(clippy::too_many_arguments)]
fn track_list_row(
    s: &AppState,
    k: &Kit,
    track: &Track,
    index_num: Option<usize>,
    queue_index: Option<usize>,
    playlist_browse_id: Option<String>,
    art_size: f32,
    key: String,
    show_source_label: bool,
    layout: TrackRowLayout,
    trailing_action: Option<El>,
    on_play: impl Fn(&mut AppState) + Send + Sync + 'static,
) -> El {
    let is_current = s.is_track_current_for(track.provider, &track.video_id);
    let is_playing = is_current && s.playback.status == PlaybackStatus::Playing;
    let is_buffering = is_current && s.playback.status == PlaybackStatus::Buffering;
    let is_playing_or_buffering = is_playing || is_buffering;
    let can_toggle_current = is_current
        && matches!(
            s.playback.status,
            PlaybackStatus::Playing | PlaybackStatus::Buffering | PlaybackStatus::Paused
        );
    let row_hover_key = format!("{key}-t-{}-{}", track.provider.id(), track.video_id);
    let is_hovered = s.hovered_track_row_key.as_deref() == Some(row_hover_key.as_str());

    let on_play: RowPlayAction = Arc::new(on_play);
    let subtitle_row = track_subtitle_row_with_album(
        s,
        k,
        track,
        &key,
        show_source_label,
        layout.show_album_in_subtitle,
        false,
        Some(Arc::clone(&on_play)),
    );

    let title_color = if is_current {
        theme::accent_text(k)
    } else {
        k.c.text_base
    };
    let time_font = ty::mono_time(k);
    let duration_str = track.display_duration();
    let has_index_lane = layout.is_table || index_num.is_some();

    let mut art = cover_art(
        s,
        k,
        track.thumbnail_url.as_deref(),
        art_size,
        k.radius.md,
        format!("{key}-art"),
    );
    if !has_index_lane && (is_current || is_hovered) {
        let overlay_glyph = if is_current {
            if is_hovered {
                icon(
                    if is_playing_or_buffering {
                        &icons::PAUSE
                    } else {
                        &icons::PLAY
                    },
                    13.0,
                )
                .color(theme::accent_icon(k))
                .a11y_hidden()
            } else if is_buffering {
                Spinner::new()
                    .size(12.0)
                    .color(theme::accent_icon(k))
                    .build(k)
            } else {
                playing_level_indicator(k, &key, is_playing && s.window_focused)
            }
        } else {
            icon(&icons::PLAY, 13.0)
                .color(Color::WHITE)
                .a11y_hidden()
        };
        art = art.child(
            el().key(format!("{key}-art-active"))
                .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
                .fill(Color::BLACK.alpha(0.48))
                .center()
                .a11y_hidden()
                .child(overlay_glyph),
        );
    }

    let title_col = col()
        .key(format!("{key}-meta"))
        .grow(1.0)
        .min_w(0.0)
        .items_start()
        .dir(Direction::Ltr)
        .gap(2.0)
        .child(
            text(track.title.clone())
                .w_full()
                .dir(Direction::Ltr)
                .align(Align::Start)
                .font(k.ty.body_medium)
                .color(title_color)
                .truncate(),
        )
        .child(subtitle_row);

    let title_lane = row()
        .key(format!("{key}-title-lane"))
        .grow(if layout.show_album_col { 1.5 } else { 1.0 })
        .min_w(0.0)
        .center_y()
        .gap(if layout.is_table { 12.0 } else { 10.0 })
        .child(art)
        .child(title_col);

    let on_play_trigger = Arc::clone(&on_play);
    let mut trigger = row()
        .key("trigger")
        .role("button")
        .label(track.title.clone())
        .grow(1.0)
        .min_w(0.0)
        .center_y()
        .gap(12.0)
        .radius(k.radius.sm)
        .focusable(true)
        .press_on_return()
        .cursor(Cursor::Pointer)
        .press_scale(theme::PRESS_SCALE_ROW)
        .on_press_tx(move |s: &mut AppState, tx| {
            s.clear_inline_nav_hover_with_tx(tx);
            if can_toggle_current {
                s.toggle_play_pause();
            } else {
                on_play_trigger(s);
            }
        })
        .child(title_lane);

    if layout.show_album_col {
        let mut album_cell = row()
            .key(format!("{key}-album-lane"))
            .grow(1.0)
            .min_w(0.0)
            .center_y()
            .dir(Direction::Ltr);
        if let Some(album) = track
            .album
            .as_deref()
            .map(str::trim)
            .filter(|a| !a.is_empty())
        {
            let track_album = track.clone();
            let album_key = format!(
                "{key}-col-album-{}-{}",
                track.provider.id(),
                track.video_id
            );
            album_cell = album_cell.child(hover_armed_inline_nav_link(
                s,
                k,
                album_key,
                album,
                k.ty.small,
                false,
                Arc::clone(&on_play),
                move |s: &mut AppState| s.open_album_for_track(&track_album),
            ));
        }
        trigger = trigger.child(album_cell);
    }

    let trigger = k.focus_ring(trigger, 2.0, -2.0);

    let can_like = s.is_provider_authenticated(track.provider) || s.is_demo_scene;
    let is_liked = s.is_track_liked_for(track.provider, &track.video_id, track.is_liked);
    let mut like_slot = el()
        .key(format!("{key}-like-slot"))
        .w(28.0)
        .h(28.0)
        .center();
    if can_like && (is_liked || is_hovered) {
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
            .key(format!("{key}-like"))
            .checked(is_liked)
            .press_scale(theme::PRESS_SCALE_CONTROL);
        like_slot = like_slot.child(like_btn);
    }

    let mut more_slot = el()
        .key(format!("{key}-more-slot"))
        .w(28.0)
        .h(28.0)
        .center();
    if is_hovered {
        let ctx_target = ContextMenuTarget::Track {
            track: track.clone(),
            queue_index,
            playlist_browse_id: playlist_browse_id.clone(),
        };
        let more_btn = IconButton::from_el(icon(&icons::MORE, 14.0).color(k.c.icon_muted))
            .variant(IconButtonVariant::GhostMuted)
            .control_size(ControlSize::Large)
            .label("More options")
            .help("More options")
            .on_press_tx(move |s: &mut AppState, tx| {
                tx.instant();
                let _ = s.clear_inline_nav_hover_with_tx(tx);
                let point = tx
                    .press_point()
                    .map(|p| p.window())
                    .unwrap_or(PointerPress { x: 240.0, y: 200.0 });
                s.open_context_menu(ctx_target.clone(), point);
            })
            .build(k)
            .key(format!("{key}-more"))
            .press_scale(theme::PRESS_SCALE_CONTROL);
        more_slot = more_slot.child(more_btn);
    }

    let mut trailing_slots = row()
        .key(format!("{key}-trailing"))
        .center_y()
        .gap(4.0)
        .child(like_slot);
    if layout.has_extra_action || trailing_action.is_some() {
        let mut extra_slot = el()
            .key(format!("{key}-extra-slot"))
            .w(28.0)
            .h(28.0)
            .center();
        if let Some(action) = trailing_action {
            extra_slot = extra_slot.child(action);
        }
        trailing_slots = trailing_slots.child(extra_slot);
    }
    trailing_slots = trailing_slots.child(more_slot);

    let time_w = if layout.is_table { 48.0 } else { 44.0 };
    let time_el = text(duration_str)
        .w(time_w)
        .align(Align::End)
        .font(time_font)
        .color(k.c.text_faint)
        .single_line();

    let row_fill = if is_current {
        k.c.layer_01
    } else {
        Color::TRANSPARENT
    };

    let mut row_el = k.apply_hover_motion(
        row()
            .key(key.clone())
            .role("listitem")
            .w_full()
            .min_w(0.0)
            .px(if layout.is_table { 12.0 } else { 8.0 })
            .py(6.0)
            .gap(if layout.is_table { 12.0 } else { 8.0 })
            .center_y()
            .radius(k.radius.md)
            .fill(row_fill)
            .hover(k.c.hover),
    );

    if has_index_lane {
        let lane_w = if layout.is_table { 36.0 } else { 28.0 };
        let index_content = if is_current {
            if is_hovered {
                let on_play_toggle = Arc::clone(&on_play);
                IconButton::from_el(
                    icon(
                        if is_playing_or_buffering {
                            &icons::PAUSE
                        } else {
                            &icons::PLAY
                        },
                        13.0,
                    )
                    .color(theme::accent_icon(k)),
                )
                .variant(IconButtonVariant::GhostMuted)
                .control_size(ControlSize::Regular)
                .label(if is_playing_or_buffering {
                    "Pause"
                } else {
                    "Play"
                })
                .on_press_tx(move |s: &mut AppState, tx| {
                    s.clear_inline_nav_hover_with_tx(tx);
                    if can_toggle_current {
                        s.toggle_play_pause();
                    } else {
                        on_play_toggle(s);
                    }
                })
                .build(k)
                .key(format!("{key}-index-toggle"))
                .press_scale(theme::PRESS_SCALE_CONTROL)
            } else if is_buffering {
                Spinner::new()
                    .size(12.0)
                    .color(theme::accent_icon(k))
                    .build(k)
            } else {
                playing_level_indicator(k, &key, is_playing && s.window_focused)
            }
        } else if is_hovered {
            let on_play_idx = Arc::clone(&on_play);
            IconButton::from_el(icon(&icons::PLAY, 12.0).color(k.c.icon_base))
                .variant(IconButtonVariant::GhostMuted)
                .control_size(ControlSize::Regular)
                .label(format!("Play {}", track.title))
                .on_press_tx(move |s: &mut AppState, tx| {
                    s.clear_inline_nav_hover_with_tx(tx);
                    on_play_idx(s);
                })
                .build(k)
                .key(format!("{key}-index-play"))
                .press_scale(theme::PRESS_SCALE_CONTROL)
        } else {
            let label = index_num.map(|n| n.to_string()).unwrap_or_default();
            text(label)
                .w(lane_w)
                .align(Align::Center)
                .font(time_font)
                .color(k.c.text_faint)
                .single_line()
        };

        let index_lane = el()
            .key(format!("{key}-index-lane"))
            .w(lane_w)
            .h(28.0)
            .center()
            .child(index_content);
        row_el = row_el.child(index_lane);
    }

    let row_el = row_el
        .child(trigger)
        .child(trailing_slots)
        .child(time_el);

    attach_track_interactions(
        row_el,
        track.clone(),
        queue_index,
        playlist_browse_id,
        true,
        key,
        true,
        true,
    )
}

#[allow(clippy::too_many_arguments)]
fn attach_track_interactions(
    element: El,
    track: Track,
    queue_index: Option<usize>,
    playlist_browse_id: Option<String>,
    prewarm: bool,
    slot_key: String,
    fill_width: bool,
    track_row_hover: bool,
) -> El {
    let inner = if prewarm && track.provider == MusicProvider::YouTubeMusic {
        let provider = track.provider;
        let video_id = track.video_id.clone();
        element.on_hover_change(move |s: &mut AppState, inside, tx| {
            tx.live_only();
            s.handle_track_hover_prebuffer(provider, &video_id, inside, tx);
        })
    } else {
        element
    };
    let share_target = ShareTarget::from_track(&track);
    let hover_key = format!("{slot_key}-t-{}-{}", track.provider.id(), track.video_id);
    let slot_for_hover = hover_key.clone();
    let row_key_for_hover = hover_key.clone();
    let ctx_target = ContextMenuTarget::Track {
        track,
        queue_index,
        playlist_browse_id,
    };
    let mut wrapper = el().key(hover_key).min_w(0.0).child(inner);
    if fill_width {
        wrapper = wrapper.w_full();
    }
    wrapper
        .on_secondary_press(move |s: &mut AppState, point, tx| {
            tx.instant();
            let _ = s.clear_inline_nav_hover_with_tx(tx);
            s.open_context_menu(ctx_target.clone(), point);
        })
        .on_hover_change(move |s: &mut AppState, inside, tx| {
            s.set_hovered_share_target(slot_for_hover.clone(), share_target.clone(), inside);
            if track_row_hover {
                let changed = if inside {
                    s.hovered_track_row_key.as_deref() != Some(row_key_for_hover.as_str())
                } else {
                    s.hovered_track_row_key.as_deref() == Some(row_key_for_hover.as_str())
                };
                if changed {
                    tx.local_only();
                    tx.instant();
                    if inside {
                        s.set_hovered_track_row(Some(row_key_for_hover.clone()));
                    } else {
                        s.set_hovered_track_row(None);
                    }
                } else {
                    tx.live_only();
                }
            } else {
                tx.live_only();
            }
        })
}

fn attach_browse_interactions(
    element: El,
    browse: BrowseSummary,
    slot_key: String,
    fill_width: bool,
) -> El {
    let share_target = ShareTarget::from_browse(&browse);
    let hover_key = format!("{slot_key}-b-{}-{}", browse.provider.id(), browse.browse_id);
    let slot_for_hover = hover_key.clone();
    let ctx_target = ContextMenuTarget::Browse(browse);
    let mut wrapper = el().key(hover_key).min_w(0.0).child(element);
    if fill_width {
        wrapper = wrapper.w_full();
    }
    wrapper
        .on_secondary_press(move |s: &mut AppState, point, tx| {
            tx.instant();
            let _ = s.clear_inline_nav_hover_with_tx(tx);
            s.open_context_menu(ctx_target.clone(), point);
        })
        .on_hover_change(move |s: &mut AppState, inside, tx| {
            tx.live_only();
            s.set_hovered_share_target(slot_for_hover.clone(), share_target.clone(), inside);
        })
}

fn shelf_item_provider(item: &ShelfItem) -> MusicProvider {
    match item {
        ShelfItem::Track(track) => track.provider,
        ShelfItem::Browse(browse) => browse.provider,
    }
}

fn subtitle_contains_provider(s: &str) -> bool {
    let lower = s.to_ascii_lowercase();
    lower.contains("youtube music") || lower.contains("yt music") || lower.contains("spotify")
}

fn append_source_label(base: &str, provider: MusicProvider, show_source: bool) -> String {
    let trimmed = base.trim();
    if !show_source || subtitle_contains_provider(trimmed) {
        return trimmed.to_string();
    }
    let label = provider.short_label();
    if trimmed.is_empty() {
        label.to_string()
    } else {
        format!("{trimmed} · {label}")
    }
}

fn has_mixed_providers<'a>(tracks: impl IntoIterator<Item = &'a Track>) -> bool {
    let mut has_yt = false;
    let mut has_sp = false;
    for track in tracks {
        match track.provider {
            MusicProvider::YouTubeMusic => has_yt = true,
            MusicProvider::Spotify => has_sp = true,
        }
        if has_yt && has_sp {
            return true;
        }
    }
    false
}

type CalloutAction = (&'static str, fn(&mut AppState));

fn error_action_for_message(err: &str, retry_action: CalloutAction) -> CalloutAction {
    if crate::innertube::is_session_expired_error(err) {
        #[cfg(target_os = "macos")]
        {
            ("Sign in via WebKit", |s: &mut AppState| {
                s.open_webkit_login_window()
            })
        }
        #[cfg(not(target_os = "macos"))]
        {
            ("Open Accounts", |s: &mut AppState| s.open_accounts_modal())
        }
    } else {
        retry_action
    }
}

fn loading_callout(k: &Kit, key: &'static str, message: &'static str) -> El {
    el().w_full()
        .max_w(520.0)
        .child(
            Callout::neutral()
                .leading(Spinner::new().size(16.0).color(theme::accent_icon(k)).build(k))
                .description(message)
                .build(k)
                .key(key),
        )
}

fn error_callout(
    k: &Kit,
    key: &'static str,
    message: String,
    action: Option<CalloutAction>,
) -> El {
    let mut callout = Callout::danger()
        .role("alert")
        .description(message);

    if let Some((label, handler)) = action {
        callout = callout.action(
            Button::new(label)
                .variant(ButtonVariant::Neutral)
                .control_size(ControlSize::Regular)
                .on_press(handler)
                .build(k)
                .key(format!("{key}-action"))
                .press_scale(theme::PRESS_SCALE_CONTROL),
        );
    }

    el().w_full().max_w(520.0).child(callout.build(k).key(key))
}

fn empty_callout(
    k: &Kit,
    key: &'static str,
    message: impl Into<String>,
    action: Option<CalloutAction>,
) -> El {
    let mut callout = Callout::neutral().description(message);

    if let Some((label, handler)) = action {
        callout = callout.action(
            Button::new(label)
                .variant(ButtonVariant::Neutral)
                .control_size(ControlSize::Regular)
                .on_press(handler)
                .build(k)
                .key(format!("{key}-action"))
                .press_scale(theme::PRESS_SCALE_CONTROL),
        );
    }

    el().w_full().max_w(520.0).child(callout.build(k).key(key))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rtl_track_title_aligns_to_leading_edge() {
        use rune::render::KIND_GLYPH;
        use rune::{Cx, Env, Runtime};

        fn view(_: &(), _: &mut Cx<()>) -> El {
            col()
                .w(320.0)
                .items_start()
                .dir(Direction::Ltr)
                .child(
                    text("عالية على أبخرة النسغ البدائية")
                        .w_full()
                        .dir(Direction::Ltr)
                        .align(Align::Start)
                        .truncate(),
                )
        }

        let mut rt = Runtime::new((), view, (320.0, 80.0), Env::new(true, 1.0));
        rt.frame(0.0);

        let glyph_rects: Vec<[f32; 4]> = rt
            .instances
            .iter()
            .filter(|inst| inst.params[1] == KIND_GLYPH)
            .map(|inst| inst.rect)
            .collect();
        assert!(
            !glyph_rects.is_empty(),
            "expected Arabic track title to emit glyph instances"
        );

        let min_x = glyph_rects
            .iter()
            .map(|rect| rect[0])
            .fold(f32::INFINITY, f32::min);
        let max_x = glyph_rects
            .iter()
            .map(|rect| rect[0] + rect[2])
            .fold(f32::NEG_INFINITY, f32::max);

        assert!(
            min_x < 16.0,
            "expected RTL track title with Direction::Ltr + Align::Start to start near leading edge (x < 16.0), got min_x={min_x}, max_x={max_x}"
        );
        assert!(
            max_x < 304.0,
            "expected RTL track title not to be pushed flush against the right edge of the 320px container, got min_x={min_x}, max_x={max_x}"
        );
    }

    #[test]
    fn track_row_layout_album_visibility_distinguishes_narrow_from_album_page() {
        let wide = TrackRowLayout::table(false, 800.0, false);
        assert!(wide.is_table);
        assert!(wide.show_album_col);
        assert!(!wide.show_album_in_subtitle);

        let narrow_table = TrackRowLayout::table(false, 580.0, false);
        assert!(narrow_table.is_table);
        assert!(!narrow_table.show_album_col);
        assert!(narrow_table.show_album_in_subtitle);

        let compact = TrackRowLayout::compact();
        assert!(!compact.is_table);
        assert!(!compact.show_album_col);
        assert!(compact.show_album_in_subtitle);

        let album_wide = TrackRowLayout::table(false, 800.0, false).without_album_col();
        assert!(!album_wide.show_album_col);
        assert!(!album_wide.show_album_in_subtitle);

        let album_narrow = TrackRowLayout::table(true, 400.0, false).without_album_col();
        assert!(!album_narrow.show_album_col);
        assert!(!album_narrow.show_album_in_subtitle);
    }
}
