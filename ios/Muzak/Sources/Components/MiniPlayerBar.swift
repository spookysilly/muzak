import SwiftUI

struct MiniPlayerBar: View {
    @EnvironmentObject private var appState: AppState
    @ObservedObject var player: AudioPlayerController

    let track: Track
    var isAccessory: Bool = false

    var body: some View {
        if isAccessory, #available(iOS 26.0, *) {
            AccessoryMiniPlayerContent(player: player, track: track)
        } else {
            MiniPlayerRow(player: player, track: track, isAccessory: isAccessory, isInlineCompact: false)
                .background {
                    if !isAccessory {
                        RoundedRectangle(cornerRadius: 16, style: .continuous)
                            .fill(MuzakTheme.surfaceElevated)
                            .overlay(alignment: .bottom) {
                                MiniPlayerProgressBar(progress: player.progress)
                            }
                            .clipShape(RoundedRectangle(cornerRadius: 16, style: .continuous))
                            .overlay(
                                RoundedRectangle(cornerRadius: 16, style: .continuous)
                                    .strokeBorder(MuzakTheme.hairline, lineWidth: 1)
                            )
                    }
                }
                .contentShape(RoundedRectangle(cornerRadius: 16, style: .continuous))
                .onTapGesture {
                    appState.showNowPlaying = true
                }
        }
    }
}

@available(iOS 26.0, *)
private struct AccessoryMiniPlayerContent: View {
    @EnvironmentObject private var appState: AppState
    @Environment(\.tabViewBottomAccessoryPlacement) private var placement
    @ObservedObject var player: AudioPlayerController

    let track: Track

    private var isInlineCompact: Bool {
        placement == .inline
    }

    var body: some View {
        MiniPlayerRow(
            player: player,
            track: track,
            isAccessory: true,
            isInlineCompact: isInlineCompact
        )
        .overlay(alignment: .bottom) {
            if !isInlineCompact {
                MiniPlayerProgressBar(progress: player.progress)
                    .padding(.horizontal, 18)
            }
        }
        .contentShape(Rectangle())
        .onTapGesture {
            appState.showNowPlaying = true
        }
    }
}

private struct MiniPlayerRow: View {
    @EnvironmentObject private var appState: AppState
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @ObservedObject var player: AudioPlayerController

    let track: Track
    let isAccessory: Bool
    let isInlineCompact: Bool

    var body: some View {
        HStack(spacing: isInlineCompact ? 8 : 10) {
            ArtworkView(
                urlString: track.thumbnailUrl,
                titleSeed: track.title,
                size: isInlineCompact ? 30 : 36,
                cornerRadius: isInlineCompact ? 6 : 8
            )

            VStack(alignment: .leading, spacing: 1) {
                Text(track.title)
                    .font(.subheadline.weight(.semibold))
                    .foregroundStyle(MuzakTheme.inkPrimary)
                    .lineLimit(1)

                Text(track.artist)
                    .font(.caption)
                    .foregroundStyle(MuzakTheme.inkMuted)
                    .lineLimit(1)
            }
            .accessibilityElement(children: .combine)
            .accessibilityLabel("\(track.title) by \(track.artist)")
            .accessibilityHint("Opens Now Playing")

            Spacer(minLength: 6)

            HStack(spacing: 0) {
                Button {
                    player.togglePlayPause()
                } label: {
                    Group {
                        if player.isBuffering {
                            ProgressView()
                                .tint(MuzakTheme.inkPrimary)
                                .scaleEffect(0.8)
                        } else {
                            Image(systemName: player.isPlaying ? "pause.fill" : "play.fill")
                                .font(.body.weight(.semibold))
                                .foregroundStyle(MuzakTheme.inkPrimary)
                                .contentTransition(reduceMotion ? .identity : .symbolEffect(.replace))
                        }
                    }
                    .frame(width: 44, height: 44)
                    .contentShape(Rectangle())
                }
                .buttonStyle(MuzakPressableStyle())
                .accessibilityLabel(player.isPlaying ? "Pause" : "Play")

                if !isInlineCompact {
                    Button {
                        appState.playNext()
                    } label: {
                        Image(systemName: "forward.fill")
                            .font(.subheadline.weight(.semibold))
                            .foregroundStyle(MuzakTheme.inkPrimary)
                            .frame(width: 44, height: 44)
                            .contentShape(Rectangle())
                    }
                    .buttonStyle(MuzakPressableStyle())
                    .accessibilityLabel("Next Track")
                }
            }
        }
        .padding(.leading, isAccessory ? (isInlineCompact ? 10 : 14) : 12)
        .padding(.trailing, isAccessory ? 4 : 4)
        .padding(.vertical, isAccessory ? 4 : 6)
    }
}

private struct MiniPlayerProgressBar: View {
    @ObservedObject var progress: PlaybackProgress

    var body: some View {
        GeometryReader { geo in
            let fraction = min(max(progress.fraction, 0), 1)
            ZStack(alignment: .leading) {
                Capsule(style: .continuous)
                    .fill(MuzakTheme.divider)
                Capsule(style: .continuous)
                    .fill(MuzakTheme.inkPrimary.opacity(0.85))
                    .frame(width: geo.size.width * fraction)
            }
        }
        .frame(height: 2)
        .allowsHitTesting(false)
        .accessibilityHidden(true)
    }
}