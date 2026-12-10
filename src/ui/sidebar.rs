use rune::{Align, Cx, El, Icon, TextStyle, col, el, row, text};
use rune_kit::shell::{Sidebar, SidebarRow};
use rune_kit::{ControlSize, IconButton, IconButtonVariant, Kit};

use crate::models::NavTab;
use crate::state::AppState;
use crate::theme::{self, icons, sp, ty};

pub fn sidebar(s: &AppState, cx: &mut Cx<AppState>, k: &Kit, in_drawer: bool) -> El {
    let active_library = s.active_library();
    let queue_count = (!s.queue.is_empty()).then(|| s.queue.len().to_string());
    let liked_count = (!active_library.liked_songs.is_empty())
        .then(|| active_library.liked_songs.len().to_string());
    let playlists_count = (!active_library.playlists.is_empty())
        .then(|| active_library.playlists.len().to_string());
    let albums_count =
        (!active_library.albums.is_empty()).then(|| active_library.albums.len().to_string());
    let artists_count =
        (!active_library.artists.is_empty()).then(|| active_library.artists.len().to_string());
    let history_count = {
        let count = s.history_track_count();
        (count > 0).then(|| count.to_string())
    };

    let home_row = nav_row(
        k,
        "nav-home",
        "Home",
        &icons::HOME,
        NavTab::Home,
        s.active_tab == NavTab::Home,
        None,
    );
    let search_row = nav_row(
        k,
        "nav-search",
        "Search",
        &icons::SEARCH,
        NavTab::Search,
        s.active_tab == NavTab::Search,
        None,
    );
    let queue_row = nav_row(
        k,
        "nav-queue",
        "Queue",
        &icons::QUEUE,
        NavTab::Queue,
        s.active_tab == NavTab::Queue,
        queue_count,
    );

    let liked_row = nav_row(
        k,
        "nav-liked",
        "Liked Songs",
        &icons::HEART,
        NavTab::LikedSongs,
        s.active_tab == NavTab::LikedSongs,
        liked_count,
    );
    let playlists_row = nav_row(
        k,
        "nav-playlists",
        "Playlists",
        &icons::PLAYLIST,
        NavTab::Playlists,
        s.active_tab == NavTab::Playlists,
        playlists_count,
    );
    let albums_row = nav_row(
        k,
        "nav-albums",
        "Albums",
        &icons::ALBUM,
        NavTab::Albums,
        s.active_tab == NavTab::Albums,
        albums_count,
    );
    let artists_row = nav_row(
        k,
        "nav-artists",
        "Artists",
        &icons::ARTIST,
        NavTab::Artists,
        s.active_tab == NavTab::Artists,
        artists_count,
    );
    let history_row = nav_row(
        k,
        "nav-history",
        "History",
        &icons::HISTORY,
        NavTab::History,
        s.active_tab == NavTab::History,
        history_count,
    );

    let new_playlist_btn = (s.has_any_connected_provider() || s.is_demo_scene).then(|| {
        IconButton::new(&icons::PLUS)
            .variant(IconButtonVariant::GhostMuted)
            .control_size(ControlSize::Mini)
            .label("New Playlist")
            .help("New Playlist")
            .shortcut("shift+cmd+n")
            .on_press_tx(|s: &mut AppState, tx| {
                tx.instant();
                s.close_compact_sidebar();
                s.open_create_playlist_modal(None, tx);
            })
            .build(k)
            .key("sidebar-new-playlist")
            .focusable(false)
            .press_scale(theme::PRESS_SCALE_CONTROL)
    });

    let section_header_style = TextStyle {
        family: k.ty.small.family,
        ..TextStyle::new(11.0, 500.0).lh(16.0)
    };
    let mut library_header = row()
        .key("sidebar-library-header")
        .role("heading")
        .label("Library")
        .w_full()
        .h(24.0)
        .px(sp::SM)
        .center_y()
        .justify_between()
        .child(
            text("Library")
                .font(section_header_style)
                .color(k.c.text_faint)
                .single_line()
                .a11y_hidden(),
        );
    if let Some(btn) = new_playlist_btn {
        library_header = library_header.child(btn);
    }

    let library_section = col()
        .key("sidebar-library")
        .role("group")
        .label("Library")
        .w_full()
        .pt(14.0)
        .gap(2.0)
        .child(library_header)
        .child(liked_row)
        .child(playlists_row)
        .child(albums_row)
        .child(artists_row)
        .child(history_row);

    let mut nav_builder = Sidebar::new()
        .label("Navigation")
        .inset(sp::SM)
        .row_gap(2.0);

    if in_drawer {
        let insets = cx.chrome_insets();
        let top_pad = insets.height.max(insets.top).max(44.0);
        let close_btn = IconButton::new(&icons::CLOSE)
            .variant(IconButtonVariant::GhostMuted)
            .control_size(ControlSize::Small)
            .label("Close navigation")
            .help("Close")
            .on_press(|s: &mut AppState| s.close_compact_sidebar())
            .build(k)
            .key("drawer-close")
            .press_scale(theme::PRESS_SCALE_CONTROL);

        let drawer_header = row()
            .key("drawer-header")
            .w_full()
            .px(sp::SM)
            .center_y()
            .justify_between()
            .child(
                text("Muzak")
                    .font(k.ty.ui_medium)
                    .color(k.c.text_base)
                    .single_line(),
            )
            .child(close_btn);

        nav_builder = nav_builder
            .header_padding(top_pad, sp::SM)
            .header(drawer_header);
    } else {
        nav_builder = nav_builder
            .header_padding(sp::SM, 0.0)
            .header(el().key("sidebar-top-spacer").h(0.0).a11y_hidden());
    }

    let nav = nav_builder
        .child(home_row)
        .child(search_row)
        .child(queue_row)
        .child(library_section)
        .build(k);

    col()
        .key("sidebar-shell")
        .w(224.0)
        .h_full()
        .fill(k.c.bg_deep)
        .child(el().grow(1.0).min_h(0.0).w_full().child(nav))
}

fn nav_row(
    k: &Kit,
    key: &'static str,
    label: &'static str,
    ic: &'static Icon,
    tab: NavTab,
    is_active: bool,
    count: Option<String>,
) -> El {
    let mut nav = SidebarRow::new(label)
        .height(32.0)
        .icon(ic)
        .selected(is_active)
        .on_select(move |s: &mut AppState, tx| {
            // Instant tab switch — high-frequency navigation must never feel delayed.
            tx.instant();
            s.close_compact_sidebar();
            s.select_tab(tab);
        });

    if let Some(count) = count {
        let count_el = text(count)
            .w(36.0)
            .align(Align::End)
            .font(ty::mono_time(k))
            .color(k.c.text_faint)
            .single_line();
        nav = nav.trailing(count_el);
    }

    nav.build(k)
        .key(key)
        .press_scale(theme::PRESS_SCALE_ROW)
}