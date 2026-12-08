use rune::{Cursor, Cx, El, Icon, col, el, icon, row, text};
use rune_kit::shell::{Sidebar, SidebarRow, SidebarSection};
use rune_kit::{
    Badge, BadgeVariant, ControlSize, Divider, IconButton, IconButtonVariant, Kit, Spinner,
};

use crate::models::NavTab;
use crate::state::AppState;
use crate::theme::{self, icons, sp, ty};

pub fn sidebar(s: &AppState, cx: &mut Cx<AppState>, k: &Kit) -> El {
    let insets = cx.chrome_insets();
    let top_drag = insets.height.max(insets.top).max(40.0);

    let is_dev = crate::app_env::is_dev_mode();

    let brand_badge = {
        let base = el()
            .key("brand-badge")
            .size(28.0, 28.0)
            .radius(7.0)
            .clip_rounded(7.0)
            .border(1.0, k.c.border_muted);
        if let Some(px) = s.artwork.brand_icon_pixels() {
            base.pixels_fit(px, rune::SurfaceFit::Fill)
        } else {
            base.center()
                .fill(theme::accent(k))
                .child(icon(&icons::MUSIC, 14.0).color(k.c.text_contrast))
        }
    };

    let mut brand = row()
        .key("sidebar-brand")
        .w_full()
        .px(sp::SM)
        .py(sp::XS)
        .gap(10.0)
        .center_y()
        .window_drag()
        .child(brand_badge)
        .child(
            text("Muzak")
                .key("brand-title")
                .font(ty::SECTION)
                .color(k.c.text_base)
                .single_line(),
        );

    if is_dev {
        brand = brand.child(
            Badge::new("DEV")
                .variant(BadgeVariant::Accent)
                .mono()
                .build(k)
                .key("brand-dev-badge"),
        );
    }

    let active_library = s.active_library();
    let queue_count = (!s.queue.is_empty()).then(|| s.queue.len().to_string());
    let liked_count =
        (!active_library.liked_songs.is_empty()).then(|| active_library.liked_songs.len().to_string());
    let playlists_count =
        (!active_library.playlists.is_empty()).then(|| active_library.playlists.len().to_string());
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
        None,
    );

    let liked_row = nav_row(
        k,
        "nav-liked",
        "Liked Songs",
        &icons::HEART,
        NavTab::LikedSongs,
        s.active_tab == NavTab::LikedSongs,
        liked_count,
        None,
    );
    let new_playlist_btn = (s.has_any_connected_provider() || s.is_demo_scene).then(|| {
        IconButton::new(&icons::PLUS)
            .variant(IconButtonVariant::Ghost)
            .control_size(ControlSize::Small)
            .label("New Playlist")
            .shortcut("shift+cmd+n")
            .on_press_tx(|s: &mut AppState, tx| {
                tx.instant();
                s.close_compact_sidebar();
                s.open_create_playlist_modal(None, tx);
            })
            .build(k)
            .key("sidebar-new-playlist")
            .focusable(false)
            .press_scale(0.95)
    });
    let playlists_row = nav_row(
        k,
        "nav-playlists",
        "Playlists",
        &icons::PLAYLIST,
        NavTab::Playlists,
        s.active_tab == NavTab::Playlists,
        playlists_count,
        new_playlist_btn,
    );
    let albums_row = nav_row(
        k,
        "nav-albums",
        "Albums",
        &icons::ALBUM,
        NavTab::Albums,
        s.active_tab == NavTab::Albums,
        albums_count,
        None,
    );
    let artists_row = nav_row(
        k,
        "nav-artists",
        "Artists",
        &icons::ARTIST,
        NavTab::Artists,
        s.active_tab == NavTab::Artists,
        artists_count,
        None,
    );
    let history_row = nav_row(
        k,
        "nav-history",
        "History",
        &icons::HISTORY,
        NavTab::History,
        s.active_tab == NavTab::History,
        history_count,
        None,
    );

    let library_section = SidebarSection::new("Library")
        .key("sidebar-library")
        .row(liked_row)
        .row(playlists_row)
        .row(albums_row)
        .row(artists_row)
        .row(history_row);

    let has_connected = s.has_any_connected_provider();
    let profile_label = s.profile_footer_label();
    let avatar_content = if s.is_signing_in_spotify && !has_connected {
        Spinner::new().size(12.0).color(k.c.icon_muted).build(k)
    } else if let Some(initial) = s.profile_avatar_initial() {
        text(initial)
            .font(k.ty.small_medium)
            .color(k.c.text_base)
            .single_line()
    } else {
        icon(&icons::USER, 13.0).color(k.c.icon_muted)
    };

    let avatar = el()
        .key("sidebar-profile-avatar")
        .size(24.0, 24.0)
        .radius(12.0)
        .center()
        .fill(k.c.layer_02)
        .border(1.0, k.c.border_muted)
        .a11y_hidden()
        .child(avatar_content);

    let profile_btn = k.focus_ring(
        k.interactive(
            row()
                .key("sidebar-profile-btn")
                .role("button")
                .label(profile_label.clone())
                .focusable(true)
                .press_on_return()
                .w_full()
                .h(38.0)
                .px(sp::SM)
                .gap(10.0)
                .radius(k.radius.md)
                .center_y()
                .press_scale(0.98)
                .cursor(Cursor::Pointer)
                .child(avatar)
                .child(
                    text(profile_label)
                        .grow(1.0)
                        .min_w(0.0)
                        .font(k.ty.ui_medium)
                        .color(if has_connected {
                            k.c.text_base
                        } else {
                            k.c.text_muted
                        })
                        .truncate()
                        .a11y_hidden(),
                )
                .child(
                    icon(&icons::CHEVRON_RIGHT, 13.0)
                        .color(k.c.icon_faint)
                        .a11y_hidden(),
                )
                .on_press_tx(|s: &mut AppState, tx| {
                    tx.instant();
                    s.close_compact_sidebar();
                    s.open_accounts_modal();
                }),
        ),
        2.0,
        1.0,
    );

    let nav = Sidebar::new()
        .label("Navigation")
        .inset(sp::SM)
        .header_padding(0.0, 14.0)
        .row_gap(2.0)
        .header(brand)
        .child(home_row)
        .child(search_row)
        .child(queue_row)
        .child(
            el().key("sidebar-divider")
                .w_full()
                .px(sp::SM)
                .py(sp::SM)
                .child(Divider::horizontal().build(k)),
        )
        .section(library_section)
        .footer(
            el().key("sidebar-footer-divider")
                .w_full()
                .pb(sp::XS)
                .child(Divider::horizontal().build(k)),
        )
        .footer(profile_btn)
        .build(k);

    col()
        .key("sidebar-shell")
        .w(228.0)
        .h_full()
        .fill(k.c.bg_deep)
        .border_sides([0.0, 1.0, 0.0, 0.0], k.c.border_muted)
        .child(
            el().key("sidebar-drag-top")
                .w_full()
                .h(top_drag)
                .window_drag(),
        )
        .child(el().grow(1.0).min_h(0.0).w_full().child(nav))
}

#[allow(clippy::too_many_arguments)]
fn nav_row(
    k: &Kit,
    key: &'static str,
    label: &'static str,
    ic: &'static Icon,
    tab: NavTab,
    is_active: bool,
    badge: Option<String>,
    trailing_action: Option<El>,
) -> El {
    let icon_color = if is_active {
        theme::accent_icon(k)
    } else {
        k.c.icon_muted
    };

    let mut nav = SidebarRow::new(label)
        .height(34.0)
        .avatar(icon(ic, 16.0).color(icon_color))
        .selected(is_active)
        .on_select(move |s: &mut AppState, tx| {
            // Instant tab switch — high-frequency navigation must never feel delayed.
            tx.instant();
            s.close_compact_sidebar();
            s.select_tab(tab);
        });

    let badge_el = badge.map(|count| {
        Badge::new(count)
            .variant(BadgeVariant::Subtle)
            .mono()
            .build(k)
    });

    match (badge_el, trailing_action) {
        (Some(badge_el), Some(action_el)) => {
            nav = nav.trailing(
                row()
                    .center_y()
                    .gap(4.0)
                    .child(badge_el)
                    .child(action_el),
            );
        }
        (Some(badge_el), None) => {
            nav = nav.trailing(badge_el);
        }
        (None, Some(action_el)) => {
            nav = nav.trailing(action_el);
        }
        (None, None) => {}
    }

    nav.build(k).key(key)
}
