import SwiftUI

struct TrackRowView: View {
    let track: Track
    let isActive: Bool
    let isLiked: Bool
    let appState: AppState
    var subtitleOverride: String? = nil
    var trackNumber: Int? = nil
    var showDuration: Bool = false
    var showMoreButton: Bool = true
    var playlistIdForRemoval: String? = nil
    var onRemoveFromPlaylist: (() -> Void)? = nil
    var viewportScope: ViewportScope? = nil
    var onTap: () -> Void

    @ScaledMetric(relativeTo: .body) private var artworkSize: CGFloat = 48

    private var subtitleText: String {
        if let subtitleOverride, !subtitleOverride.isEmpty {
            return subtitleOverride
        }
        return track.artistAndAlbum
    }

    var body: some View {
        let clampedArtworkSize = min(artworkSize, 64)

        HStack(spacing: 4) {
            Button(action: onTap) {
                HStack(spacing: 12) {
                    if let trackNumber {
                        Text("\(trackNumber)")
                            .font(.caption.monospacedDigit())
                            .foregroundStyle(isActive ? MuzakTheme.ember : MuzakTheme.inkSubtle)
                            .frame(minWidth: 18, alignment: .trailing)
                    }

                    ArtworkView(
                        urlString: track.thumbnailUrl,
                        titleSeed: track.title,
                        size: clampedArtworkSize,
                        cornerRadius: 8
                    )
                    .overlay {
                        if isActive {
                            ActiveTrackArtworkOverlay(player: appState.player)
                        }
                    }

                    VStack(alignment: .leading, spacing: 2) {
                        Text(track.title)
                            .font(.subheadline.weight(.semibold))
                            .foregroundStyle(isActive ? MuzakTheme.ember : MuzakTheme.inkPrimary)
                            .lineLimit(1)

                        Text(subtitleText)
                            .font(.footnote)
                            .foregroundStyle(MuzakTheme.inkMuted)
                            .lineLimit(1)
                    }

                    Spacer(minLength: 8)

                    if showDuration && !track.displayDuration.isEmpty {
                        Text(track.displayDuration)
                            .font(.caption.monospacedDigit())
                            .foregroundStyle(MuzakTheme.inkSubtle)
                    }
                }
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain)

            if showMoreButton {
                Menu {
                    trackMenuItems
                } label: {
                    Image(systemName: "ellipsis")
                        .font(.subheadline.weight(.semibold))
                        .foregroundStyle(MuzakTheme.inkMuted)
                        .frame(width: 44, height: 44)
                        .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
                .accessibilityLabel("More options")
            }
        }
        .padding(.horizontal, MuzakTheme.horizontalPadding)
        .padding(.vertical, 8)
        .background(isActive ? MuzakTheme.activeRowFill : Color.clear)
        .contextMenu {
            trackMenuItems
        }
        .onAppear {
            if let viewportScope {
                appState.viewportTrackAppeared(track, in: viewportScope)
            }
        }
        .onDisappear {
            if let viewportScope {
                appState.viewportTrackDisappeared(videoId: track.videoId, in: viewportScope)
            }
        }
    }

    @ViewBuilder
    private var trackMenuItems: some View {
        Button {
            appState.insertPlayNext(track)
        } label: {
            Label("Play Next", systemImage: "text.insert")
        }

        Button {
            appState.appendToQueue(track)
        } label: {
            Label("Add to Queue", systemImage: "text.append")
        }

        Button {
            appState.addToPlaylistTrack = track
        } label: {
            Label("Add to Playlist…", systemImage: "plus.circle")
        }

        Divider()

        if track.artistBrowseId != nil {
            Button {
                appState.openArtist(for: track)
            } label: {
                Label("Go to Artist", systemImage: "person.circle")
            }
        }

        if track.albumBrowseId != nil {
            Button {
                appState.openAlbum(for: track)
            } label: {
                Label("Go to Album", systemImage: "square.stack")
            }
        }

        Button {
            appState.toggleLike(track)
        } label: {
            Label(isLiked ? "Remove Like" : "Like", systemImage: isLiked ? "heart.slash" : "heart")
        }

        Button {
            appState.copyShareLink(track: track)
        } label: {
            Label("Copy Link", systemImage: "link")
        }

        if let playlistIdForRemoval {
            Divider()
            Button(role: .destructive) {
                Task {
                    let ok = await appState.removeTrack(track, fromPlaylistId: playlistIdForRemoval)
                    if ok {
                        onRemoveFromPlaylist?()
                    }
                }
            } label: {
                Label("Remove from Playlist", systemImage: "trash")
            }
        }
    }
}

private struct ActiveTrackArtworkOverlay: View {
    @ObservedObject var player: AudioPlayerController

    var body: some View {
        ZStack {
            Color.black.opacity(0.45)
            NowPlayingBarsView(
                isPlaying: player.isPlaying,
                color: MuzakTheme.ember,
                size: 14
            )
        }
        .clipShape(RoundedRectangle(cornerRadius: 8, style: .continuous))
        .allowsHitTesting(false)
    }
}