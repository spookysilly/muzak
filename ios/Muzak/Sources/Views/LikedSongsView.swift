import SwiftUI

/// Navigation value for the Liked Songs page pushed from Library.
struct LikedSongsRoute: Hashable {}

/// Liked Songs (Paper "C · Liked Songs"): hero tile, title, mono counts, Play/Shuffle, rows.
struct LikedSongsView: View {
    @EnvironmentObject private var appState: AppState
    @Environment(\.colorScheme) private var colorScheme
    @ScaledMetric(relativeTo: .body) private var heroSize: CGFloat = 156

    private var tracks: [Track] { appState.likedSongs }

    var body: some View {
        ScrollView(.vertical, showsIndicators: false) {
            VStack(alignment: .leading, spacing: 18) {
                hero

                if appState.isLoadingLibrary && tracks.isEmpty {
                    ProgressView()
                        .tint(MuzakTheme.inkMuted)
                        .frame(maxWidth: .infinity)
                        .padding(.top, 40)
                } else if tracks.isEmpty {
                    Text("No liked songs")
                        .font(.subheadline.weight(.medium))
                        .foregroundStyle(MuzakTheme.inkMuted)
                        .frame(maxWidth: .infinity)
                        .padding(.top, 40)
                } else {
                    let activeTrack = appState.currentTrack
                    LazyVStack(spacing: 2) {
                        ForEach(tracks) { track in
                            TrackRowView(
                                track: track,
                                isActive: activeTrack?.isSameTrack(as: track) == true,
                                isLiked: appState.isTrackLiked(track),
                                appState: appState,
                                subtitleOverride: track.artist,
                                showDuration: true,
                                showMoreButton: true,
                                viewportScope: .library
                            ) {
                                appState.playTrack(track, in: tracks, contextName: "Liked Songs")
                            }
                        }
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
        .navigationTitle("Liked Songs")
        .navigationBarTitleDisplayMode(.inline)
        .toolbar {
            ToolbarItem(placement: .principal) {
                Color.clear
                    .frame(width: 1, height: 1)
                    .accessibilityHidden(true)
            }
            ToolbarItem(placement: .topBarTrailing) {
                Menu {
                    Button {
                        appState.playTracks(tracks, shuffle: false, contextName: "Liked Songs")
                    } label: {
                        Label("Play", systemImage: "play.fill")
                    }
                    Button {
                        appState.playTracks(tracks, shuffle: true, contextName: "Liked Songs")
                    } label: {
                        Label("Shuffle", systemImage: "shuffle")
                    }
                } label: {
                    Image(systemName: "ellipsis")
                        .foregroundStyle(MuzakTheme.inkPrimary)
                }
                .disabled(tracks.isEmpty)
                .accessibilityLabel("More options")
            }
        }
        .onAppear {
            appState.setActiveLibrarySection(.likedSongs)
        }
    }

    private var hero: some View {
        VStack(spacing: 0) {
            LikedSongsTile(size: min(heroSize, 212), cornerRadius: 12)
                .shadow(
                    color: Color.black.opacity(colorScheme == .dark ? 0.45 : 0.14),
                    radius: 16,
                    y: 12
                )

            Text("Liked Songs")
                .font(.title.weight(.bold))
                .foregroundStyle(MuzakTheme.inkPrimary)
                .padding(.top, 16)
                .accessibilityAddTraits(.isHeader)

            Text(subtitle)
                .font(.footnote)
                .foregroundStyle(MuzakTheme.inkMuted)
                .lineLimit(1)
                .padding(.top, 4)

            PlayShuffleButtons(
                isDisabled: tracks.isEmpty,
                onPlay: {
                    appState.playTracks(tracks, shuffle: false, contextName: "Liked Songs")
                },
                onShuffle: {
                    appState.playTracks(tracks, shuffle: true, contextName: "Liked Songs")
                }
            )
            .padding(.top, 18)
        }
        .frame(maxWidth: .infinity)
        .padding(.horizontal, MuzakTheme.horizontalPadding)
    }

    /// "Auto playlist · 5 songs · 27m". Only the numbers use monospaced digits.
    private var subtitle: AttributedString {
        let mono = AttributeContainer().font(.footnote.monospacedDigit())
        var text = AttributedString("Auto playlist · ")
        text += AttributedString("\(tracks.count)", attributes: mono)
        text += AttributedString(tracks.count == 1 ? " song" : " songs")
        if let totalDuration {
            text += AttributedString(" · ")
            text += AttributedString(totalDuration, attributes: mono)
        }
        return text
    }

    private var totalDuration: String? {
        let seconds = Int(tracks.reduce(0) { $0 + max($1.resolvedDurationSecs, 0) })
        guard seconds > 0 else { return nil }
        let hours = seconds / 3600
        let minutes = (seconds % 3600) / 60
        return hours > 0 ? "\(hours)h \(minutes)m" : "\(minutes)m"
    }
}

/// The Liked Songs artwork: a violet-to-pink tile with a heart.
struct LikedSongsTile: View {
    let size: CGFloat
    let cornerRadius: CGFloat

    var body: some View {
        RoundedRectangle(cornerRadius: cornerRadius, style: .continuous)
            .fill(
                LinearGradient(
                    colors: [Color(hex: 0x8F73E6), Color(hex: 0xE06FA8)],
                    startPoint: .topLeading,
                    endPoint: .bottomTrailing
                )
            )
            .frame(width: size, height: size)
            .overlay {
                Image(systemName: "heart")
                    .font(.system(size: size * 0.3, weight: .semibold))
                    .foregroundStyle(.white)
            }
            .accessibilityHidden(true)
    }
}