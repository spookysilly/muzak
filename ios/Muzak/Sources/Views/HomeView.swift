import SwiftUI

struct HomeView: View {
    @EnvironmentObject private var appState: AppState
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @ScaledMetric(relativeTo: .body) private var horizontalCardSize: CGFloat = 148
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
            .padding(.bottom, MuzakTheme.scrollBottomPadding)
        }
        .background(MuzakTheme.canvas.ignoresSafeArea())
        .refreshable {
            await appState.loadHome()
        }
        .toolbar(.hidden, for: .navigationBar)
    }

    private var headerRow: some View {
        HStack(alignment: .center, spacing: 12) {
            Text("Listen Now")
                .font(.largeTitle.weight(.bold))
                .foregroundStyle(MuzakTheme.inkPrimary)

            Spacer(minLength: 8)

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

    @ViewBuilder
    private func shelfSection(_ shelf: HomeShelf) -> some View {
        let isExpanded = expandedShelves.contains(shelf.id)

        VStack(alignment: .leading, spacing: 10) {
            HStack(alignment: .firstTextBaseline) {
                Text(shelf.title)
                    .font(.title3.weight(.bold))
                    .foregroundStyle(MuzakTheme.inkPrimary)

                Spacer()

                if shelf.items.count > 4 || shelf.layout == .cardGrid {
                    Button {
                        let toggle = {
                            if isExpanded {
                                expandedShelves.remove(shelf.id)
                            } else {
                                expandedShelves.insert(shelf.id)
                            }
                        }
                        if shelf.layout == .trackList && !reduceMotion {
                            withAnimation(.easeOut(duration: 0.18)) {
                                toggle()
                            }
                        } else {
                            toggle()
                        }
                    } label: {
                        Text(isExpanded ? "Show less" : "Show all")
                            .font(.footnote.weight(.medium))
                            .foregroundStyle(MuzakTheme.inkMuted)
                            .padding(.vertical, 4)
                            .contentShape(Rectangle())
                    }
                    .buttonStyle(MuzakPressableStyle())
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
                            appState.playTrack(track, in: tracks, contextName: shelf.title)
                        }
                    }
                }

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
                    let clampedCardSize = min(horizontalCardSize, 200)
                    ScrollView(.horizontal, showsIndicators: false) {
                        LazyHStack(alignment: .top, spacing: 14) {
                            ForEach(shelf.items) { item in
                                shelfCard(item, cardSize: clampedCardSize)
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
                            .font(.subheadline.weight(.semibold))
                            .foregroundStyle(MuzakTheme.inkPrimary)
                            .lineLimit(1)

                        Text(summary.subtitle)
                            .font(.caption)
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

        case .track(let track):
            Button {
                appState.playTrack(track, contextName: "Listen Now")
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
                            .font(.subheadline.weight(.semibold))
                            .foregroundStyle(MuzakTheme.inkPrimary)
                            .lineLimit(1)

                        Text(track.artist)
                            .font(.caption)
                            .foregroundStyle(MuzakTheme.inkMuted)
                            .lineLimit(1)
                    }
                    .frame(maxWidth: cardSize == nil ? .infinity : nil, alignment: .leading)
                    .frame(width: cardSize, alignment: .leading)
                }
                .frame(maxWidth: cardSize == nil ? .infinity : nil, alignment: .leading)
                .contentShape(Rectangle())
            }
            .buttonStyle(MuzakPressableStyle())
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
                    .font(.subheadline)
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
                    .font(.subheadline.weight(.semibold))
                    .foregroundStyle(MuzakTheme.canvas)
                    .padding(.horizontal, 24)
                    .frame(minHeight: 44)
                    .background(Capsule().fill(MuzakTheme.inkPrimary))
            }
            .buttonStyle(MuzakPressableStyle())
        }
        .frame(maxWidth: .infinity)
        .padding(.top, 84)
        .padding(.horizontal, 32)
    }
}
