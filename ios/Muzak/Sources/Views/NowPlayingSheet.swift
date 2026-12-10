import SwiftUI

struct NowPlayingSheet: View {
    @EnvironmentObject private var appState: AppState
    @ObservedObject var player: AudioPlayerController
    @Environment(\.dismiss) private var dismiss
    @Environment(\.colorScheme) private var colorScheme
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    @State private var showEqSheet = false
    @State private var showQueueSheet = false
    @State private var playlistTargetTrack: Track?

    private var track: Track? {
        appState.currentTrack
    }

    private var ambientColor: Color {
        ArtworkStyle.resolve(for: track?.thumbnailUrl, seed: track?.title ?? "").ambientColor
    }

    private var playingFromLabel: String {
        let trimmed = appState.playingFromContext.trimmingCharacters(in: .whitespacesAndNewlines)
        return trimmed.isEmpty ? "Queue" : trimmed
    }

    var body: some View {
        GeometryReader { geo in
            let artSize = min(geo.size.width - 48, geo.size.height * 0.43, 356)

            ZStack {
                MuzakTheme.nowPlayingBg.ignoresSafeArea()

                RadialGradient(
                    colors: [
                        ambientColor.opacity(colorScheme == .dark ? 0.30 : 0.14),
                        ambientColor.opacity(colorScheme == .dark ? 0.08 : 0.03),
                        Color.clear,
                    ],
                    center: UnitPoint(x: 0.5, y: 0.28),
                    startRadius: 20,
                    endRadius: geo.size.width * 0.85
                )
                .ignoresSafeArea()

                VStack(spacing: 0) {
                    topBar
                        .padding(.top, 16)
                        .padding(.horizontal, 14)

                    Spacer(minLength: 16)

                    if let track {
                        ArtworkView(
                            urlString: track.thumbnailUrl,
                            titleSeed: track.title,
                            size: artSize,
                            cornerRadius: 16
                        )
                        .shadow(
                            color: Color.black.opacity(colorScheme == .dark ? 0.50 : 0.16),
                            radius: 28,
                            y: 12
                        )
                        .scaleEffect(player.isPlaying ? 1.0 : 0.88)
                        .animation(
                            reduceMotion ? nil : .spring(response: 0.42, dampingFraction: 0.82),
                            value: player.isPlaying
                        )

                        Spacer(minLength: 20)

                        trackMetaRow(track)
                            .padding(.leading, 24)
                            .padding(.trailing, 14)

                        NowPlayingScrubberView(
                            progress: player.progress,
                            fallbackDuration: track.resolvedDurationSecs,
                            qualityLabel: player.qualityLabel
                        ) { target in
                            player.seek(to: target)
                        }
                        .padding(.horizontal, 24)
                        .padding(.top, 18)

                        transportRow
                            .padding(.horizontal, 14)
                            .padding(.top, 20)

                        Spacer(minLength: 18)

                        bottomUtilityBar
                            .padding(.horizontal, 14)
                            .padding(.bottom, 12)
                    } else {
                        Spacer()
                        Text("Nothing playing")
                            .font(.body.weight(.medium))
                            .foregroundStyle(MuzakTheme.inkMuted)
                        Spacer()
                    }
                }
            }
        }
        .sheet(isPresented: $showEqSheet) {
            EqSheet()
                .environmentObject(appState)
                .presentationDetents([.medium, .large])
                .presentationDragIndicator(.visible)
        }
        .sheet(isPresented: $showQueueSheet) {
            QueueSheet()
                .environmentObject(appState)
                .presentationDetents([.medium, .large])
                .presentationDragIndicator(.visible)
        }
        .sheet(item: $playlistTargetTrack) { target in
            AddToPlaylistSheet(track: target)
                .environmentObject(appState)
                .presentationDetents([.medium, .large])
                .presentationDragIndicator(.visible)
        }
    }

    private var topBar: some View {
        HStack(spacing: 8) {
            Button {
                dismiss()
            } label: {
                Image(systemName: "chevron.down")
                    .font(.body.weight(.semibold))
                    .foregroundStyle(MuzakTheme.inkMuted)
                    .frame(width: 44, height: 44)
                    .contentShape(Rectangle())
            }
            .buttonStyle(MuzakPressableStyle())
            .accessibilityLabel("Dismiss Now Playing")

            Spacer(minLength: 8)

            VStack(spacing: 2) {
                Text("PLAYING FROM")
                    .font(.caption2.weight(.semibold))
                    .tracking(0.8)
                    .foregroundStyle(MuzakTheme.inkSubtle)
                    .lineLimit(1)

                Text(playingFromLabel)
                    .font(.caption.weight(.semibold))
                    .foregroundStyle(MuzakTheme.inkPrimary)
                    .lineLimit(1)
            }
            .multilineTextAlignment(.center)

            Spacer(minLength: 8)

            Menu {
                if let track {
                    Button {
                        playlistTargetTrack = track
                    } label: {
                        Label("Add to Playlist…", systemImage: "plus.circle")
                    }

                    if track.artistBrowseId != nil {
                        Button {
                            appState.openArtist(for: track, dismissNowPlaying: true)
                        } label: {
                            Label("Go to Artist", systemImage: "person.circle")
                        }
                    }

                    if track.albumBrowseId != nil {
                        Button {
                            appState.openAlbum(for: track, dismissNowPlaying: true)
                        } label: {
                            Label("Go to Album", systemImage: "square.stack")
                        }
                    }

                    Button {
                        appState.copyShareLink(track: track)
                    } label: {
                        Label("Copy Link", systemImage: "link")
                    }
                }
            } label: {
                Image(systemName: "ellipsis")
                    .font(.body.weight(.semibold))
                    .foregroundStyle(MuzakTheme.inkMuted)
                    .frame(width: 44, height: 44)
                    .contentShape(Rectangle())
            }
            .accessibilityLabel("More options")
        }
    }

    private func trackMetaRow(_ track: Track) -> some View {
        let isLiked = appState.isTrackLiked(track)
        return HStack(alignment: .center, spacing: 10) {
            VStack(alignment: .leading, spacing: 4) {
                Text(track.title)
                    .font(.title3.weight(.bold))
                    .foregroundStyle(MuzakTheme.inkPrimary)
                    .lineLimit(2)
                    .fixedSize(horizontal: false, vertical: true)

                Button {
                    appState.openArtist(for: track, dismissNowPlaying: true)
                } label: {
                    Text(track.artist)
                        .font(.subheadline)
                        .foregroundStyle(MuzakTheme.inkMuted)
                        .lineLimit(1)
                }
                .buttonStyle(MuzakPressableStyle())
                .disabled(track.artistBrowseId == nil)
            }

            Spacer(minLength: 8)

            Button {
                appState.toggleLike(track)
            } label: {
                Image(systemName: isLiked ? "heart.fill" : "heart")
                    .font(.title3.weight(.semibold))
                    .foregroundStyle(isLiked ? MuzakTheme.ember : MuzakTheme.inkMuted)
                    .frame(width: 44, height: 44)
                    .contentShape(Rectangle())
            }
            .buttonStyle(MuzakPressableStyle())
            .sensoryFeedback(.impact(weight: .light), trigger: isLiked)
            .accessibilityLabel(isLiked ? "Remove Like" : "Like")
        }
    }

    private var transportRow: some View {
        let isRepeatActive = appState.repeatMode != .off

        return HStack(alignment: .center, spacing: 0) {
            Button {
                appState.toggleShuffle()
            } label: {
                VStack(spacing: 4) {
                    Image(systemName: "shuffle")
                        .font(.body.weight(.semibold))
                        .foregroundStyle(appState.isShuffled ? MuzakTheme.inkPrimary : MuzakTheme.inkSubtle)
                    Circle()
                        .fill(appState.isShuffled ? MuzakTheme.inkPrimary : Color.clear)
                        .frame(width: 4, height: 4)
                }
                .frame(width: 44, height: 44)
                .contentShape(Rectangle())
            }
            .buttonStyle(MuzakPressableStyle())
            .sensoryFeedback(.selection, trigger: appState.isShuffled)
            .accessibilityLabel("Shuffle")
            .accessibilityValue(appState.isShuffled ? "On" : "Off")

            Spacer(minLength: 8)

            Button {
                appState.playPrevious()
            } label: {
                Image(systemName: "backward.fill")
                    .font(.title2.weight(.semibold))
                    .foregroundStyle(MuzakTheme.inkPrimary)
                    .frame(width: 48, height: 48)
                    .contentShape(Rectangle())
            }
            .buttonStyle(MuzakPressableStyle())
            .accessibilityLabel("Previous Track")

            Spacer(minLength: 8)

            Button {
                player.togglePlayPause()
            } label: {
                ZStack {
                    if player.isBuffering {
                        ProgressView()
                            .tint(MuzakTheme.inkPrimary)
                    } else {
                        Image(systemName: player.isPlaying ? "pause.fill" : "play.fill")
                            .font(.system(size: 38, weight: .bold))
                            .foregroundStyle(MuzakTheme.inkPrimary)
                            .contentTransition(reduceMotion ? .identity : .symbolEffect(.replace))
                    }
                }
                .frame(width: 64, height: 64)
                .contentShape(Rectangle())
            }
            .buttonStyle(MuzakPressableStyle())
            .accessibilityLabel(player.isPlaying ? "Pause" : "Play")

            Spacer(minLength: 8)

            Button {
                appState.playNext()
            } label: {
                Image(systemName: "forward.fill")
                    .font(.title2.weight(.semibold))
                    .foregroundStyle(MuzakTheme.inkPrimary)
                    .frame(width: 48, height: 48)
                    .contentShape(Rectangle())
            }
            .buttonStyle(MuzakPressableStyle())
            .accessibilityLabel("Next Track")

            Spacer(minLength: 8)

            Button {
                appState.cycleRepeatMode()
            } label: {
                VStack(spacing: 4) {
                    Image(systemName: appState.repeatMode == .one ? "repeat.1" : "repeat")
                        .font(.body.weight(.semibold))
                        .foregroundStyle(isRepeatActive ? MuzakTheme.inkPrimary : MuzakTheme.inkSubtle)
                    Circle()
                        .fill(isRepeatActive ? MuzakTheme.inkPrimary : Color.clear)
                        .frame(width: 4, height: 4)
                }
                .frame(width: 44, height: 44)
                .contentShape(Rectangle())
            }
            .buttonStyle(MuzakPressableStyle())
            .sensoryFeedback(.selection, trigger: appState.repeatMode)
            .accessibilityLabel("Repeat")
            .accessibilityValue(repeatAccessibilityValue)
        }
    }

    private var repeatAccessibilityValue: String {
        switch appState.repeatMode {
        case .off: "Off"
        case .all: "All"
        case .one: "One"
        }
    }

    private var bottomUtilityBar: some View {
        HStack(alignment: .center) {
            Button {
                showEqSheet = true
            } label: {
                VStack(spacing: 4) {
                    Image(systemName: "slider.vertical.3")
                        .font(.title3.weight(.medium))
                        .foregroundStyle(appState.eqSettings.enabled ? MuzakTheme.inkPrimary : MuzakTheme.inkMuted)
                        .frame(minHeight: 22)

                    Circle()
                        .fill(appState.eqSettings.enabled ? MuzakTheme.inkPrimary : Color.clear)
                        .frame(width: 4, height: 4)
                        .frame(minHeight: 12)
                }
                .frame(minWidth: 44, minHeight: 44)
                .contentShape(Rectangle())
            }
            .buttonStyle(MuzakPressableStyle())
            .accessibilityLabel("Equalizer")
            .accessibilityValue(appState.eqSettings.enabled ? "Enabled" : "Disabled")

            Spacer()

            AirPlayRoutePickerButton(
                routeName: player.activeRouteName,
                isActive: player.isExternalRouteActive,
                isBare: true
            )

            Spacer()

            Button {
                showQueueSheet = true
            } label: {
                VStack(spacing: 4) {
                    Image(systemName: "list.bullet")
                        .font(.title3.weight(.medium))
                        .foregroundStyle(MuzakTheme.inkMuted)
                        .frame(minHeight: 22)

                    Color.clear
                        .frame(width: 4, height: 4)
                        .frame(minHeight: 12)
                }
                .frame(minWidth: 44, minHeight: 44)
                .contentShape(Rectangle())
            }
            .buttonStyle(MuzakPressableStyle())
            .accessibilityLabel("Up Next Queue")
        }
    }
}

private struct NowPlayingScrubberView: View {
    private enum ScrubBoundary: Equatable {
        case none
        case start
        case end
    }

    @ObservedObject var progress: PlaybackProgress
    let fallbackDuration: Double
    let qualityLabel: String
    let onSeek: (Double) -> Void

    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    @State private var isScrubbing = false
    @State private var scrubTime: Double = 0
    @State private var scrubStartTime: Double?
    @State private var didDrag = false
    @State private var scrubBoundary: ScrubBoundary = .none
    @State private var scrubStartHaptic = 0
    @State private var boundaryHaptic = 0

    private var displayedTime: Double {
        isScrubbing ? scrubTime : progress.currentTime
    }

    private var duration: Double {
        max(progress.duration, fallbackDuration, 1)
    }

    private var fraction: Double {
        min(max(displayedTime / duration, 0), 1)
    }

    var body: some View {
        VStack(spacing: 8) {
            GeometryReader { geo in
                let width = max(geo.size.width, 1)
                let fillWidth = max(0, min(width * fraction, width))
                let trackHeight: CGFloat = isScrubbing ? 9 : 6

                ZStack(alignment: .leading) {
                    Capsule(style: .continuous)
                        .fill(MuzakTheme.inkSubtle.opacity(0.28))
                        .frame(height: trackHeight)

                    Capsule(style: .continuous)
                        .fill(MuzakTheme.inkPrimary)
                        .frame(width: fillWidth, height: trackHeight)
                }
                .animation(reduceMotion ? nil : .easeOut(duration: 0.14), value: isScrubbing)
                .frame(height: 28)
                .contentShape(Rectangle())
                .gesture(
                    DragGesture(minimumDistance: 0)
                        .onChanged { value in
                            if !isScrubbing {
                                isScrubbing = true
                                scrubStartTime = progress.currentTime
                                scrubTime = progress.currentTime
                                didDrag = false
                                scrubBoundary = .none
                                scrubStartHaptic &+= 1
                            }

                            if didDrag || abs(value.translation.width) >= 2 {
                                didDrag = true
                                let base = scrubStartTime ?? progress.currentTime
                                let deltaSeconds = (Double(value.translation.width) / Double(width)) * duration
                                let clamped = min(max(base + deltaSeconds, 0), duration)
                                let nextBoundary: ScrubBoundary = if clamped <= 0.001 {
                                    .start
                                } else if clamped >= duration - 0.001 {
                                    .end
                                } else {
                                    .none
                                }
                                if nextBoundary != .none && nextBoundary != scrubBoundary {
                                    boundaryHaptic &+= 1
                                }
                                scrubBoundary = nextBoundary
                                scrubTime = clamped
                            }
                        }
                        .onEnded { value in
                            let target: Double
                            if didDrag {
                                target = scrubTime
                            } else {
                                let ratio = max(0, min(value.location.x / width, 1))
                                target = ratio * duration
                            }
                            isScrubbing = false
                            scrubStartTime = nil
                            didDrag = false
                            scrubBoundary = .none
                            onSeek(target)
                        }
                )
            }
            .frame(height: 28)
            .sensoryFeedback(.impact(flexibility: .soft, intensity: 0.6), trigger: scrubStartHaptic)
            .sensoryFeedback(.selection, trigger: boundaryHaptic)
            .accessibilityElement()
            .accessibilityLabel("Playback position")
            .accessibilityValue("\(Track.formatSeconds(displayedTime)) of \(Track.formatSeconds(duration))")
            .accessibilityAdjustableAction { direction in
                let step: Double = 10
                switch direction {
                case .increment:
                    onSeek(min(displayedTime + step, duration))
                case .decrement:
                    onSeek(max(displayedTime - step, 0))
                @unknown default:
                    break
                }
            }

            HStack(alignment: .firstTextBaseline) {
                Text(Track.formatSeconds(displayedTime))
                    .font(.caption.monospacedDigit())
                    .foregroundStyle(MuzakTheme.inkSubtle)

                Spacer(minLength: 8)

                if !qualityLabel.isEmpty {
                    Text(qualityLabel)
                        .font(.caption2.monospaced())
                        .foregroundStyle(MuzakTheme.inkSubtle)
                        .lineLimit(1)
                }

                Spacer(minLength: 8)

                let remaining = max(0, duration - displayedTime)
                Text("-\(Track.formatSeconds(remaining))")
                    .font(.caption.monospacedDigit())
                    .foregroundStyle(MuzakTheme.inkSubtle)
            }
        }
    }
}
