import SwiftUI

struct CollectionView: View {
    @EnvironmentObject private var appState: AppState
    @Environment(\.dismiss) private var dismiss
    @Environment(\.colorScheme) private var colorScheme
    @ScaledMetric(relativeTo: .body) private var artistHeroSize: CGFloat = 132
    @ScaledMetric(relativeTo: .body) private var collectionHeroSize: CGFloat = 164

    let route: CollectionRoute
    let backLabel: String
    let tab: AppTab

    @State private var detail: CollectionDetail?
    @State private var likedSongs: [Track] = []
    @State private var isLoading = true
    @State private var errorMessage: String?
    @State private var isLoadingMoreTracks = false
    @State private var didExpandAllTracks = false
    @State private var localEditVersion: UInt64 = 0

    private var collectionScopeKey: String {
        "\(tab.rawValue):\(route.id)"
    }

    private var viewportScope: ViewportScope {
        .collection(collectionScopeKey)
    }

    private var allPlayableTracks: [Track] {
        guard let detail else { return likedSongs }
        if detail.kind == .artist && !likedSongs.isEmpty {
            let likedKeys = Set(likedSongs.map(\.trackKey))
            return likedSongs + detail.tracks.filter { !likedKeys.contains($0.trackKey) }
        }
        return detail.tracks
    }

    var body: some View {
        ScrollView(.vertical, showsIndicators: false) {
            VStack(alignment: .leading, spacing: 22) {
                topBar

                if isLoading && detail == nil {
                    ProgressView()
                        .tint(MuzakTheme.accent)
                        .frame(maxWidth: .infinity)
                        .padding(.top, 84)
                } else if let errorMessage, detail == nil {
                    VStack(spacing: 12) {
                        Text(errorMessage)
                            .font(.subheadline)
                            .foregroundStyle(MuzakTheme.inkMuted)
                            .multilineTextAlignment(.center)
                        Button("Retry") {
                            Task { await load() }
                        }
                        .font(.subheadline.weight(.semibold))
                        .foregroundStyle(MuzakTheme.accent)
                        .buttonStyle(MuzakPressableStyle())
                    }
                    .frame(maxWidth: .infinity)
                    .padding(.top, 72)
                } else if let detail {
                    heroHeader(detail)

                    if !likedSongs.isEmpty {
                        likedSection(likedSongs)
                    }

                    if !detail.tracks.isEmpty {
                        tracksSection(detail)
                    }

                    if !detail.albums.isEmpty {
                        albumsGridSection(detail.albums)
                    }
                }
            }
            .padding(.top, 8)
            .padding(.bottom, MuzakTheme.scrollBottomPadding)
        }
        .background(MuzakTheme.canvas.ignoresSafeArea())
        .navigationBarBackButtonHidden(true)
        .toolbar(.hidden, for: .navigationBar)
        .onAppear {
            appState.collectionDidAppear(scopeKey: collectionScopeKey, in: tab)
            if !allPlayableTracks.isEmpty {
                appState.setViewportContextTracks(allPlayableTracks, for: viewportScope)
            }
        }
        .onDisappear {
            appState.collectionDidDisappear(scopeKey: collectionScopeKey, in: tab)
        }
        .task(id: route.id) {
            await load()
        }
    }

    private var topBar: some View {
        HStack {
            Button {
                dismiss()
            } label: {
                HStack(spacing: 5) {
                    Image(systemName: "chevron.left")
                        .font(.footnote.weight(.semibold))
                    Text(backLabel)
                        .font(.subheadline.weight(.medium))
                }
                .foregroundStyle(MuzakTheme.inkPrimary)
                .padding(.horizontal, 13)
                .frame(minHeight: 34)
                .background(
                    Capsule(style: .continuous)
                        .fill(MuzakTheme.surface)
                        .overlay(Capsule().strokeBorder(MuzakTheme.hairline, lineWidth: 1))
                )
            }
            .buttonStyle(MuzakPressableStyle())

            Spacer()

            Menu {
                if !allPlayableTracks.isEmpty {
                    Button {
                        appState.playTracks(allPlayableTracks, shuffle: false, contextName: detail?.title)
                    } label: {
                        Label("Play", systemImage: "play.fill")
                    }
                    Button {
                        appState.playTracks(allPlayableTracks, shuffle: true, contextName: detail?.title)
                    } label: {
                        Label("Shuffle", systemImage: "shuffle")
                    }
                    Divider()
                }
                if let detail {
                    Button {
                        let summary = BrowseSummary(
                            provider: detail.provider,
                            browseId: detail.browseId,
                            title: detail.title,
                            subtitle: detail.subtitle,
                            kind: detail.kind,
                            thumbnailUrl: detail.thumbnailUrl
                        )
                        appState.copyShareLink(browse: summary)
                    } label: {
                        Label("Copy Link", systemImage: "link")
                    }
                }
            } label: {
                Image(systemName: "ellipsis")
                    .font(.subheadline.weight(.semibold))
                    .foregroundStyle(MuzakTheme.inkPrimary)
                    .frame(width: 34, height: 34)
                    .background(
                        Circle()
                            .fill(MuzakTheme.surface)
                            .overlay(Circle().strokeBorder(MuzakTheme.hairline, lineWidth: 1))
                    )
                    .frame(width: 44, height: 44)
                    .contentShape(Rectangle())
            }
            .accessibilityLabel("More options")
        }
        .padding(.leading, MuzakTheme.horizontalPadding)
        .padding(.trailing, MuzakTheme.horizontalPadding - 5)
    }

    private func heroHeader(_ detail: CollectionDetail) -> some View {
        let resolvedHeroSize = detail.kind == .artist
            ? min(artistHeroSize, 176)
            : min(collectionHeroSize, 212)

        return VStack(spacing: 14) {
            ArtworkView(
                urlString: detail.thumbnailUrl ?? route.thumbnailUrlHint,
                titleSeed: detail.title,
                size: resolvedHeroSize,
                cornerRadius: 16,
                isCircular: detail.kind == .artist
            )
            .shadow(
                color: Color.black.opacity(colorScheme == .dark ? 0.45 : 0.14),
                radius: 22,
                y: 10
            )

            VStack(spacing: 4) {
                Text(detail.title)
                    .font(.title2.weight(.bold))
                    .foregroundStyle(MuzakTheme.inkPrimary)
                    .multilineTextAlignment(.center)

                if detail.kind != .artist,
                   let artistName = detail.artistName,
                   let artistBrowseId = detail.artistBrowseId,
                   !artistName.isEmpty {
                    Button {
                        appState.openCollection(
                            CollectionRoute(
                                browseId: artistBrowseId,
                                provider: detail.provider,
                                kind: .artist,
                                titleHint: artistName,
                                thumbnailUrlHint: detail.thumbnailUrl
                            )
                        )
                    } label: {
                        Text(artistName)
                            .font(.subheadline.weight(.semibold))
                            .foregroundStyle(MuzakTheme.accent)
                    }
                    .buttonStyle(MuzakPressableStyle())
                }

                if !detail.subtitle.isEmpty {
                    Text(detail.subtitle)
                        .font(.footnote)
                        .foregroundStyle(MuzakTheme.inkMuted)
                        .multilineTextAlignment(.center)
                }
            }

            HStack(spacing: 12) {
                Button {
                    appState.playTracks(allPlayableTracks, shuffle: false, contextName: detail.title)
                } label: {
                    Label("Play", systemImage: "play.fill")
                        .font(.subheadline.weight(.semibold))
                        .foregroundStyle(MuzakTheme.canvas)
                        .frame(maxWidth: .infinity)
                        .frame(minHeight: 44)
                        .background(
                            RoundedRectangle(cornerRadius: 12, style: .continuous)
                                .fill(MuzakTheme.inkPrimary)
                        )
                }
                .buttonStyle(MuzakPressableStyle())
                .disabled(allPlayableTracks.isEmpty)

                Button {
                    appState.playTracks(allPlayableTracks, shuffle: true, contextName: detail.title)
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
                .disabled(allPlayableTracks.isEmpty)
            }
            .padding(.top, 4)
        }
        .frame(maxWidth: .infinity)
        .padding(.horizontal, MuzakTheme.horizontalPadding)
    }

    private func likedSection(_ tracks: [Track]) -> some View {
        VStack(alignment: .leading, spacing: 8) {
            HStack {
                HStack(spacing: 7) {
                    Image(systemName: "heart.fill")
                        .font(.footnote.weight(.semibold))
                        .foregroundStyle(MuzakTheme.ember)
                    Text("Liked Songs")
                        .font(.headline)
                        .foregroundStyle(MuzakTheme.inkPrimary)
                }
                Spacer()
                Text("\(tracks.count) \(tracks.count == 1 ? "song" : "songs")")
                    .font(.footnote.weight(.medium))
                    .foregroundStyle(MuzakTheme.inkMuted)
            }
            .padding(.horizontal, MuzakTheme.horizontalPadding)

            let activeTrack = appState.currentTrack
            let visibleLiked = Array(tracks.prefix(didExpandAllTracks ? tracks.count : 2))
            LazyVStack(spacing: 4) {
                ForEach(visibleLiked) { track in
                    TrackRowView(
                        track: track,
                        isActive: activeTrack?.isSameTrack(as: track) == true,
                        isLiked: appState.isTrackLiked(track),
                        appState: appState,
                        subtitleOverride: track.album ?? track.artist,
                        showDuration: true,
                        showMoreButton: false,
                        viewportScope: viewportScope
                    ) {
                        appState.playTrack(track, in: tracks, contextName: "Liked Songs")
                    }
                }
            }
        }
    }

    private func tracksSection(_ detail: CollectionDetail) -> some View {
        let canLoadMore = detail.kind == .artist
            && (detail.tracks.count > 4 || detail.moreTracksBrowseId != nil || likedSongs.count > 2)
            && !didExpandAllTracks
        let displayedTracks = (detail.kind == .artist && !didExpandAllTracks)
            ? Array(detail.tracks.prefix(4))
            : detail.tracks

        return VStack(alignment: .leading, spacing: 8) {
            if detail.kind == .artist {
                HStack {
                    Text("Top Songs")
                        .font(.headline)
                        .foregroundStyle(MuzakTheme.inkPrimary)
                    Spacer()
                    if isLoadingMoreTracks {
                        ProgressView()
                            .tint(MuzakTheme.accent)
                            .scaleEffect(0.75)
                    } else if canLoadMore {
                        Button {
                            Task { await loadMoreArtistTracks(detail) }
                        } label: {
                            Text("Show all")
                                .font(.footnote.weight(.medium))
                                .foregroundStyle(MuzakTheme.inkMuted)
                                .padding(.vertical, 4)
                                .contentShape(Rectangle())
                        }
                        .buttonStyle(MuzakPressableStyle())
                    }
                }
                .padding(.horizontal, MuzakTheme.horizontalPadding)
            }

            let activeTrack = appState.currentTrack
            LazyVStack(spacing: 4) {
                ForEach(Array(displayedTracks.enumerated()), id: \.element.id) { index, track in
                    TrackRowView(
                        track: track,
                        isActive: activeTrack?.isSameTrack(as: track) == true,
                        isLiked: appState.isTrackLiked(track),
                        appState: appState,
                        subtitleOverride: detail.kind == .artist ? (track.album ?? track.artist) : track.artist,
                        trackNumber: index + 1,
                        showDuration: true,
                        showMoreButton: detail.kind != .artist,
                        playlistIdForRemoval: detail.kind == .playlist ? detail.browseId : nil,
                        onRemoveFromPlaylist: {
                            localEditVersion &+= 1
                            self.detail?.tracks.removeAll { $0.id == track.id }
                            appState.setViewportContextTracks(allPlayableTracks, for: viewportScope)
                        },
                        viewportScope: viewportScope
                    ) {
                        appState.playTrack(track, in: detail.tracks, contextName: detail.title)
                    }
                }
            }
        }
    }

    private func albumsGridSection(_ albums: [BrowseSummary]) -> some View {
        let columns = [
            GridItem(.flexible(), spacing: 14),
            GridItem(.flexible(), spacing: 14),
        ]

        return VStack(alignment: .leading, spacing: 12) {
            Text("Albums & Singles")
                .font(.headline)
                .foregroundStyle(MuzakTheme.inkPrimary)
                .padding(.horizontal, MuzakTheme.horizontalPadding)

            LazyVGrid(columns: columns, spacing: 16) {
                ForEach(albums) { album in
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
                                Text(album.subtitle)
                                    .font(.caption)
                                    .foregroundStyle(MuzakTheme.inkMuted)
                                    .lineLimit(1)
                            }
                        }
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .contentShape(Rectangle())
                    }
                    .buttonStyle(MuzakPressableStyle())
                }
            }
            .padding(.horizontal, MuzakTheme.horizontalPadding)
        }
    }

    private func load() async {
        if let cached = appState.cachedCollection(for: route) {
            detail = cached.response.detail
            likedSongs = cached.response.likedSongs
            isLoading = false
            errorMessage = nil
            appState.setViewportContextTracks(allPlayableTracks, for: viewportScope)

            guard cached.needsBackgroundRefresh else { return }

            let editVersionAtStart = localEditVersion
            if let fresh = try? await appState.loadCollection(route, forceRefresh: true) {
                guard !Task.isCancelled, editVersionAtStart == localEditVersion else { return }
                var updatedDetail = fresh.detail
                if didExpandAllTracks,
                   let existingTracks = detail?.tracks,
                   updatedDetail.tracks.count < existingTracks.count {
                    updatedDetail.tracks = existingTracks
                }
                detail = updatedDetail
                likedSongs = fresh.likedSongs
                appState.setViewportContextTracks(allPlayableTracks, for: viewportScope)
            }
            return
        }

        isLoading = true
        errorMessage = nil
        do {
            let response = try await appState.loadCollection(route, forceRefresh: false)
            guard !Task.isCancelled else { return }
            detail = response.detail
            likedSongs = response.likedSongs
            appState.setViewportContextTracks(allPlayableTracks, for: viewportScope)
        } catch {
            guard !Task.isCancelled else { return }
            errorMessage = error.localizedDescription
        }
        isLoading = false
    }

    private func loadMoreArtistTracks(_ current: CollectionDetail) async {
        guard let moreId = current.moreTracksBrowseId else {
            didExpandAllTracks = true
            return
        }
        isLoadingMoreTracks = true
        do {
            let more = try await appState.loadMoreArtistTracks(browseId: moreId, provider: current.provider)
            if !more.isEmpty {
                detail?.tracks = more
                appState.setViewportContextTracks(allPlayableTracks, for: viewportScope)
            }
            didExpandAllTracks = true
        } catch {
            appState.showToast(error.localizedDescription)
        }
        isLoadingMoreTracks = false
    }
}
