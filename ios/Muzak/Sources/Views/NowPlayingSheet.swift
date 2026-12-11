import AVFoundation
import MediaPlayer
import SwiftUI

/// Now Playing (Paper "C · Now Playing"): a native sheet with "Playing from" and a more menu,
/// big artwork, then a raised floating panel ordered like the desktop player.
struct NowPlayingSheet: View {
    @EnvironmentObject private var appState: AppState
    @ObservedObject var player: AudioPlayerController
    @Environment(\.colorScheme) private var colorScheme

    @State private var showEqSheet = false
    @State private var showQueueSheet = false
    @State private var playlistTargetTrack: Track?

    /// Inset of the panel from the sheet's sides and bottom.
    static let panelInset: CGFloat = 12
    /// The sheet's corner radius as measured on iPhone 17 / iOS 27 (see report).
    static let sheetCornerRadius: CGFloat = 38
    /// Concentric with the sheet: its corner radius minus the panel inset.
    static let panelRadius: CGFloat = sheetCornerRadius - panelInset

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
            ZStack {
                MuzakTheme.nowPlayingBg.ignoresSafeArea()

                RadialGradient(
                    colors: [
                        ambientColor.opacity(colorScheme == .dark ? 0.30 : 0.16),
                        ambientColor.opacity(colorScheme == .dark ? 0.08 : 0.04),
                        Color.clear,
                    ],
                    center: UnitPoint(x: 0.5, y: 0.3),
                    startRadius: 0,
                    endRadius: geo.size.width * 0.9
                )
                .ignoresSafeArea()

                VStack(spacing: 0) {
                    topBar
                        .padding(.top, 22)
                        .padding(.horizontal, 16)

                    if let track {
                        artwork(track, in: geo.size)
                            .frame(maxWidth: .infinity, maxHeight: .infinity)

                        NowPlayingPanel(
                            player: player,
                            track: track,
                            onShowEq: { showEqSheet = true },
                            onShowQueue: { showQueueSheet = true }
                        )
                        .padding(.horizontal, Self.panelInset)
                        .padding(.bottom, max(Self.panelInset, geo.safeAreaInsets.bottom - 4))
                    } else {
                        Spacer()
                        Text("Nothing playing")
                            .font(.body.weight(.medium))
                            .foregroundStyle(MuzakTheme.inkMuted)
                        Spacer()
                    }
                }
                .ignoresSafeArea(edges: .bottom)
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

    private func artwork(_ track: Track, in size: CGSize) -> some View {
        // Board: 321pt art at a 36pt side inset on a 393pt-wide screen.
        let artSize = max(120, min(size.width - 72, size.height * 0.42, 420))
        return ArtworkView(
            urlString: track.thumbnailUrl,
            titleSeed: track.title,
            size: artSize,
            cornerRadius: 12
        )
        .shadow(
            color: Color.black.opacity(colorScheme == .dark ? 0.5 : 0.16),
            radius: 20,
            y: 18
        )
        .padding(.vertical, 20)
    }

    private var topBar: some View {
        HStack(spacing: 8) {
            Color.clear
                .frame(width: 32, height: 32)
                .accessibilityHidden(true)

            Spacer(minLength: 8)

            VStack(spacing: 1) {
                Text("PLAYING FROM")
                    .font(.caption2.weight(.semibold))
                    .tracking(0.9)
                    .foregroundStyle(MuzakTheme.inkSubtle)
                    .lineLimit(1)

                Text(playingFromLabel)
                    .font(.footnote.weight(.semibold))
                    .foregroundStyle(MuzakTheme.inkPrimary)
                    .lineLimit(1)
            }
            .multilineTextAlignment(.center)
            .accessibilityElement(children: .combine)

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
                    .font(.subheadline.weight(.bold))
                    .foregroundStyle(MuzakTheme.inkPrimary)
                    .frame(width: 32, height: 32)
                    .background(Circle().fill(MuzakTheme.quietFill))
                    .frame(width: 44, height: 44)
                    .contentShape(Rectangle())
            }
            .padding(.trailing, -6)
            .accessibilityLabel("More options")
        }
    }
}

// MARK: - Panel

/// The raised floating panel: title/artist + heart; transport; scrubber; EQ, queue, AirPlay, volume.
private struct NowPlayingPanel: View {
    @EnvironmentObject private var appState: AppState
    @ObservedObject var player: AudioPlayerController
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    let track: Track
    let onShowEq: () -> Void
    let onShowQueue: () -> Void

    var body: some View {
        VStack(spacing: 0) {
            metaRow
                .padding(.bottom, 18)

            transportRow
                .padding(.horizontal, 4)
                .padding(.bottom, 14)

            NowPlayingScrubberView(
                progress: player.progress,
                fallbackDuration: track.resolvedDurationSecs
            ) { target in
                player.seek(to: target)
            }
            .padding(.bottom, 12)

            utilityRow
        }
        .padding(.top, 20)
        .padding(.horizontal, 20)
        .padding(.bottom, 14)
        .muzakRaisedPanel(cornerRadius: NowPlayingSheet.panelRadius)
    }

    private var metaRow: some View {
        let isLiked = appState.isTrackLiked(track)
        return HStack(alignment: .center, spacing: 12) {
            VStack(alignment: .leading, spacing: 2) {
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
                .buttonStyle(.plain)
                .disabled(track.artistBrowseId == nil)
            }
            .frame(maxWidth: .infinity, alignment: .leading)

            Button {
                appState.toggleLike(track)
            } label: {
                Image(systemName: isLiked ? "heart.fill" : "heart")
                    .font(.title3.weight(.semibold))
                    .foregroundStyle(isLiked ? MuzakTheme.ember : MuzakTheme.inkMuted)
                    .frame(width: 44, height: 44)
                    .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .sensoryFeedback(.impact(weight: .light), trigger: isLiked)
            .accessibilityLabel(isLiked ? "Remove Like" : "Like")
        }
    }

    private var transportRow: some View {
        let isRepeatActive = appState.repeatMode != .off

        return HStack(alignment: .center, spacing: 0) {
            toggleButton(
                systemImage: "shuffle",
                isOn: appState.isShuffled,
                label: "Shuffle"
            ) {
                appState.toggleShuffle()
            }
            .sensoryFeedback(.selection, trigger: appState.isShuffled)

            Spacer(minLength: 4)

            transportButton(systemImage: "backward.fill", label: "Previous Track") {
                appState.playPrevious()
            }

            Spacer(minLength: 4)

            Button {
                player.togglePlayPause()
            } label: {
                ZStack {
                    Circle().fill(MuzakTheme.inkPrimary)
                    if player.isBuffering {
                        ProgressView()
                            .tint(MuzakTheme.inkInverse)
                    } else {
                        Image(systemName: player.isPlaying ? "pause.fill" : "play.fill")
                            .font(.title2.weight(.bold))
                            .foregroundStyle(MuzakTheme.inkInverse)
                            .contentTransition(reduceMotion ? .identity : .symbolEffect(.replace))
                    }
                }
                .frame(width: 60, height: 60)
                .contentShape(Circle())
            }
            .buttonStyle(.plain)
            .accessibilityLabel(player.isPlaying ? "Pause" : "Play")

            Spacer(minLength: 4)

            transportButton(systemImage: "forward.fill", label: "Next Track") {
                appState.playNext()
            }

            Spacer(minLength: 4)

            toggleButton(
                systemImage: appState.repeatMode == .one ? "repeat.1" : "repeat",
                isOn: isRepeatActive,
                label: "Repeat",
                value: repeatAccessibilityValue
            ) {
                appState.cycleRepeatMode()
            }
            .sensoryFeedback(.selection, trigger: appState.repeatMode)
        }
    }

    private func transportButton(systemImage: String, label: String, action: @escaping () -> Void) -> some View {
        Button(action: action) {
            Image(systemName: systemImage)
                .font(.title2.weight(.semibold))
                .foregroundStyle(MuzakTheme.inkPrimary)
                .frame(width: 48, height: 56)
                .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .accessibilityLabel(label)
    }

    private func toggleButton(
        systemImage: String,
        isOn: Bool,
        label: String,
        value: String? = nil,
        action: @escaping () -> Void
    ) -> some View {
        Button(action: action) {
            Image(systemName: systemImage)
                .font(.body.weight(.semibold))
                .foregroundStyle(isOn ? MuzakTheme.inkPrimary : MuzakTheme.inkMuted)
                .frame(width: 48, height: 56)
                .overlay(alignment: .bottom) {
                    Circle()
                        .fill(isOn ? MuzakTheme.inkPrimary : Color.clear)
                        .frame(width: 4, height: 4)
                        .padding(.bottom, 8)
                }
                .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .accessibilityLabel(label)
        .accessibilityValue(value ?? (isOn ? "On" : "Off"))
    }

    private var repeatAccessibilityValue: String {
        switch appState.repeatMode {
        case .off: "Off"
        case .all: "All"
        case .one: "One"
        }
    }

    private var utilityRow: some View {
        HStack(alignment: .center, spacing: 4) {
            Button(action: onShowEq) {
                Image(systemName: "slider.horizontal.3")
                    .font(.body.weight(.medium))
                    .foregroundStyle(appState.eqSettings.enabled ? MuzakTheme.inkPrimary : MuzakTheme.inkMuted)
                    .frame(width: 40, height: 40)
                    .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .accessibilityLabel("Equalizer")
            .accessibilityValue(appState.eqSettings.enabled ? "Enabled" : "Disabled")

            Button(action: onShowQueue) {
                Image(systemName: "list.bullet")
                    .font(.body.weight(.medium))
                    .foregroundStyle(MuzakTheme.inkMuted)
                    .frame(width: 40, height: 40)
                    .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .accessibilityLabel("Up Next Queue")

            AirPlayRoutePickerButton(
                routeName: player.activeRouteName,
                isActive: player.isExternalRouteActive,
                style: .compact
            )

            Spacer(minLength: 8)

            SystemVolumeBar()
                .frame(width: 112)
        }
        .padding(.leading, -8)
    }
}

// MARK: - Volume

/// The system output volume as a quiet 4pt bar. A hidden MPVolumeView carries the actual
/// volume changes (and suppresses the system HUD while Now Playing is open).
private struct SystemVolumeBar: View {
    @StateObject private var volume = SystemVolumeModel()
    @State private var isDragging = false

    var body: some View {
        HStack(spacing: 8) {
            Image(systemName: volume.level <= 0.001 ? "speaker.slash.fill" : "speaker.wave.1.fill")
                .font(.footnote.weight(.medium))
                .foregroundStyle(MuzakTheme.inkMuted)
                .frame(width: 18)
                .accessibilityHidden(true)

            GeometryReader { geo in
                let width = max(geo.size.width, 1)
                let fraction = CGFloat(min(max(volume.level, 0), 1))
                ZStack(alignment: .leading) {
                    Capsule(style: .continuous)
                        .fill(MuzakTheme.trackFill)
                    Capsule(style: .continuous)
                        .fill(MuzakTheme.inkPrimary)
                        .frame(width: width * fraction)
                }
                .frame(height: isDragging ? 6 : 4)
                .frame(maxHeight: .infinity)
                .contentShape(Rectangle())
                .gesture(
                    DragGesture(minimumDistance: 0)
                        .onChanged { value in
                            isDragging = true
                            volume.set(Float(min(max(value.location.x / width, 0), 1)))
                        }
                        .onEnded { _ in
                            isDragging = false
                        }
                )
            }
            .frame(height: 28)
            .background(HiddenSystemVolumeView(model: volume).frame(width: 1, height: 1))
        }
        .accessibilityElement()
        .accessibilityLabel("Volume")
        .accessibilityValue("\(Int((volume.level * 100).rounded())) percent")
        .accessibilityAdjustableAction { direction in
            switch direction {
            case .increment:
                volume.set(min(volume.level + 0.0625, 1))
            case .decrement:
                volume.set(max(volume.level - 0.0625, 0))
            @unknown default:
                break
            }
        }
    }
}

@MainActor
private final class SystemVolumeModel: ObservableObject {
    @Published private(set) var level: Float
    weak var slider: UISlider?
    private var observation: NSKeyValueObservation?

    init() {
        level = AVAudioSession.sharedInstance().outputVolume
        observation = AVAudioSession.sharedInstance().observe(\.outputVolume, options: [.new]) { [weak self] _, change in
            guard let newValue = change.newValue else { return }
            Task { @MainActor [weak self] in
                self?.level = newValue
            }
        }
    }

    func set(_ newValue: Float) {
        level = newValue
        slider?.setValue(newValue, animated: false)
        slider?.sendActions(for: .valueChanged)
    }
}

private struct HiddenSystemVolumeView: UIViewRepresentable {
    let model: SystemVolumeModel

    func makeUIView(context: Context) -> MPVolumeView {
        let view = MPVolumeView(frame: CGRect(x: 0, y: 0, width: 1, height: 1))
        view.alpha = 0.001
        view.isUserInteractionEnabled = false
        view.accessibilityElementsHidden = true
        return view
    }

    func updateUIView(_ uiView: MPVolumeView, context: Context) {
        guard model.slider == nil else { return }
        DispatchQueue.main.async {
            model.slider = uiView.subviews.compactMap { $0 as? UISlider }.first
        }
    }
}

// MARK: - Scrubber

/// Elapsed · 4pt bar · total. Drags are relative to where the grab started; a tap seeks.
private struct NowPlayingScrubberView: View {
    private enum ScrubBoundary: Equatable {
        case none
        case start
        case end
    }

    @ObservedObject var progress: PlaybackProgress
    let fallbackDuration: Double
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
        HStack(spacing: 10) {
            Text(Track.formatSeconds(displayedTime))
                .font(.muzakTime)
                .foregroundStyle(MuzakTheme.inkMuted)
                .frame(minWidth: 32, alignment: .leading)
                .accessibilityHidden(true)

            GeometryReader { geo in
                let width = max(geo.size.width, 1)
                let fillWidth = max(0, min(width * fraction, width))
                let trackHeight: CGFloat = isScrubbing ? 7 : 4

                ZStack(alignment: .leading) {
                    Capsule(style: .continuous)
                        .fill(MuzakTheme.trackFill)
                        .frame(height: trackHeight)

                    Capsule(style: .continuous)
                        .fill(MuzakTheme.inkPrimary)
                        .frame(width: fillWidth, height: trackHeight)
                }
                .animation(reduceMotion ? nil : .spring(response: 0.25, dampingFraction: 0.9), value: isScrubbing)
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

            Text(Track.formatSeconds(duration))
                .font(.muzakTime)
                .foregroundStyle(MuzakTheme.inkMuted)
                .frame(minWidth: 32, alignment: .trailing)
                .accessibilityHidden(true)
        }
    }
}
