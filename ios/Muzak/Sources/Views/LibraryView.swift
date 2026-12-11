import SwiftUI

private enum LibrarySegment: String, CaseIterable, Identifiable {
    case playlists = "Playlists"
    case albums = "Albums"
    case artists = "Artists"
    case history = "History"

    var id: String { rawValue }
}

struct LibraryView: View {
    @EnvironmentObject private var appState: AppState
    @ScaledMetric(relativeTo: .body) private var rowArtworkSize: CGFloat = 52
    @State private var segment: LibrarySegment = .playlists

    var body: some View {
        ScrollView(.vertical, showsIndicators: false) {
            VStack(alignment: .leading, spacing: 18) {
                likedSongsEntry
                segmentBar

                if isLoadingCurrentSegment {
                    ProgressView()
                        .tint(MuzakTheme.inkMuted)
                        .frame(maxWidth: .infinity)
                        .padding(.top, 64)
                } else {
                    switch segment {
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
            .padding(.top, 4)
            .padding(.bottom, MuzakTheme.scrollBottomPadding)
        }
        .background(MuzakTheme.canvas.ignoresSafeArea())
        .refreshable {
            await appState.loadLibrary()
        }
        .navigationTitle("Library")
        .toolbarTitleDisplayMode(.inlineLarge)
        .toolbar {
            ToolbarItem(placement: .topBarTrailing) {
                Button {
                    appState.createPlaylistSeedTrack = nil
                    appState.showCreatePlaylist = true
                } label: {
                    Image(systemName: "plus")
                        .foregroundStyle(MuzakTheme.inkPrimary)
                }
                .accessibilityLabel("New Playlist")
            }
            if #available(iOS 26.0, *) {
                ToolbarSpacer(.fixed, placement: .topBarTrailing)
            }
            ToolbarItem(placement: .topBarTrailing) {
                AccountToolbarButton()
            }
        }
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

    private var likedSongsEntry: some View {
        let artSize = min(rowArtworkSize, 68)
        return NavigationLink(value: LikedSongsRoute()) {
            HStack(spacing: 12) {
                LikedSongsTile(size: artSize, cornerRadius: 10)

                VStack(alignment: .leading, spacing: 3) {
                    Text("Liked Songs")
                        .font(.subheadline.weight(.semibold))
                        .foregroundStyle(MuzakTheme.inkPrimary)
                        .lineLimit(1)

                    Text("\(appState.likedSongs.count) \(appState.likedSongs.count == 1 ? "song" : "songs")")
                        .font(.footnote)
                        .monospacedDigit()
                        .foregroundStyle(MuzakTheme.inkMuted)
                        .lineLimit(1)
                }

                Spacer()

                Image(systemName: "chevron.right")
                    .font(.caption.weight(.semibold))
                    .foregroundStyle(MuzakTheme.inkSubtle)
            }
            .padding(.horizontal, MuzakTheme.horizontalPadding)
            .padding(.vertical, 6)
            .contentShape(Rectangle())
        }
        .buttonStyle(MuzakPressableStyle())
    }

    private var segmentBar: some View {
        ScrollView(.horizontal, showsIndicators: false) {
            HStack(spacing: 8) {
                ForEach(LibrarySegment.allCases) { item in
                    let isSelected = segment == item
                    Button {
                        segment = item
                    } label: {
                        MuzakChip(title: item.rawValue, isSelected: isSelected)
                    }
                    .buttonStyle(.plain)
                    .accessibilityAddTraits(isSelected ? .isSelected : [])
                }
            }
            .padding(.horizontal, MuzakTheme.horizontalPadding)
        }
    }

    @ViewBuilder
    private var playlistsSection: some View {
        let artSize = min(rowArtworkSize, 68)
        if appState.playlists.isEmpty {
            Text("No playlists")
                .font(.subheadline.weight(.medium))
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
                                size: artSize,
                                cornerRadius: 10
                            )

                            VStack(alignment: .leading, spacing: 3) {
                                Text(playlist.title)
                                    .font(.subheadline.weight(.semibold))
                                    .foregroundStyle(MuzakTheme.inkPrimary)
                                    .lineLimit(1)

                                Text(playlist.subtitle)
                                    .font(.footnote)
                                    .foregroundStyle(MuzakTheme.inkMuted)
                                    .lineLimit(1)
                            }

                            Spacer()

                            Image(systemName: "chevron.right")
                                .font(.caption.weight(.semibold))
                                .foregroundStyle(MuzakTheme.inkSubtle)
                        }
                        .padding(.horizontal, MuzakTheme.horizontalPadding)
                        .padding(.vertical, 6)
                        .contentShape(Rectangle())
                    }
                    .buttonStyle(MuzakPressableStyle())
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
                .font(.subheadline.weight(.medium))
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
                                    .font(.subheadline.weight(.semibold))
                                    .foregroundStyle(MuzakTheme.inkPrimary)
                                    .lineLimit(1)

                                Text(album.subtitle.isEmpty ? (album.artistName ?? "Album") : album.subtitle)
                                    .font(.caption)
                                    .foregroundStyle(MuzakTheme.inkMuted)
                                    .lineLimit(1)
                            }
                        }
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .contentShape(Rectangle())
                    }
                    .buttonStyle(MuzakPressableStyle())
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
        let artSize = min(rowArtworkSize, 68)
        if appState.libraryArtists.isEmpty {
            Text("No artists")
                .font(.subheadline.weight(.medium))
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
                                size: artSize,
                                cornerRadius: artSize / 2,
                                isCircular: true
                            )

                            VStack(alignment: .leading, spacing: 3) {
                                Text(artist.title)
                                    .font(.subheadline.weight(.semibold))
                                    .foregroundStyle(MuzakTheme.inkPrimary)
                                    .lineLimit(1)

                                Text(artist.subtitle.isEmpty ? "Artist" : artist.subtitle)
                                    .font(.footnote)
                                    .foregroundStyle(MuzakTheme.inkMuted)
                                    .lineLimit(1)
                            }

                            Spacer()

                            Image(systemName: "chevron.right")
                                .font(.caption.weight(.semibold))
                                .foregroundStyle(MuzakTheme.inkSubtle)
                        }
                        .padding(.horizontal, MuzakTheme.horizontalPadding)
                        .padding(.vertical, 6)
                        .contentShape(Rectangle())
                    }
                    .buttonStyle(MuzakPressableStyle())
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
                .font(.subheadline.weight(.medium))
                .foregroundStyle(MuzakTheme.inkMuted)
                .frame(maxWidth: .infinity)
                .padding(.top, 56)
        } else {
            let activeTrack = appState.currentTrack
            LazyVStack(alignment: .leading, spacing: 20) {
                ForEach(appState.historySections) { section in
                    VStack(alignment: .leading, spacing: 6) {
                        MuzakSectionHeader(title: section.title)

                        LazyVStack(spacing: 2) {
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
                                    appState.playTrack(track, in: section.tracks, contextName: section.title)
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}
