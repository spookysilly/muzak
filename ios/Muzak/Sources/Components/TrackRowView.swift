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

    private var subtitleText: String {
        if let subtitleOverride, !subtitleOverride.isEmpty {
            return subtitleOverride
        }
        return track.artistAndAlbum
    }

    var body: some View {
        HStack(spacing: 4) {
            Button(action: onTap) {
                HStack(spacing: 12) {
                    if let trackNumber {
                        Text("\(trackNumber)")
                            .font(.system(size: 13, weight: .medium, design: .rounded))
                            .monospacedDigit()
                            .foregroundStyle(isActive ? MuzakTheme.accent : MuzakTheme.inkSubtle)
                            .frame(width: 18, alignment: .trailing)
                    }

                    ArtworkView(
                        urlString: track.thumbnailUrl,
                        titleSeed: track.title,
                        size: 46,
                        cornerRadius: 8
                    )

                    VStack(alignment: .leading, spacing: 3) {
                        Text(track.title)
                            .font(.system(size: 15, weight: .semibold))
                            .foregroundStyle(isActive ? MuzakTheme.accent : MuzakTheme.inkPrimary)
                            .lineLimit(1)

                        Text(subtitleText)
                            .font(.system(size: 13, weight: .regular))
                            .foregroundStyle(MuzakTheme.inkMuted)
                            .lineLimit(1)
                    }

                    Spacer(minLength: 8)

                    if showDuration && !track.displayDuration.isEmpty {
                        Text(track.displayDuration)
                            .font(.system(size: 13, weight: .regular))
                            .monospacedDigit()
                            .foregroundStyle(MuzakTheme.inkMuted)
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
                        .font(.system(size: 14, weight: .semibold))
                        .foregroundStyle(MuzakTheme.inkMuted)
                        .frame(width: 36, height: 40)
                        .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
                .accessibilityLabel("More options")
            }
        }
        .padding(.horizontal, isActive ? 10 : 6)
        .padding(.vertical, isActive ? 9 : 7)
        .background {
            if isActive {
                RoundedRectangle(cornerRadius: 12, style: .continuous)
                    .fill(MuzakTheme.activeRowFill)
                    .overlay(
                        RoundedRectangle(cornerRadius: 12, style: .continuous)
                            .strokeBorder(MuzakTheme.activeRowBorder, lineWidth: 1)
                    )
            }
        }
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
