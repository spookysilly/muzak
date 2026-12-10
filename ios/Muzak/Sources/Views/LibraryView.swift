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
    @ScaledMetric(relativeTo: .body) private var rowArtworkSize: CGFloat = 52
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
            .padding(.bottom, MuzakTheme.scrollBottomPadding)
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
        HStack(spacing: 4) {
            Text("Library")
                .font(.largeTitle.weight(.bold))
                .foregroundStyle(MuzakTheme.inkPrimary)

            Spacer()

            Button {
                appState.createPlaylistSeedTrack = nil
                appState.showCreatePlaylist = true
            } label: {
                Image(systemName: "plus")
                    .font(.body.weight(.semibold))
                    .foregroundStyle(MuzakTheme.inkPrimary)
                    .frame(width: 34, height: 34)
                    .background(
                        Circle()
                            .fill(MuzakTheme.surfaceElevated)
                            .overlay(Circle().strokeBorder(MuzakTheme.hairline, lineWidth: 1))
                    )
                    .frame(width: 44, height: 44)
                    .contentShape(Rectangle())
            }
            .buttonStyle(MuzakPressableStyle())
            .accessibilityLabel("New Playlist")

            Button {
                appState.showAccounts = true
            } label: {
                ZStack(alignment: .bottomTrailing) {
                    Group {
                        if let initial = appState.authStatus.avatarInitial {
                            Text(initial)
                                .font(.subheadline.weight(.semibold))
                        } else {
                            Image(systemName: "person.fill")
                                .font(.subheadline.weight(.semibold))
                        }
                    }
                    .foregroundStyle(MuzakTheme.inkPrimary)
                    .frame(width: 34, height: 34)
                    .background(
                        Circle()
                            .fill(MuzakTheme.surfaceElevated)
                            .overlay(Circle().strokeBorder(MuzakTheme.hairline, lineWidth: 1))
                    )

                    if appState.authStatus.isAnyAuthenticated {
                        Circle()
                            .fill(MuzakTheme.connectedGreen)
                            .frame(width: 9, height: 9)
                            .overlay(
                                Circle()
                                    .stroke(MuzakTheme.canvas, lineWidth: 2)
                            )
                            .offset(x: 1, y: 1)
                    }
                }
                .frame(width: 44, height: 44)
                .contentShape(Rectangle())
            }
            .buttonStyle(MuzakPressableStyle())
            .accessibilityLabel("Accounts")
        }
        .padding(.leading, MuzakTheme.horizontalPadding)
        .padding(.trailing, MuzakTheme.horizontalPadding - 5)
    }

    private var segmentBar: some View {
        ScrollView(.horizontal, showsIndicators: false) {
            HStack(spacing: 8) {
                ForEach(LibrarySegment.allCases) { item in
                    let isSelected = segment == item
                    Button {
                        segment = item
                    } label: {
                        Text(item.rawValue)
                            .font(.footnote.weight(isSelected ? .semibold : .medium))
                            .foregroundStyle(isSelected ? MuzakTheme.canvas : MuzakTheme.inkMuted)
                            .padding(.horizontal, 14)
                            .padding(.vertical, 7)
                            .frame(minHeight: 32)
                            .background(
                                Capsule(style: .continuous)
                                    .fill(isSelected ? MuzakTheme.inkPrimary : MuzakTheme.surface)
                                    .overlay(
                                        Capsule(style: .continuous)
                                            .strokeBorder(isSelected ? Color.clear : MuzakTheme.hairline, lineWidth: 1)
                                    )
                            )
                    }
                    .buttonStyle(MuzakPressableStyle())
                }
            }
            .padding(.horizontal, MuzakTheme.horizontalPadding)
        }
    }

    @ViewBuilder
    private var likedSongsSection: some View {
        if appState.likedSongs.isEmpty {
            Text("No liked songs")
                .font(.subheadline.weight(.medium))
                .foregroundStyle(MuzakTheme.inkMuted)
                .frame(maxWidth: .infinity)
                .padding(.top, 56)
        } else {
            HStack(spacing: 12) {
                Button {
                    appState.playTracks(appState.likedSongs, shuffle: false, contextName: "Liked Songs")
                } label: {
                    Label("Play", systemImage: "play.fill")
                        .font(.subheadline.weight(.semibold))
                        .foregroundStyle(MuzakTheme.canvas)
                        .frame(maxWidth: .infinity)
                        .frame(minHeight: 44)
                        .background(RoundedRectangle(cornerRadius: 12, style: .continuous).fill(MuzakTheme.inkPrimary))
                }
                .buttonStyle(MuzakPressableStyle())

                Button {
                    appState.playTracks(appState.likedSongs, shuffle: true, contextName: "Liked Songs")
                } label: {
                    Label("Shuffle", systemImage: "shuffle")
                        .font(.subheadline.weight(.semibold))
                        .foregroundStyle(MuzakTheme.inkPrimary)
                        .frame(maxWidth: .infinity)
                        .frame(minHeight: 44)
                        .background(
                            RoundedRectangle(cornerRadius: 12, style: .continuous)
                                .fill(MuzakTheme.surface)
                                .overlay(
                                    RoundedRectangle(cornerRadius: 12, style: .continuous)
                                        .strokeBorder(MuzakTheme.hairline, lineWidth: 1)
                                )
                        )
                }
                .buttonStyle(MuzakPressableStyle())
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
                        appState.playTrack(track, in: appState.likedSongs, contextName: "Liked Songs")
                    }
                }
            }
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
                    VStack(alignment: .leading, spacing: 8) {
                        Text(section.title)
                            .font(.headline)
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
