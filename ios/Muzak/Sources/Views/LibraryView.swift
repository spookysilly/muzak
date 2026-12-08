import SwiftUI

private enum LibrarySegment: String, CaseIterable, Identifiable {
    case likedSongs = "Liked Songs"
    case playlists = "Playlists"
    case albums = "Albums"
    case artists = "Artists"
    case history = "History"

    var id: String { rawValue }
}

struct LibraryView: View {
    @EnvironmentObject private var appState: AppState
    @State private var segment: LibrarySegment = .likedSongs

    var body: some View {
        ScrollView(.vertical, showsIndicators: false) {
            VStack(alignment: .leading, spacing: 18) {
                headerRow
                segmentBar

                if isLoadingCurrentSegment {
                    ProgressView()
                        .tint(MuzakTheme.accent)
                        .frame(maxWidth: .infinity)
                        .padding(.top, 64)
                } else {
                    switch segment {
                    case .likedSongs:
                        likedSongsSection
                    case .playlists:
                        playlistsSection
                    case .albums:
                        albumsSection
                    case .artists:
                        artistsSection
                    case .history:
                        historySection
                    }
                }
            }
            .padding(.top, 10)
            .padding(.bottom, MuzakTheme.bottomChromeInset)
        }
        .background(MuzakTheme.canvas.ignoresSafeArea())
        .refreshable {
            await appState.loadLibrary()
        }
        .toolbar(.hidden, for: .navigationBar)
        .onAppear {
            syncLibraryViewportSection()
        }
        .onChange(of: segment) { _, _ in
            syncLibraryViewportSection()
        }
    }

    private var isLoadingCurrentSegment: Bool {
        guard appState.isLoadingLibrary else { return false }
        switch segment {
        case .likedSongs:
            return appState.likedSongs.isEmpty
        case .playlists:
            return appState.playlists.isEmpty
        case .albums:
            return appState.libraryAlbums.isEmpty
        case .artists:
            return appState.libraryArtists.isEmpty
        case .history:
            return false
        }
    }

    private func syncLibraryViewportSection() {
        let section: LibraryViewportSection
        switch segment {
        case .likedSongs:
            section = .likedSongs
        case .playlists:
            section = .playlists
        case .albums:
            section = .albums
        case .artists:
            section = .artists
        case .history:
            section = .history
        }
        appState.setActiveLibrarySection(section)
    }

    private var headerRow: some View {
        HStack(spacing: 10) {
            Text("Library")
                .font(.system(size: 27, weight: .bold))
                .foregroundStyle(MuzakTheme.inkPrimary)

            Spacer()

            Button {
                appState.createPlaylistSeedTrack = nil
                appState.showCreatePlaylist = true
            } label: {
                Image(systemName: "plus")
                    .font(.system(size: 16, weight: .semibold))
                    .foregroundStyle(MuzakTheme.inkPrimary)
                    .frame(width: 34, height: 34)
                    .background(
                        Circle()
                            .fill(MuzakTheme.surfaceElevated)
                            .overlay(Circle().strokeBorder(MuzakTheme.hairline, lineWidth: 1))
                    )
            }
            .buttonStyle(.plain)
            .accessibilityLabel("New Playlist")

            Button {
                appState.showAccounts = true
            } label: {
                Group {
                    if let initial = appState.authStatus.avatarInitial {
                        Text(initial)
                            .font(.system(size: 14, weight: .semibold))
                    } else {
                        Image(systemName: "person.fill")
                            .font(.system(size: 14, weight: .semibold))
                    }
                }
                .foregroundStyle(MuzakTheme.inkPrimary)
                .frame(width: 34, height: 34)
                .background(
                    Circle()
                        .fill(MuzakTheme.surfaceElevated)
                        .overlay(Circle().strokeBorder(MuzakTheme.hairline, lineWidth: 1))
                )
            }
            .buttonStyle(.plain)
            .accessibilityLabel("Accounts")
        }
        .padding(.horizontal, MuzakTheme.horizontalPadding)
    }

    private var segmentBar: some View {
        ScrollView(.horizontal, showsIndicators: false) {
            HStack(spacing: 8) {
                ForEach(LibrarySegment.allCases) { item in
                    let isSelected = segment == item
                    Button {
                        withAnimation(.snappy(duration: 0.2)) {
                            segment = item
                        }
                    } label: {
                        Text(item.rawValue)
                            .font(.system(size: 13.5, weight: isSelected ? .semibold : .medium))
                            .foregroundStyle(isSelected ? MuzakTheme.canvas : MuzakTheme.inkMuted)
                            .padding(.horizontal, 14)
                            .frame(height: 32)
                            .background(
                                Capsule(style: .continuous)
                                    .fill(isSelected ? MuzakTheme.inkPrimary : MuzakTheme.surface)
                                    .overlay(
                                        Capsule(style: .continuous)
                                            .strokeBorder(isSelected ? Color.clear : MuzakTheme.hairline, lineWidth: 1)
                                    )
                            )
                    }
                    .buttonStyle(.plain)
                }
            }
            .padding(.horizontal, MuzakTheme.horizontalPadding)
        }
    }

    @ViewBuilder
    private var likedSongsSection: some View {
        if appState.likedSongs.isEmpty {
            Text("No liked songs")
                .font(.system(size: 15, weight: .medium))
                .foregroundStyle(MuzakTheme.inkMuted)
                .frame(maxWidth: .infinity)
                .padding(.top, 56)
        } else {
            HStack(spacing: 12) {
                Button {
                    appState.playTracks(appState.likedSongs, shuffle: false)
                } label: {
                    Label("Play", systemImage: "play.fill")
                        .font(.system(size: 14, weight: .semibold))
                        .foregroundStyle(MuzakTheme.canvas)
                        .frame(maxWidth: .infinity)
                        .frame(height: 42)
                        .background(RoundedRectangle(cornerRadius: 12, style: .continuous).fill(MuzakTheme.inkPrimary))
                }
                .buttonStyle(.plain)

                Button {
                    appState.playTracks(appState.likedSongs, shuffle: true)
                } label: {
                    Label("Shuffle", systemImage: "shuffle")
                        .font(.system(size: 14, weight: .semibold))
                        .foregroundStyle(MuzakTheme.inkPrimary)
                        .frame(maxWidth: .infinity)
                        .frame(height: 42)
                        .background(
                            RoundedRectangle(cornerRadius: 12, style: .continuous)
                                .fill(MuzakTheme.surface)
                                .overlay(
                                    RoundedRectangle(cornerRadius: 12, style: .continuous)
                                        .strokeBorder(MuzakTheme.hairline, lineWidth: 1)
                                )
                        )
                }
                .buttonStyle(.plain)
            }
            .padding(.horizontal, MuzakTheme.horizontalPadding)

            let activeTrack = appState.currentTrack
            LazyVStack(spacing: 4) {
                ForEach(appState.likedSongs) { track in
                    TrackRowView(
                        track: track,
                        isActive: activeTrack?.isSameTrack(as: track) == true,
                        isLiked: appState.isTrackLiked(track),
                        appState: appState,
                        showDuration: true,
                        showMoreButton: true,
                        viewportScope: .library
                    ) {
                        appState.playTrack(track, in: appState.likedSongs)
                    }
                }
            }
            .padding(.horizontal, MuzakTheme.horizontalPadding - 6)
        }
    }

    @ViewBuilder
    private var playlistsSection: some View {
        if appState.playlists.isEmpty {
            Text("No playlists")
                .font(.system(size: 15, weight: .medium))
                .foregroundStyle(MuzakTheme.inkMuted)
                .frame(maxWidth: .infinity)
                .padding(.top, 56)
        } else {
            LazyVStack(spacing: 6) {
                ForEach(appState.playlists) { playlist in
                    Button {
                        appState.openCollection(playlist.route)
                    } label: {
                        HStack(spacing: 12) {
                            ArtworkView(
                                urlString: playlist.thumbnailUrl,
                                titleSeed: playlist.title,
                                size: 52,
                                cornerRadius: 10
                            )

                            VStack(alignment: .leading, spacing: 3) {
                                Text(playlist.title)
                                    .font(.system(size: 15.5, weight: .semibold))
                                    .foregroundStyle(MuzakTheme.inkPrimary)
                                    .lineLimit(1)

                                Text(playlist.subtitle)
                                    .font(.system(size: 13))
                                    .foregroundStyle(MuzakTheme.inkMuted)
                                    .lineLimit(1)
                            }

                            Spacer()

                            Image(systemName: "chevron.right")
                                .font(.system(size: 12, weight: .semibold))
                                .foregroundStyle(MuzakTheme.inkSubtle)
                        }
                        .padding(.horizontal, MuzakTheme.horizontalPadding)
                        .padding(.vertical, 6)
                        .contentShape(Rectangle())
                    }
                    .buttonStyle(.plain)
                    .contextMenu {
                        Button {
                            appState.copyShareLink(browse: playlist)
                        } label: {
                            Label("Copy Link", systemImage: "link")
                        }
                    }
                }
            }
        }
    }

    @ViewBuilder
    private var albumsSection: some View {
        if appState.libraryAlbums.isEmpty {
            Text("No albums")
                .font(.system(size: 15, weight: .medium))
                .foregroundStyle(MuzakTheme.inkMuted)
                .frame(maxWidth: .infinity)
                .padding(.top, 56)
        } else {
            let columns = [
                GridItem(.flexible(), spacing: 14),
                GridItem(.flexible(), spacing: 14),
            ]
            LazyVGrid(columns: columns, spacing: 18) {
                ForEach(appState.libraryAlbums) { album in
                    Button {
                        appState.openCollection(album.route)
                    } label: {
                        VStack(alignment: .leading, spacing: 8) {
                            ArtworkView(
                                urlString: album.thumbnailUrl,
                                titleSeed: album.title,
                                size: nil,
                                cornerRadius: 12
                            )

                            VStack(alignment: .leading, spacing: 2) {
                                Text(album.title)
                                    .font(.system(size: 14, weight: .semibold))
                                    .foregroundStyle(MuzakTheme.inkPrimary)
                                    .lineLimit(1)

                                Text(album.subtitle.isEmpty ? (album.artistName ?? "Album") : album.subtitle)
                                    .font(.system(size: 12))
                                    .foregroundStyle(MuzakTheme.inkMuted)
                                    .lineLimit(1)
                            }
                        }
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .contentShape(Rectangle())
                    }
                    .buttonStyle(.plain)
                    .contextMenu {
                        Button {
                            appState.copyShareLink(browse: album)
                        } label: {
                            Label("Copy Link", systemImage: "link")
                        }
                    }
                }
            }
            .padding(.horizontal, MuzakTheme.horizontalPadding)
        }
    }

    @ViewBuilder
    private var artistsSection: some View {
        if appState.libraryArtists.isEmpty {
            Text("No artists")
                .font(.system(size: 15, weight: .medium))
                .foregroundStyle(MuzakTheme.inkMuted)
                .frame(maxWidth: .infinity)
                .padding(.top, 56)
        } else {
            LazyVStack(spacing: 6) {
                ForEach(appState.libraryArtists) { artist in
                    Button {
                        appState.openCollection(artist.route)
                    } label: {
                        HStack(spacing: 12) {
                            ArtworkView(
                                urlString: artist.thumbnailUrl,
                                titleSeed: artist.title,
                                size: 52,
                                cornerRadius: 26,
                                isCircular: true
                            )

                            VStack(alignment: .leading, spacing: 3) {
                                Text(artist.title)
                                    .font(.system(size: 15.5, weight: .semibold))
                                    .foregroundStyle(MuzakTheme.inkPrimary)
                                    .lineLimit(1)

                                Text(artist.subtitle.isEmpty ? "Artist" : artist.subtitle)
                                    .font(.system(size: 13))
                                    .foregroundStyle(MuzakTheme.inkMuted)
                                    .lineLimit(1)
                            }

                            Spacer()

                            Image(systemName: "chevron.right")
                                .font(.system(size: 12, weight: .semibold))
                                .foregroundStyle(MuzakTheme.inkSubtle)
                        }
                        .padding(.horizontal, MuzakTheme.horizontalPadding)
                        .padding(.vertical, 6)
                        .contentShape(Rectangle())
                    }
                    .buttonStyle(.plain)
                    .contextMenu {
                        Button {
                            appState.copyShareLink(browse: artist)
                        } label: {
                            Label("Copy Link", systemImage: "link")
                        }
                    }
                }
            }
        }
    }

    @ViewBuilder
    private var historySection: some View {
        if appState.historySections.isEmpty {
            Text("No history")
                .font(.system(size: 15, weight: .medium))
                .foregroundStyle(MuzakTheme.inkMuted)
                .frame(maxWidth: .infinity)
                .padding(.top, 56)
        } else {
            let activeTrack = appState.currentTrack
            LazyVStack(alignment: .leading, spacing: 20) {
                ForEach(appState.historySections) { section in
                    VStack(alignment: .leading, spacing: 8) {
                        Text(section.title)
                            .font(.system(size: 16, weight: .bold))
                            .foregroundStyle(MuzakTheme.inkPrimary)
                            .padding(.horizontal, MuzakTheme.horizontalPadding)

                        LazyVStack(spacing: 4) {
                            ForEach(section.tracks) { track in
                                TrackRowView(
                                    track: track,
                                    isActive: activeTrack?.isSameTrack(as: track) == true,
                                    isLiked: appState.isTrackLiked(track),
                                    appState: appState,
                                    showDuration: true,
                                    showMoreButton: true,
                                    viewportScope: .library
                                ) {
                                    appState.playTrack(track, in: section.tracks)
                                }
                            }
                        }
                        .padding(.horizontal, MuzakTheme.horizontalPadding - 6)
                    }
                }
            }
        }
    }
}
