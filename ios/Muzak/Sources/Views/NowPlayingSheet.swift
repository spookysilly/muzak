import SwiftUI

struct NowPlayingSheet: View {
    @EnvironmentObject private var appState: AppState
    @ObservedObject var player: AudioPlayerController
    @Environment(\.dismiss) private var dismiss

    @State private var showEqSheet = false
    @State private var showQueueSheet = false
    @State private var playlistTargetTrack: Track?

    private var track: Track? {
        appState.currentTrack
    }

    private var ambientColor: Color {
        ArtworkStyle.resolve(for: track?.thumbnailUrl, seed: track?.title ?? "").ambientColor
    }

    var body: some View {
        GeometryReader { geo in
            let artSize = min(geo.size.width - 44, geo.size.height * 0.44, 360)

            ZStack {
                MuzakTheme.nowPlayingBg.ignoresSafeArea()

                RadialGradient(
                    colors: [
                        ambientColor.opacity(0.32),
                        ambientColor.opacity(0.08),
                        Color.clear,
                    ],
                    center: UnitPoint(x: 0.5, y: 0.28),
                    startRadius: 20,
                    endRadius: geo.size.width * 0.85
                )
                .ignoresSafeArea()

                VStack(spacing: 0) {
                    VStack(spacing: 0) {
                        Capsule(style: .continuous)
                            .fill(Color.white.opacity(0.22))
                            .frame(width: 36, height: 4)
                            .padding(.top, 10)
                            .padding(.bottom, 14)

                        topBar
                            .padding(.horizontal, 22)
                    }
                    .contentShape(Rectangle())
                    .gesture(
                        DragGesture(minimumDistance: 24)
                            .onEnded { value in
                                if value.translation.height > 72 {
                                    dismiss()
                                }
                            }
                    )

                    Spacer(minLength: 16)

                    if let track {
                        ArtworkView(
                            urlString: track.thumbnailUrl,
                            titleSeed: track.title,
                            size: artSize,
                            cornerRadius: 20
                        )
                        .shadow(color: Color.black.opacity(0.55), radius: 30, y: 14)

                        Spacer(minLength: 20)

                        trackMetaRow(track)
                            .padding(.horizontal, 24)

                        NowPlayingScrubberView(
                            progress: player.progress,
                            fallbackDuration: track.resolvedDurationSecs
                        ) { target in
                            player.seek(to: target)
                        }
                        .padding(.horizontal, 24)
                        .padding(.top, 18)

                        transportRow
                            .padding(.top, 22)

                        Spacer(minLength: 20)

                        bottomUtilityBar
                            .padding(.horizontal, 24)
                            .padding(.bottom, max(geo.safeAreaInsets.bottom, 14) + 8)
                    } else {
                        Spacer()
                        Text("Nothing playing")
                            .font(.system(size: 16, weight: .medium))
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
        HStack {
            Button {
                dismiss()
            } label: {
                Image(systemName: "chevron.down")
                    .font(.system(size: 14, weight: .semibold))
                    .foregroundStyle(MuzakTheme.inkPrimary)
                    .frame(width: 36, height: 36)
                    .background(
                        Circle()
                            .fill(Color.white.opacity(0.08))
                            .overlay(Circle().strokeBorder(MuzakTheme.hairline, lineWidth: 1))
                    )
            }
            .buttonStyle(.plain)
            .accessibilityLabel("Dismiss Now Playing")

            Spacer()

            if !player.qualityLabel.isEmpty {
                Text(player.qualityLabel)
                    .font(.system(size: 12, weight: .medium, design: .monospaced))
                    .foregroundStyle(MuzakTheme.inkPrimary.opacity(0.82))
                    .padding(.horizontal, 13)
                    .frame(height: 28)
                    .background(
                        Capsule(style: .continuous)
                            .fill(Color.white.opacity(0.07))
                            .overlay(Capsule().strokeBorder(MuzakTheme.hairline, lineWidth: 1))
                    )
            }

            Spacer()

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
                    .font(.system(size: 14, weight: .semibold))
                    .foregroundStyle(MuzakTheme.inkPrimary)
                    .frame(width: 36, height: 36)
                    .background(
                        Circle()
                            .fill(Color.white.opacity(0.08))
                            .overlay(Circle().strokeBorder(MuzakTheme.hairline, lineWidth: 1))
                    )
            }
            .accessibilityLabel("More options")
        }
    }

    private func trackMetaRow(_ track: Track) -> some View {
        let isLiked = appState.isTrackLiked(track)
        return HStack(alignment: .center, spacing: 14) {
            VStack(alignment: .leading, spacing: 5) {
                Text(track.title)
                    .font(.system(size: 22, weight: .bold))
                    .foregroundStyle(MuzakTheme.inkPrimary)
                    .lineLimit(1)

                HStack(spacing: 4) {
                    Button {
                        appState.openArtist(for: track, dismissNowPlaying: true)
                    } label: {
                        Text(track.artist)
                            .font(.system(size: 14.5, weight: .medium))
                            .foregroundStyle(MuzakTheme.inkMuted)
                            .lineLimit(1)
                    }
                    .buttonStyle(.plain)
                    .disabled(track.artistBrowseId == nil)

                    if let album = track.album, !album.isEmpty {
                        Text("·")
                            .font(.system(size: 14.5, weight: .medium))
                            .foregroundStyle(MuzakTheme.inkSubtle)

                        Button {
                            appState.openAlbum(for: track, dismissNowPlaying: true)
                        } label: {
                            Text(album)
                                .font(.system(size: 14.5, weight: .medium))
                                .foregroundStyle(MuzakTheme.inkMuted)
                                .lineLimit(1)
                        }
                        .buttonStyle(.plain)
                        .disabled(track.albumBrowseId == nil)
                    }
                }
            }

            Spacer(minLength: 8)

            Button {
                appState.toggleLike(track)
            } label: {
                Image(systemName: isLiked ? "heart.fill" : "heart")
                    .font(.system(size: 16, weight: .semibold))
                    .foregroundStyle(isLiked ? MuzakTheme.accent : MuzakTheme.inkMuted)
                    .frame(width: 40, height: 40)
                    .background(
                        Circle()
                            .fill(isLiked ? MuzakTheme.tabActiveFill : MuzakTheme.surface)
                            .overlay(
                                Circle().strokeBorder(
                                    isLiked ? MuzakTheme.activeRowBorder : MuzakTheme.hairline,
                                    lineWidth: 1
                                )
                            )
                    )
            }
            .buttonStyle(.plain)
            .accessibilityLabel(isLiked ? "Remove Like" : "Like")
        }
    }

    private var transportRow: some View {
        HStack(spacing: 46) {
            Button {
                appState.playPrevious()
            } label: {
                Image(systemName: "backward.end.fill")
                    .font(.system(size: 26, weight: .semibold))
                    .foregroundStyle(MuzakTheme.inkPrimary)
                    .frame(width: 48, height: 48)
            }
            .buttonStyle(.plain)
            .accessibilityLabel("Previous Track")

            Button {
                player.togglePlayPause()
            } label: {
                ZStack {
                    Circle()
                        .fill(MuzakTheme.inkPrimary)
                        .frame(width: 68, height: 68)
                        .shadow(color: Color.black.opacity(0.35), radius: 14, y: 6)

                    if player.isBuffering {
                        ProgressView()
                            .tint(MuzakTheme.nowPlayingBg)
                    } else {
                        Image(systemName: player.isPlaying ? "pause.fill" : "play.fill")
                            .font(.system(size: 26, weight: .bold))
                            .foregroundStyle(MuzakTheme.nowPlayingBg)
                            .offset(x: player.isPlaying ? 0 : 2)
                    }
                }
            }
            .buttonStyle(.plain)
            .accessibilityLabel(player.isPlaying ? "Pause" : "Play")

            Button {
                appState.playNext()
            } label: {
                Image(systemName: "forward.end.fill")
                    .font(.system(size: 26, weight: .semibold))
                    .foregroundStyle(MuzakTheme.inkPrimary)
                    .frame(width: 48, height: 48)
            }
            .buttonStyle(.plain)
            .accessibilityLabel("Next Track")
        }
    }

    private var bottomUtilityBar: some View {
        HStack {
            Button {
                showEqSheet = true
            } label: {
                Image(systemName: "slider.vertical.3")
                    .font(.system(size: 16, weight: .semibold))
                    .foregroundStyle(appState.eqSettings.enabled ? MuzakTheme.accent : MuzakTheme.inkPrimary)
                    .frame(width: 44, height: 44)
                    .background(
                        Circle()
                            .fill(appState.eqSettings.enabled ? MuzakTheme.tabActiveFill : MuzakTheme.surface)
                            .overlay(
                                Circle().strokeBorder(
                                    appState.eqSettings.enabled ? MuzakTheme.activeRowBorder : MuzakTheme.hairline,
                                    lineWidth: 1
                                )
                            )
                    )
            }
            .buttonStyle(.plain)
            .accessibilityLabel("Equalizer")

            Spacer()

            AirPlayRoutePickerButton(
                routeName: player.activeRouteName,
                isActive: player.isExternalRouteActive
            )

            Spacer()

            Button {
                showQueueSheet = true
            } label: {
                Image(systemName: "list.bullet")
                    .font(.system(size: 16, weight: .semibold))
                    .foregroundStyle(MuzakTheme.inkPrimary)
                    .frame(width: 44, height: 44)
                    .background(
                        Circle()
                            .fill(MuzakTheme.surface)
                            .overlay(Circle().strokeBorder(MuzakTheme.hairline, lineWidth: 1))
                    )
            }
            .buttonStyle(.plain)
            .accessibilityLabel("Up Next Queue")
        }
    }
}

private struct NowPlayingScrubberView: View {
    @ObservedObject var progress: PlaybackProgress
    let fallbackDuration: Double
    let onSeek: (Double) -> Void

    @State private var isScrubbing = false
    @State private var scrubTime: Double = 0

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

                ZStack(alignment: .leading) {
                    Capsule(style: .continuous)
                        .fill(Color.white.opacity(0.14))
                        .frame(height: isScrubbing ? 6 : 4)

                    Capsule(style: .continuous)
                        .fill(MuzakTheme.inkPrimary)
                        .frame(width: fillWidth, height: isScrubbing ? 6 : 4)

                    if isScrubbing {
                        Circle()
                            .fill(MuzakTheme.inkPrimary)
                            .frame(width: 14, height: 14)
                            .offset(x: max(0, min(fillWidth - 7, width - 14)))
                    }
                }
                .frame(height: 24)
                .contentShape(Rectangle())
                .gesture(
                    DragGesture(minimumDistance: 0)
                        .onChanged { value in
                            let ratio = max(0, min(value.location.x / width, 1))
                            isScrubbing = true
                            scrubTime = ratio * duration
                        }
                        .onEnded { value in
                            let ratio = max(0, min(value.location.x / width, 1))
                            let target = ratio * duration
                            isScrubbing = false
                            onSeek(target)
                        }
                )
            }
            .frame(height: 24)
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

            HStack {
                Text(Track.formatSeconds(displayedTime))
                    .font(.system(size: 12, weight: .medium, design: .monospaced))
                    .foregroundStyle(MuzakTheme.inkMuted)

                Spacer()

                let remaining = max(0, duration - displayedTime)
                Text("-\(Track.formatSeconds(remaining))")
                    .font(.system(size: 12, weight: .medium, design: .monospaced))
                    .foregroundStyle(MuzakTheme.inkMuted)
            }
        }
    }
}
