import SwiftUI

struct HomeView: View {
    @EnvironmentObject private var appState: AppState
    @State private var expandedShelves: Set<String> = []

    var body: some View {
        ScrollView(.vertical, showsIndicators: false) {
            LazyVStack(alignment: .leading, spacing: 24) {
                headerRow

                if appState.isLoadingHome && appState.homeShelves.isEmpty {
                    ProgressView()
                        .tint(MuzakTheme.accent)
                        .frame(maxWidth: .infinity)
                        .padding(.top, 72)
                } else if appState.homeShelves.isEmpty {
                    emptyState
                } else {
                    ForEach(appState.homeShelves) { shelf in
                        shelfSection(shelf)
                    }
                }
            }
            .padding(.top, 10)
            .padding(.bottom, MuzakTheme.bottomChromeInset)
        }
        .background(MuzakTheme.canvas.ignoresSafeArea())
        .refreshable {
            await appState.loadHome()
        }
        .toolbar(.hidden, for: .navigationBar)
    }

    private var headerRow: some View {
        HStack(spacing: 10) {
            Image("MuzakEmblem")
                .resizable()
                .aspectRatio(contentMode: .fill)
                .frame(width: 28, height: 28)
                .clipShape(RoundedRectangle(cornerRadius: 7, style: .continuous))

            Text("Listen Now")
                .font(.system(size: 27, weight: .bold))
                .foregroundStyle(MuzakTheme.inkPrimary)

            Spacer(minLength: 8)

            if appState.authStatus.ytm.authenticated && appState.authStatus.spotify.authenticated {
                Menu {
                    ForEach(MusicProvider.allCases) { provider in
                        Button {
                            Task { await appState.switchProvider(provider) }
                        } label: {
                            HStack {
                                Text(provider.label)
                                if appState.activeProvider == provider {
                                    Image(systemName: "checkmark")
                                }
                            }
                        }
                    }
                } label: {
                    HStack(spacing: 4) {
                        Text(appState.activeProvider.shortLabel)
                            .font(.system(size: 12, weight: .semibold))
                        Image(systemName: "chevron.down")
                            .font(.system(size: 9, weight: .bold))
                    }
                    .foregroundStyle(MuzakTheme.inkPrimary)
                    .padding(.horizontal, 10)
                    .frame(height: 30)
                    .background(
                        Capsule(style: .continuous)
                            .fill(MuzakTheme.surfaceElevated)
                            .overlay(Capsule().strokeBorder(MuzakTheme.hairline, lineWidth: 1))
                    )
                }
            }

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

    @ViewBuilder
    private func shelfSection(_ shelf: HomeShelf) -> some View {
        let isExpanded = expandedShelves.contains(shelf.id)

        VStack(alignment: .leading, spacing: 10) {
            HStack(alignment: .firstTextBaseline) {
                Text(shelf.title)
                    .font(.system(size: 18, weight: .bold))
                    .foregroundStyle(MuzakTheme.inkPrimary)

                Spacer()

                if shelf.items.count > 4 || shelf.layout == .cardGrid {
                    Button {
                        withAnimation(.snappy(duration: 0.25)) {
                            if isExpanded {
                                expandedShelves.remove(shelf.id)
                            } else {
                                expandedShelves.insert(shelf.id)
                            }
                        }
                    } label: {
                        Text(isExpanded ? "Show less" : "Show all")
                            .font(.system(size: 13, weight: .medium))
                            .foregroundStyle(MuzakTheme.inkMuted)
                    }
                    .buttonStyle(.plain)
                }
            }
            .padding(.horizontal, MuzakTheme.horizontalPadding)

            switch shelf.layout {
            case .trackList:
                let tracks: [Track] = shelf.items.compactMap {
                    if case .track(let t) = $0 { return t }
                    return nil
                }
                let activeTrack = appState.currentTrack
                let visibleTracks = isExpanded ? tracks : Array(tracks.prefix(4))
                LazyVStack(spacing: 4) {
                    ForEach(visibleTracks) { track in
                        TrackRowView(
                            track: track,
                            isActive: activeTrack?.isSameTrack(as: track) == true,
                            isLiked: appState.isTrackLiked(track),
                            appState: appState,
                            showDuration: false,
                            showMoreButton: true,
                            viewportScope: .home
                        ) {
                            appState.playTrack(track, in: tracks)
                        }
                    }
                }
                .padding(.horizontal, MuzakTheme.horizontalPadding - 6)

            case .cardGrid:
                if isExpanded {
                    let columns = [
                        GridItem(.flexible(), spacing: 14),
                        GridItem(.flexible(), spacing: 14),
                    ]
                    LazyVGrid(columns: columns, spacing: 16) {
                        ForEach(shelf.items) { item in
                            shelfCard(item, cardSize: nil)
                        }
                    }
                    .padding(.horizontal, MuzakTheme.horizontalPadding)
                } else {
                    ScrollView(.horizontal, showsIndicators: false) {
                        LazyHStack(alignment: .top, spacing: 14) {
                            ForEach(shelf.items) { item in
                                shelfCard(item, cardSize: 148)
                            }
                        }
                        .scrollTargetLayout()
                        .padding(.horizontal, MuzakTheme.horizontalPadding)
                    }
                    .scrollTargetBehavior(.viewAligned)
                }
            }
        }
    }

    @ViewBuilder
    private func shelfCard(_ item: ShelfItem, cardSize: CGFloat?) -> some View {
        switch item {
        case .browse(let summary):
            Button {
                appState.openCollection(summary.route)
            } label: {
                VStack(alignment: .leading, spacing: 8) {
                    ArtworkView(
                        urlString: summary.thumbnailUrl,
                        titleSeed: summary.title,
                        size: cardSize,
                        cornerRadius: 14,
                        isCircular: summary.kind == .artist
                    )

                    VStack(alignment: summary.kind == .artist ? .center : .leading, spacing: 2) {
                        Text(summary.title)
                            .font(.system(size: 14, weight: .semibold))
                            .foregroundStyle(MuzakTheme.inkPrimary)
                            .lineLimit(1)

                        Text(summary.subtitle)
                            .font(.system(size: 12, weight: .regular))
                            .foregroundStyle(MuzakTheme.inkMuted)
                            .lineLimit(1)
                    }
                    .frame(
                        maxWidth: cardSize == nil ? .infinity : nil,
                        alignment: summary.kind == .artist ? .center : .leading
                    )
                    .frame(width: cardSize, alignment: summary.kind == .artist ? .center : .leading)
                }
                .frame(maxWidth: cardSize == nil ? .infinity : nil, alignment: .leading)
            }
            .buttonStyle(.plain)
            .contextMenu {
                Button {
                    appState.copyShareLink(browse: summary)
                } label: {
                    Label("Copy Link", systemImage: "link")
                }
            }

        case .track(let track):
            Button {
                appState.playTrack(track)
            } label: {
                VStack(alignment: .leading, spacing: 8) {
                    ArtworkView(
                        urlString: track.thumbnailUrl,
                        titleSeed: track.title,
                        size: cardSize,
                        cornerRadius: 14
                    )

                    VStack(alignment: .leading, spacing: 2) {
                        Text(track.title)
                            .font(.system(size: 14, weight: .semibold))
                            .foregroundStyle(MuzakTheme.inkPrimary)
                            .lineLimit(1)

                        Text(track.artist)
                            .font(.system(size: 12, weight: .regular))
                            .foregroundStyle(MuzakTheme.inkMuted)
                            .lineLimit(1)
                    }
                    .frame(maxWidth: cardSize == nil ? .infinity : nil, alignment: .leading)
                    .frame(width: cardSize, alignment: .leading)
                }
                .frame(maxWidth: cardSize == nil ? .infinity : nil, alignment: .leading)
            }
            .buttonStyle(.plain)
            .onAppear {
                appState.viewportTrackAppeared(track, in: .home)
            }
            .onDisappear {
                appState.viewportTrackDisappeared(videoId: track.videoId, in: .home)
            }
        }
    }

    private var emptyState: some View {
        VStack(spacing: 14) {
            if let error = appState.homeError {
                Text(error)
                    .font(.system(size: 14))
                    .foregroundStyle(MuzakTheme.inkMuted)
                    .multilineTextAlignment(.center)
            }
            Button {
                if appState.authStatus.isAnyAuthenticated {
                    Task { await appState.loadHome() }
                } else {
                    appState.showAccounts = true
                }
            } label: {
                Text(appState.authStatus.isAnyAuthenticated ? "Retry" : "Sign In")
                    .font(.system(size: 15, weight: .semibold))
                    .foregroundStyle(MuzakTheme.canvas)
                    .padding(.horizontal, 24)
                    .frame(height: 42)
                    .background(Capsule().fill(MuzakTheme.inkPrimary))
            }
            .buttonStyle(.plain)
        }
        .frame(maxWidth: .infinity)
        .padding(.top, 84)
        .padding(.horizontal, 32)
    }
}
