import SwiftUI

/// Floating mini player card (Paper "C · *" boards): a 16pt rounded rect in the tab bar's
/// material, 32pt art with 8pt corners at an 8pt inset, then title/artist, heart, play/pause.
struct MiniPlayerBar: View {
    @EnvironmentObject private var appState: AppState
    @ObservedObject var player: AudioPlayerController

    let track: Track

    @ScaledMetric(relativeTo: .subheadline) private var minHeight: CGFloat = 48

    private var shape: RoundedRectangle {
        RoundedRectangle(cornerRadius: MuzakTheme.miniPlayerRadius, style: .continuous)
    }

    var body: some View {
        let isLiked = appState.isTrackLiked(track)

        HStack(spacing: 10) {
            ArtworkView(
                urlString: track.thumbnailUrl,
                titleSeed: track.title,
                size: MuzakTheme.miniPlayerArt,
                cornerRadius: MuzakTheme.miniPlayerRadius - MuzakTheme.miniPlayerInset
            )

            VStack(alignment: .leading, spacing: 0) {
                Text(track.title)
                    .font(.subheadline.weight(.semibold))
                    .foregroundStyle(MuzakTheme.inkPrimary)
                    .lineLimit(1)

                Text(track.artist)
                    .font(.caption)
                    .foregroundStyle(MuzakTheme.inkMuted)
                    .lineLimit(1)
            }
            .frame(maxWidth: .infinity, alignment: .leading)
            .accessibilityElement(children: .combine)
            .accessibilityLabel("\(track.title) by \(track.artist)")
            .accessibilityHint("Opens Now Playing")
            .accessibilityAddTraits(.isButton)
            .accessibilityAction {
                appState.showNowPlaying = true
            }

            Button {
                appState.toggleLike(track)
            } label: {
                Image(systemName: isLiked ? "heart.fill" : "heart")
                    .font(.body.weight(.semibold))
                    .foregroundStyle(isLiked ? MuzakTheme.ember : MuzakTheme.inkMuted)
                    .frame(width: 36, height: 40)
                    .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .sensoryFeedback(.impact(weight: .light), trigger: isLiked)
            .accessibilityLabel(isLiked ? "Remove Like" : "Like")

            MiniPlayPauseButton(player: player)
        }
        .padding(.leading, MuzakTheme.miniPlayerInset)
        .padding(.trailing, 6)
        .frame(minHeight: minHeight)
        .contentShape(shape)
        .onTapGesture {
            appState.showNowPlaying = true
        }
        .muzakFloatingGlass(cornerRadius: MuzakTheme.miniPlayerRadius)
    }
}

/// Isolated so player updates (buffering, play state) only redraw the glyph.
private struct MiniPlayPauseButton: View {
    @ObservedObject var player: AudioPlayerController
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    var body: some View {
        Button {
            player.togglePlayPause()
        } label: {
            ZStack {
                if player.isBuffering {
                    ProgressView()
                        .tint(MuzakTheme.inkPrimary)
                        .controlSize(.small)
                } else {
                    Image(systemName: player.isPlaying ? "pause.fill" : "play.fill")
                        .font(.body.weight(.semibold))
                        .foregroundStyle(MuzakTheme.inkPrimary)
                        .contentTransition(reduceMotion ? .identity : .symbolEffect(.replace))
                }
            }
            .frame(width: 40, height: 40)
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .accessibilityLabel(player.isPlaying ? "Pause" : "Play")
    }
}

/// Places the mini player card just above the tab bar, reserves its height in the safe area
/// so scroll content clears it, and fades content beneath it into the base color.
struct MiniPlayerInset: ViewModifier {
    @EnvironmentObject private var appState: AppState
    @ObservedObject var tabBarGeometry: TabBarGeometry
    let player: AudioPlayerController
    /// Used until the tab bar is measured, and when it spans the full width (iOS 17–18).
    let fallbackInset: CGFloat

    /// How far the fade reaches above the card's top edge.
    private let fadeReach: CGFloat = 64

    func body(content: Content) -> some View {
        content
            .safeAreaInset(edge: .bottom, spacing: 0) {
                if let track = appState.currentTrack {
                    MiniPlayerBar(player: player, track: track)
                        .padding(.leading, tabBarGeometry.insets?.leading ?? fallbackInset)
                        .padding(.trailing, tabBarGeometry.insets?.trailing ?? fallbackInset)
                        .padding(.top, 4)
                        .padding(.bottom, MuzakTheme.miniPlayerGapAboveTabBar)
                        .background(alignment: .bottom) {
                            MiniPlayerFade(reach: fadeReach)
                                .padding(.top, -fadeReach)
                                .ignoresSafeArea(edges: .bottom)
                                .allowsHitTesting(false)
                        }
                }
            }
    }
}

/// Clear above the card, ramping to 90% base color by the card's top edge, then solid base
/// down behind the tab bar, so the card's edge never sits over unfaded content.
private struct MiniPlayerFade: View {
    let reach: CGFloat

    var body: some View {
        VStack(spacing: 0) {
            LinearGradient(
                stops: [
                    .init(color: MuzakTheme.canvas.opacity(0), location: 0),
                    .init(color: MuzakTheme.canvas.opacity(0.6), location: 0.55),
                    .init(color: MuzakTheme.canvas.opacity(0.9), location: 1),
                ],
                startPoint: .top,
                endPoint: .bottom
            )
            .frame(height: reach)

            LinearGradient(
                colors: [MuzakTheme.canvas.opacity(0.9), MuzakTheme.canvas],
                startPoint: .top,
                endPoint: .bottom
            )
        }
    }
}
