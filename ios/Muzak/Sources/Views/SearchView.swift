import SwiftUI

struct SearchView: View {
    @EnvironmentObject private var appState: AppState
    @ScaledMetric(relativeTo: .body) private var topResultArtworkSize: CGFloat = 56
    @ScaledMetric(relativeTo: .body) private var browseRowArtworkSize: CGFloat = 48
    @State private var showAllLikedMatches = false

    var body: some View {
        ScrollView(.vertical, showsIndicators: false) {
            VStack(alignment: .leading, spacing: 22) {
                filterChips

                if appState.isSearching && appState.searchResponse.isEmpty {
                    ProgressView()
                        .tint(MuzakTheme.inkMuted)
                        .frame(maxWidth: .infinity)
                        .padding(.top, 64)
                } else if !appState.searchQuery.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
                    resultsBody
                }
            }
            .padding(.top, 4)
            .padding(.bottom, MuzakTheme.scrollBottomPadding)
        }
        .scrollDismissesKeyboard(.interactively)
        .background(MuzakTheme.canvas.ignoresSafeArea())
        .navigationTitle("Search")
        .toolbarTitleDisplayMode(.inlineLarge)
        .searchable(
            text: $appState.searchQuery,
            placement: .navigationBarDrawer(displayMode: .always),
            prompt: "Songs, artists, albums"
        )
        .autocorrectionDisabled()
        .textInputAutocapitalization(.never)
        .onSubmit(of: .search) {
            appState.submitSearch()
        }
        .onChange(of: appState.searchQuery) { _, newValue in
            showAllLikedMatches = false
            if newValue.isEmpty {
                appState.clearSearch()
            } else {
                appState.scheduleSearch()
            }
        }
    }

    private var filterChips: some View {
        ScrollView(.horizontal, showsIndicators: false) {
            HStack(spacing: 8) {
                ForEach(SearchFilter.allCases) { filter in
                    let isSelected = appState.searchFilter == filter
                    Button {
                        appState.searchFilter = filter
                        appState.submitSearch()
                    } label: {
                        MuzakChip(title: filter.label, isSelected: isSelected)
                    }
                    .buttonStyle(.plain)
                    .accessibilityAddTraits(isSelected ? .isSelected : [])
                }
            }
            .padding(.horizontal, MuzakTheme.horizontalPadding)
        }
    }

    @ViewBuilder
    private var resultsBody: some View {
        let res = appState.searchResponse
        let activeTrack = appState.currentTrack

        if let likedMatches = res.likedMatches, !likedMatches.tracks.isEmpty {
            VStack(alignment: .leading, spacing: 6) {
                HStack {
                    HStack(spacing: 7) {
                        Image(systemName: "heart.fill")
                            .font(.footnote.weight(.semibold))
                            .foregroundStyle(MuzakTheme.ember)
                        Text(likedMatches.heading)
                            .font(.headline)
                            .foregroundStyle(MuzakTheme.inkPrimary)
                    }
                    Spacer()
                    if likedMatches.tracks.count > 3 {
                        Button {
                            showAllLikedMatches.toggle()
                        } label: {
                            Text(showAllLikedMatches ? "Show less" : "Show all")
                                .font(.footnote.weight(.medium))
                                .foregroundStyle(MuzakTheme.inkMuted)
                                .padding(.vertical, 4)
                                .contentShape(Rectangle())
                        }
                        .buttonStyle(MuzakPressableStyle())
                    }
                }
                .padding(.horizontal, MuzakTheme.horizontalPadding)

                let visibleLiked = showAllLikedMatches
                    ? likedMatches.tracks
                    : Array(likedMatches.tracks.prefix(3))
                LazyVStack(spacing: 2) {
                    ForEach(visibleLiked) { track in
                        TrackRowView(
                            track: track,
                            isActive: activeTrack?.isSameTrack(as: track) == true,
                            isLiked: appState.isTrackLiked(track),
                            appState: appState,
                            subtitleOverride: track.album ?? track.artist,
                            showDuration: true,
                            showMoreButton: false,
                            viewportScope: .search
                        ) {
                            appState.playTrack(track, in: likedMatches.tracks, contextName: likedMatches.heading)
                        }
                    }
                }
            }
        }

        if let topResult = res.topResult {
            VStack(alignment: .leading, spacing: 10) {
                Text("Top Result")
                    .font(.headline)
                    .foregroundStyle(MuzakTheme.inkPrimary)
                    .padding(.horizontal, MuzakTheme.horizontalPadding)

                topResultCard(topResult)
                    .padding(.horizontal, MuzakTheme.horizontalPadding)
            }
        }

        if !res.songs.isEmpty {
            VStack(alignment: .leading, spacing: 6) {
                Text("Songs")
                    .font(.headline)
                    .foregroundStyle(MuzakTheme.inkPrimary)
                    .padding(.horizontal, MuzakTheme.horizontalPadding)

                LazyVStack(spacing: 2) {
                    ForEach(res.songs) { track in
                        TrackRowView(
                            track: track,
                            isActive: activeTrack?.isSameTrack(as: track) == true,
                            isLiked: appState.isTrackLiked(track),
                            appState: appState,
                            showDuration: true,
                            showMoreButton: false,
                            viewportScope: .search
                        ) {
                            appState.playTrack(track, in: res.songs, contextName: "Search")
                        }
                    }
                }
            }
        }

        if !res.albums.isEmpty {
            browseSection(title: "Albums", items: res.albums)
        }

        if !res.artists.isEmpty {
            browseSection(title: "Artists", items: res.artists)
        }

        if !res.playlists.isEmpty {
            browseSection(title: "Playlists", items: res.playlists)
        }

        if res.isEmpty && !appState.isSearching {
            Text("No results")
                .font(.subheadline.weight(.medium))
                .foregroundStyle(MuzakTheme.inkMuted)
                .frame(maxWidth: .infinity)
                .padding(.top, 56)
        }
    }

    @ViewBuilder
    private func topResultCard(_ item: ShelfItem) -> some View {
        let artSize = min(topResultArtworkSize, 72)
        let playDisc = Image(systemName: "play.fill")
            .font(.footnote.weight(.bold))
            .foregroundStyle(MuzakTheme.inkInverse)
            .frame(width: 40, height: 40)
            .background(Circle().fill(MuzakTheme.inkPrimary))
        switch item {
        case .browse(let summary):
            Button {
                appState.openCollection(summary.route)
            } label: {
                HStack(spacing: 14) {
                    ArtworkView(
                        urlString: summary.thumbnailUrl,
                        titleSeed: summary.title,
                        size: artSize,
                        cornerRadius: 10,
                        isCircular: summary.kind == .artist
                    )

                    VStack(alignment: .leading, spacing: 3) {
                        Text(summary.title)
                            .font(.headline)
                            .foregroundStyle(MuzakTheme.inkPrimary)
                            .lineLimit(1)

                        Text(summary.subtitle)
                            .font(.footnote)
                            .foregroundStyle(MuzakTheme.inkMuted)
                            .lineLimit(1)
                    }

                    Spacer(minLength: 8)

                    Image(systemName: "chevron.right")
                        .font(.footnote.weight(.semibold))
                        .foregroundStyle(MuzakTheme.inkSubtle)
                        .frame(width: 40, height: 40)
                }
                .padding(12)
                .background(
                    RoundedRectangle(cornerRadius: 16, style: .continuous)
                        .fill(MuzakTheme.surface)
                )
            }
            .buttonStyle(MuzakPressableStyle())

        case .track(let track):
            Button {
                appState.playTrack(track, contextName: "Search")
            } label: {
                HStack(spacing: 14) {
                    ArtworkView(
                        urlString: track.thumbnailUrl,
                        titleSeed: track.title,
                        size: artSize,
                        cornerRadius: 10
                    )

                    VStack(alignment: .leading, spacing: 3) {
                        Text(track.title)
                            .font(.headline)
                            .foregroundStyle(MuzakTheme.inkPrimary)
                            .lineLimit(1)

                        Text(track.artistAndAlbum)
                            .font(.footnote)
                            .foregroundStyle(MuzakTheme.inkMuted)
                            .lineLimit(1)
                    }

                    Spacer(minLength: 8)

                    playDisc
                }
                .padding(12)
                .background(
                    RoundedRectangle(cornerRadius: 16, style: .continuous)
                        .fill(MuzakTheme.surface)
                )
            }
            .buttonStyle(MuzakPressableStyle())
            .id(track.id)
            .onAppear {
                appState.viewportTrackAppeared(track, in: .search)
            }
            .onDisappear {
                appState.viewportTrackDisappeared(videoId: track.videoId, in: .search)
            }
        }
    }

    private func browseSection(title: String, items: [BrowseSummary]) -> some View {
        let artSize = min(browseRowArtworkSize, 64)
        return VStack(alignment: .leading, spacing: 10) {
            Text(title)
                .font(.headline)
                .foregroundStyle(MuzakTheme.inkPrimary)
                .padding(.horizontal, MuzakTheme.horizontalPadding)

            LazyVStack(spacing: 6) {
                ForEach(items) { summary in
                    Button {
                        appState.openCollection(summary.route)
                    } label: {
                        HStack(spacing: 12) {
                            ArtworkView(
                                urlString: summary.thumbnailUrl,
                                titleSeed: summary.title,
                                size: artSize,
                                cornerRadius: MuzakTheme.rowArtworkRadius,
                                isCircular: summary.kind == .artist
                            )

                            VStack(alignment: .leading, spacing: 3) {
                                Text(summary.title)
                                    .font(.subheadline.weight(.semibold))
                                    .foregroundStyle(MuzakTheme.inkPrimary)
                                    .lineLimit(1)

                                Text(summary.subtitle)
                                    .font(.footnote)
                                    .foregroundStyle(MuzakTheme.inkMuted)
                                    .lineLimit(1)
                            }

                            Spacer()

                            Image(systemName: "chevron.right")
                                .font(.caption.weight(.semibold))
                                .foregroundStyle(MuzakTheme.inkSubtle)
                        }
                        .padding(.vertical, 6)
                        .padding(.horizontal, MuzakTheme.horizontalPadding)
                        .contentShape(Rectangle())
                    }
                    .buttonStyle(MuzakPressableStyle())
                    .contextMenu {
                        Button {
                            appState.copyShareLink(browse: summary)
                        } label: {
                            Label("Copy Link", systemImage: "link")
                        }
                    }
                }
            }
        }
    }
}
