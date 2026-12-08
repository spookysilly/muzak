import AVFoundation
import Foundation
import MediaPlayer
import UIKit
import os

private final class SpotifyAudioRingState: @unchecked Sendable {
    private let capacity: Int = 44_100 * 2 * 4
    private let buffer: UnsafeMutablePointer<Float>
    private let lockPtr: UnsafeMutablePointer<os_unfair_lock_s>

    private var readIndex: Int = 0
    private var writeIndex: Int = 0
    private var count: Int = 0
    private var _isPaused: Bool = true
    private var _isActive: Bool = false
    private var _producerReachedEof: Bool = false
    private var _didReachEnd: Bool = false
    private var _didEncounterError: Bool = false
    private var _basePositionSecs: Double = 0
    private var _renderedFrames: Int64 = 0
    private var _generation: UInt64 = 0
    private let sampleRate: Double = 44_100

    init() {
        self.buffer = UnsafeMutablePointer<Float>.allocate(capacity: capacity)
        self.buffer.initialize(repeating: 0, count: capacity)
        self.lockPtr = UnsafeMutablePointer<os_unfair_lock_s>.allocate(capacity: 1)
        self.lockPtr.initialize(to: os_unfair_lock_s())
    }

    deinit {
        buffer.deallocate()
        lockPtr.deallocate()
    }

    var isActive: Bool {
        os_unfair_lock_lock(lockPtr)
        let active = _isActive
        os_unfair_lock_unlock(lockPtr)
        return active
    }

    var isPlaying: Bool {
        os_unfair_lock_lock(lockPtr)
        let playing = _isActive && !_isPaused
        os_unfair_lock_unlock(lockPtr)
        return playing
    }

    func resetForStart(startPositionSecs: Double) -> UInt64 {
        os_unfair_lock_lock(lockPtr)
        _generation &+= 1
        let gen = _generation
        readIndex = 0
        writeIndex = 0
        count = 0
        _basePositionSecs = startPositionSecs
        _renderedFrames = 0
        _isPaused = false
        _isActive = true
        _producerReachedEof = false
        _didReachEnd = false
        _didEncounterError = false
        os_unfair_lock_unlock(lockPtr)
        return gen
    }

    func resetForSeek(to seconds: Double) -> UInt64 {
        os_unfair_lock_lock(lockPtr)
        _generation &+= 1
        let gen = _generation
        readIndex = 0
        writeIndex = 0
        count = 0
        _basePositionSecs = seconds
        _renderedFrames = 0
        _isActive = true
        _producerReachedEof = false
        _didReachEnd = false
        _didEncounterError = false
        os_unfair_lock_unlock(lockPtr)
        return gen
    }

    func setPaused(_ paused: Bool) {
        os_unfair_lock_lock(lockPtr)
        _isPaused = paused
        os_unfair_lock_unlock(lockPtr)
    }

    func deactivate() {
        os_unfair_lock_lock(lockPtr)
        _generation &+= 1
        _isActive = false
        _isPaused = true
        _producerReachedEof = false
        readIndex = 0
        writeIndex = 0
        count = 0
        os_unfair_lock_unlock(lockPtr)
    }

    func statusSnapshot() -> (positionSecs: Double, didReachEnd: Bool, didEncounterError: Bool, isActive: Bool) {
        os_unfair_lock_lock(lockPtr)
        let pos = _basePositionSecs + Double(_renderedFrames) / sampleRate
        let ended = _didReachEnd
        let errored = _didEncounterError
        let active = _isActive
        os_unfair_lock_unlock(lockPtr)
        return (pos, ended, errored, active)
    }

    func producerSnapshot(for expectedGeneration: UInt64) -> (shouldContinue: Bool, isPaused: Bool, freeSamples: Int) {
        os_unfair_lock_lock(lockPtr)
        let shouldContinue = _isActive && _generation == expectedGeneration && !_producerReachedEof && !_didEncounterError
        let paused = _isPaused
        let freeSamples = capacity - count
        os_unfair_lock_unlock(lockPtr)
        return (shouldContinue, paused, freeSamples)
    }

    func write(samples: UnsafePointer<Float>, sampleCount: Int, expectedGeneration: UInt64) {
        guard sampleCount > 0 else { return }
        os_unfair_lock_lock(lockPtr)
        defer { os_unfair_lock_unlock(lockPtr) }
        guard _isActive && _generation == expectedGeneration else { return }

        let availableSpace = capacity - count
        let toWrite = min(sampleCount, availableSpace) & ~1
        guard toWrite > 0 else { return }

        let firstChunk = min(toWrite, capacity - writeIndex)
        buffer.advanced(by: writeIndex).update(from: samples, count: firstChunk)
        let remaining = toWrite - firstChunk
        if remaining > 0 {
            buffer.update(from: samples.advanced(by: firstChunk), count: remaining)
        }
        writeIndex = (writeIndex + toWrite) % capacity
        count += toWrite
    }

    func markProducerEof(expectedGeneration: UInt64) {
        os_unfair_lock_lock(lockPtr)
        if _generation == expectedGeneration && _isActive {
            _producerReachedEof = true
            if count < 2 {
                _didReachEnd = true
                _isActive = false
            }
        }
        os_unfair_lock_unlock(lockPtr)
    }

    func markProducerError(expectedGeneration: UInt64) {
        os_unfair_lock_lock(lockPtr)
        if _generation == expectedGeneration && _isActive {
            _didEncounterError = true
            _isActive = false
            readIndex = 0
            writeIndex = 0
            count = 0
        }
        os_unfair_lock_unlock(lockPtr)
    }

    // CoreAudio RT-safe render helper: non-blocking try-lock, zero allocations, zero FFI/ObjC calls.
    func tryRender(into abl: UnsafeMutableAudioBufferListPointer, frames: Int) -> Bool {
        guard os_unfair_lock_trylock(lockPtr) else {
            return false
        }
        defer { os_unfair_lock_unlock(lockPtr) }

        guard _isActive && !_isPaused else {
            return false
        }

        let availableFrames = count / 2
        if availableFrames == 0 {
            if _producerReachedEof {
                _didReachEnd = true
                _isActive = false
            }
            return false
        }

        let readFrames = min(availableFrames, frames)
        var idx = readIndex

        if abl.count >= 2,
           let left = abl[0].mData?.assumingMemoryBound(to: Float.self),
           let right = abl[1].mData?.assumingMemoryBound(to: Float.self) {
            for f in 0..<readFrames {
                left[f] = buffer[idx]
                right[f] = buffer[idx + 1]
                idx += 2
                if idx >= capacity {
                    idx = 0
                }
            }
            if readFrames < frames {
                for f in readFrames..<frames {
                    left[f] = 0
                    right[f] = 0
                }
            }
        } else if let mono = abl.first?.mData?.assumingMemoryBound(to: Float.self) {
            for f in 0..<readFrames {
                mono[f] = 0.5 * (buffer[idx] + buffer[idx + 1])
                idx += 2
                if idx >= capacity {
                    idx = 0
                }
            }
            if readFrames < frames {
                for f in readFrames..<frames {
                    mono[f] = 0
                }
            }
        }

        readIndex = idx
        count -= readFrames * 2
        _renderedFrames += Int64(readFrames)

        if count < 2 && _producerReachedEof {
            _didReachEnd = true
            _isActive = false
        }
        return true
    }
}

private final class SpotifyPcmEngine {
    private let engine = AVAudioEngine()
    private let eqNode = AVAudioUnitEQ(numberOfBands: EqSettings.bandCount)
    private var sourceNode: AVAudioSourceNode?
    private let format: AVAudioFormat
    private let ringState = SpotifyAudioRingState()
    private let engineLock = NSLock()
    private let pumpQueue = DispatchQueue(label: "open.muzak.spotify-pcm-pump", qos: .userInteractive)
    private var configChangeObserver: NSObjectProtocol?

    init() {
        self.format = AVAudioFormat(standardFormatWithSampleRate: 44_100, channels: 2)!
        configureEqBands(EqSettings())

        configChangeObserver = NotificationCenter.default.addObserver(
            forName: .AVAudioEngineConfigurationChange,
            object: engine,
            queue: nil
        ) { [weak self] _ in
            self?.handleConfigurationChange()
        }
    }

    deinit {
        if let configChangeObserver {
            NotificationCenter.default.removeObserver(configChangeObserver)
        }
        stop()
    }

    func statusSnapshot() -> (positionSecs: Double, didReachEnd: Bool, didEncounterError: Bool, isActive: Bool) {
        ringState.statusSnapshot()
    }

    func applyEq(_ settings: EqSettings) {
        engineLock.lock()
        configureEqBands(settings)
        engineLock.unlock()
    }

    private func configureEqBands(_ settings: EqSettings) {
        eqNode.bypass = !settings.enabled
        eqNode.globalGain = settings.enabled ? settings.preampDb : 0
        for index in 0..<min(eqNode.bands.count, EqSettings.bandCount) {
            let band = eqNode.bands[index]
            band.filterType = .parametric
            band.frequency = EqSettings.frequenciesHz[index]
            band.bandwidth = 1.0
            band.gain = settings.enabled ? settings.bands[index] : 0
            band.bypass = !settings.enabled
        }
    }

    func start(startPositionSecs: Double, eq: EqSettings, startPaused: Bool = false) throws {
        stop()

        let generation = ringState.resetForStart(startPositionSecs: startPositionSecs)
        if startPaused {
            ringState.setPaused(true)
            MuzakCoreBridge.shared.spotifySetPaused(true)
        }
        let ring = self.ringState

        engineLock.lock()
        defer { engineLock.unlock() }

        configureEqBands(eq)

        let node = AVAudioSourceNode(format: format) { _, _, frameCount, audioBufferList -> OSStatus in
            let abl = UnsafeMutableAudioBufferListPointer(audioBufferList)
            let frames = Int(frameCount)
            if !ring.tryRender(into: abl, frames: frames) {
                SpotifyPcmEngine.zeroFill(abl, frames: frames)
            }
            return noErr
        }

        sourceNode = node
        attachAndConnectLocked(node: node)

        if !startPaused {
            engine.prepare()
            try engine.start()
        }

        startPump(for: generation)
    }

    func resume() throws {
        engineLock.lock()
        defer { engineLock.unlock() }

        guard ringState.isActive, let node = sourceNode else { return }
        ringState.setPaused(false)
        MuzakCoreBridge.shared.spotifySetPaused(false)
        if !engine.isRunning {
            attachAndConnectLocked(node: node)
            engine.prepare()
            do {
                try engine.start()
            } catch {
                ringState.setPaused(true)
                MuzakCoreBridge.shared.spotifySetPaused(true)
                throw error
            }
        }
    }

    func ensureEngineRunning() throws {
        engineLock.lock()
        defer { engineLock.unlock() }

        guard ringState.isActive, let node = sourceNode else { return }
        if !engine.isRunning {
            attachAndConnectLocked(node: node)
            engine.prepare()
            try engine.start()
        }
    }

    func pauseEngineIfRunning() {
        engineLock.lock()
        defer { engineLock.unlock() }
        if engine.isRunning {
            engine.pause()
        }
    }

    func setPaused(_ paused: Bool) {
        ringState.setPaused(paused)
        MuzakCoreBridge.shared.spotifySetPaused(paused)
    }

    func seek(to seconds: Double) {
        let clamped = max(0, seconds)
        let ms = UInt32(min(clamped * 1000.0, Double(UInt32.max)))
        _ = ringState.resetForSeek(to: clamped)
        _ = MuzakCoreBridge.shared.spotifySeek(positionMs: ms)
        let newGen = ringState.resetForSeek(to: clamped)
        startPump(for: newGen)
    }

    func stop() {
        ringState.deactivate()

        engineLock.lock()
        if engine.isRunning {
            engine.stop()
        }
        if let node = sourceNode {
            engine.detach(node)
            sourceNode = nil
        }
        if eqNode.engine != nil {
            engine.detach(eqNode)
        }
        engineLock.unlock()

        MuzakCoreBridge.shared.spotifyStop()
    }

    private func attachAndConnectLocked(node: AVAudioSourceNode) {
        if node.engine == nil {
            engine.attach(node)
        }
        if eqNode.engine == nil {
            engine.attach(eqNode)
        }
        engine.connect(node, to: eqNode, format: format)
        engine.connect(eqNode, to: engine.mainMixerNode, format: format)
    }

    private func handleConfigurationChange() {
        engineLock.lock()
        defer { engineLock.unlock() }

        guard ringState.isActive, let node = sourceNode else { return }
        attachAndConnectLocked(node: node)
        if ringState.isPlaying && !engine.isRunning {
            engine.prepare()
            try? engine.start()
        }
    }

    private func startPump(for generation: UInt64) {
        let ring = self.ringState
        pumpQueue.async {
            let chunkCapacity = 4_096
            var scratch = [Float](repeating: 0, count: chunkCapacity)

            while true {
                let state = ring.producerSnapshot(for: generation)
                if !state.shouldContinue {
                    break
                }
                if state.isPaused || state.freeSamples < 1_024 {
                    usleep(5_000)
                    continue
                }

                let maxSamples = min(chunkCapacity, state.freeSamples) & ~1
                if maxSamples <= 0 {
                    usleep(4_000)
                    continue
                }

                let readResult: Int32 = scratch.withUnsafeMutableBufferPointer { buf in
                    guard let base = buf.baseAddress else { return 0 }
                    return MuzakCoreBridge.shared.spotifyReadPcm(into: base, maxSamples: maxSamples)
                }

                if readResult > 0 {
                    scratch.withUnsafeBufferPointer { buf in
                        guard let base = buf.baseAddress else { return }
                        ring.write(samples: base, sampleCount: Int(readResult), expectedGeneration: generation)
                    }
                } else if readResult == 0 {
                    usleep(4_000)
                } else if readResult == -1 {
                    ring.markProducerEof(expectedGeneration: generation)
                    break
                } else {
                    ring.markProducerError(expectedGeneration: generation)
                    break
                }
            }
        }
    }

    private static func zeroFill(_ abl: UnsafeMutableAudioBufferListPointer, frames: Int) {
        for buf in abl {
            if let ptr = buf.mData?.assumingMemoryBound(to: Float.self) {
                ptr.initialize(repeating: 0, count: frames)
            }
        }
    }
}

@MainActor
final class PlaybackProgress: ObservableObject {
    @Published var currentTime: Double = 0
    @Published var duration: Double = 0

    var fraction: Double {
        guard duration > 0 else { return 0 }
        return min(max(currentTime / duration, 0), 1)
    }
}

@MainActor
final class AudioPlayerController: ObservableObject {
    let progress = PlaybackProgress()

    @Published var isPlaying: Bool = false
    @Published var isBuffering: Bool = false
    @Published var qualityLabel: String = ""
    @Published var activeRouteName: String = "AirPlay"
    @Published var isExternalRouteActive: Bool = false
    @Published var playbackError: String?

    var currentTime: Double {
        get { progress.currentTime }
        set {
            if (newValue == 0 && progress.currentTime != 0) || abs(progress.currentTime - newValue) > 0.005 {
                progress.currentTime = newValue
            }
        }
    }

    var duration: Double {
        get { progress.duration }
        set {
            if (newValue == 0 && progress.duration != 0) || abs(progress.duration - newValue) > 0.005 {
                progress.duration = newValue
            }
        }
    }

    var onTrackEnded: (() -> Void)?
    var onNextCommand: (() -> Void)?
    var onPreviousCommand: (() -> Void)?
    var onPlaybackError: ((String) -> Void)?

    private enum Backend {
        case none
        case http
        case spotifyPcm
        case demo
    }

    private struct ActiveHttpContext {
        let generation: UInt64
        let attemptId: UInt64
        let expectedDuration: Double?
        let isHls: Bool
    }

    private struct PrewarmedHttpItem {
        let videoId: String
        let quality: AudioQuality
        let qualityBadge: String
        let streamUrl: String
        let item: AVPlayerItem
        let loadTask: Task<Void, Never>
    }

    private var backend: Backend = .none
    private var avPlayer: AVPlayer
    private var activeHttpContext: ActiveHttpContext?
    private var prewarmedItem: PrewarmedHttpItem?
    private var pendingFreshResolve: (() -> Void)?
    private var pendingAutoplay: Bool = true
    private var isPreparingIncomingTrack: Bool = false
    private var isAutoAdvancing: Bool = false
    private var isAudioSessionActive: Bool = false
    private var isActivelyPreparingToPlay: Bool { isPreparingIncomingTrack && pendingAutoplay }
    private var timeObserverToken: Any?
    private var itemStatusObservation: NSKeyValueObservation?
    private var endObserver: NSObjectProtocol?
    private var failedToEndObserver: NSObjectProtocol?
    private var routeObserver: NSObjectProtocol?
    private var interruptionObserver: NSObjectProtocol?
    private var secondaryAudioHintObserver: NSObjectProtocol?
    private var mediaServicesResetObserver: NSObjectProtocol?
    private var remoteCommandTokens: [(MPRemoteCommand, Any)] = []
    private var pollTimer: Timer?
    private let spotifyEngine = SpotifyPcmEngine()
    private var currentTrack: Track?
    private var currentEq: EqSettings = EqSettings()
    private var voiceSettings = VoiceInterruptionSettings()
    private var wasPlayingBeforeInterruption: Bool = false
    private var isInterrupted: Bool = false
    private var wasPausedBySecondaryDuck: Bool = false
    private var interruptionResumeRetryTask: Task<Void, Never>?
    private var volumeFadeTask: Task<Void, Never>?
    private var sessionDeactivationTask: Task<Void, Never>?
    private var sessionDeactivationGeneration: UInt64 = 0
    private var nowPlayingArtwork: MPMediaItemArtwork?
    private var artworkTrackKey: String?
    private var artworkGeneration: UInt64 = 0
    private var artworkLoadTask: Task<Void, Never>?
    private var loadGeneration: UInt64 = 0
    private var httpAttemptId: UInt64 = 0
    private var lastReportedNowPlayingDuration: Double = 0

    private static func makeAVPlayer() -> AVPlayer {
        let player = AVPlayer()
        player.automaticallyWaitsToMinimizeStalling = true
        player.allowsExternalPlayback = false
        return player
    }

    init() {
        self.avPlayer = Self.makeAVPlayer()

        configureAudioSessionCategory()
        configureRemoteCommands()
        observeAudioSessionNotifications()
        installPeriodicTimeObserver()
        refreshRouteInfo()

        if DemoData.isDemoMode {
            isExternalRouteActive = true
            activeRouteName = "Home · 3 Speakers"
        }
    }

    deinit {
        artworkLoadTask?.cancel()
        prewarmedItem?.loadTask.cancel()
        interruptionResumeRetryTask?.cancel()
        volumeFadeTask?.cancel()
        sessionDeactivationTask?.cancel()
        itemStatusObservation?.invalidate()
        if let token = timeObserverToken {
            avPlayer.removeTimeObserver(token)
        }
        if let endObserver {
            NotificationCenter.default.removeObserver(endObserver)
        }
        if let failedToEndObserver {
            NotificationCenter.default.removeObserver(failedToEndObserver)
        }
        if let routeObserver {
            NotificationCenter.default.removeObserver(routeObserver)
        }
        if let interruptionObserver {
            NotificationCenter.default.removeObserver(interruptionObserver)
        }
        if let secondaryAudioHintObserver {
            NotificationCenter.default.removeObserver(secondaryAudioHintObserver)
        }
        if let mediaServicesResetObserver {
            NotificationCenter.default.removeObserver(mediaServicesResetObserver)
        }
        for (command, token) in remoteCommandTokens {
            command.removeTarget(token)
        }
        pollTimer?.invalidate()
    }

    private func applyAudioSessionCategory(to session: AVAudioSession) throws {
        if voiceSettings.shouldMixWithOthers {
            try session.setCategory(.playback, mode: .default, policy: .default, options: [.mixWithOthers])
        } else {
            try session.setCategory(.playback, mode: .default, policy: .longFormAudio, options: [])
        }
        try? session.setSupportsMultichannelContent(true)
        try? session.setPrefersNoInterruptionsFromSystemAlerts(voiceSettings.shouldIgnoreSystemAlerts)
    }

    func configureAudioSessionCategory() {
        let session = AVAudioSession.sharedInstance()
        do {
            try applyAudioSessionCategory(to: session)
        } catch {
            playbackError = error.localizedDescription
        }
    }

    private func cancelPendingSessionDeactivation() {
        sessionDeactivationGeneration &+= 1
        sessionDeactivationTask?.cancel()
        sessionDeactivationTask = nil
    }

    private func activateAudioSessionThrowing() throws {
        cancelPendingSessionDeactivation()
        let session = AVAudioSession.sharedInstance()
        try applyAudioSessionCategory(to: session)
        try session.setActive(true)
        isAudioSessionActive = true
    }

    func activateAudioSession(force: Bool = false) {
        cancelPendingSessionDeactivation()
        guard force || !isAudioSessionActive else { return }
        do {
            try activateAudioSessionThrowing()
        } catch {
            playbackError = error.localizedDescription
        }
    }

    private func deactivateAudioSessionNow(allowBusyRetry: Bool = true) {
        cancelPendingSessionDeactivation()
        guard !isPlaying && !isActivelyPreparingToPlay else { return }
        if backend == .spotifyPcm {
            spotifyEngine.pauseEngineIfRunning()
        }
        guard !isInterrupted && isAudioSessionActive else { return }
        do {
            try AVAudioSession.sharedInstance().setActive(false, options: .notifyOthersOnDeactivation)
            isAudioSessionActive = false
        } catch {
            if allowBusyRetry {
                scheduleSessionDeactivationAfterPause(delaySeconds: 0.3, allowBusyRetry: false)
            }
        }
    }

    private func scheduleSessionDeactivationAfterPause(delaySeconds: Double = 3.0, allowBusyRetry: Bool = true) {
        cancelPendingSessionDeactivation()
        guard backend != .demo else { return }
        let generation = sessionDeactivationGeneration
        let delayNs = UInt64(max(delaySeconds, 0) * 1_000_000_000)
        sessionDeactivationTask = Task { @MainActor [weak self] in
            try? await Task.sleep(nanoseconds: delayNs)
            guard let self,
                  !Task.isCancelled,
                  self.sessionDeactivationGeneration == generation,
                  !self.isPlaying,
                  !self.isBuffering,
                  !self.isActivelyPreparingToPlay,
                  !self.isInterrupted else { return }
            self.sessionDeactivationTask = nil
            self.deactivateAudioSessionNow(allowBusyRetry: allowBusyRetry)
        }
    }

    func applyVoiceInterruptionSettings(_ settings: VoiceInterruptionSettings) {
        let didToggleMix = voiceSettings.shouldMixWithOthers != settings.shouldMixWithOthers
        voiceSettings = settings
        let clearedSecondaryDuckPause = settings.duckBehavior == .keepPlaying && wasPausedBySecondaryDuck
        if clearedSecondaryDuckPause {
            wasPausedBySecondaryDuck = false
        }
        configureAudioSessionCategory()
        if didToggleMix {
            if isPlaying && backend != .demo {
                do {
                    cancelPendingSessionDeactivation()
                    try AVAudioSession.sharedInstance().setActive(true)
                    isAudioSessionActive = true
                    if backend == .spotifyPcm {
                        try? spotifyEngine.ensureEngineRunning()
                    }
                    updateNowPlayingInfo()
                } catch {
                    playbackError = error.localizedDescription
                }
            } else if !isInterrupted && !isPlaying && !isActivelyPreparingToPlay && isAudioSessionActive {
                deactivateAudioSessionNow()
            }
        } else if clearedSecondaryDuckPause
            && !isPlaying
            && !isActivelyPreparingToPlay
            && !isInterrupted
            && isAudioSessionActive {
            scheduleSessionDeactivationAfterPause(delaySeconds: 3.0)
        }
    }

    func applyEq(_ settings: EqSettings) {
        currentEq = settings
        spotifyEngine.applyEq(settings)
    }

    func prepareForIncomingTrack(_ track: Track) {
        let wasActivelyPlaying = (isPlaying && !isPreparingIncomingTrack && backend != .none && backend != .demo) || isAutoAdvancing
        cancelPendingSessionDeactivation()
        clearInterruptionAndDuckState()
        isInterrupted = false
        stopActiveBackend(preservingArtworkFor: track)
        pendingAutoplay = true
        isPreparingIncomingTrack = true
        currentTrack = track
        isPlaying = true
        isBuffering = true
        playbackError = nil
        qualityLabel = ""
        currentTime = 0
        duration = track.resolvedDurationSecs
        activateAudioSession(force: !wasActivelyPlaying)
        updateNowPlayingInfo()
        ensureArtworkLoaded(for: track)
    }

    func failIncomingTrack(_ message: String) {
        isPreparingIncomingTrack = false
        pendingAutoplay = true
        isPlaying = false
        isBuffering = false
        deactivateAudioSessionNow()
        playbackError = message
        updateNowPlayingInfo()
    }

    func prewarmNextTrack(track: Track, stream: ResolvedStream, quality: AudioQuality) {
        guard case .http(let urlString, let fallbackUrlString, let userAgent, _, _, _, let ext) = stream else {
            return
        }

        let activeUrlString: String
        let activeUrl: URL
        let isHls: Bool
        if let primary = URL(string: urlString) {
            activeUrlString = urlString
            activeUrl = primary
            isHls = Self.isHlsStream(url: primary, ext: ext)
        } else if let fallbackStr = fallbackUrlString, let fallback = URL(string: fallbackStr) {
            activeUrlString = fallbackStr
            activeUrl = fallback
            isHls = Self.isHlsStream(url: fallback, ext: nil)
        } else {
            return
        }

        let qualityBadge = stream.qualityBadgeText
        if let existing = prewarmedItem,
           existing.videoId == track.videoId,
           existing.quality == quality,
           existing.qualityBadge == qualityBadge,
           existing.streamUrl == activeUrlString,
           existing.item.status != .failed {
            return
        }

        prewarmedItem?.loadTask.cancel()

        let asset = Self.makeAsset(url: activeUrl, userAgent: userAgent)
        let item = AVPlayerItem(asset: asset)
        item.allowedAudioSpatializationFormats = .monoStereoAndMultichannel
        if isHls {
            item.preferredForwardBufferDuration = Self.isLoopbackUrl(activeUrl) ? 1.0 : 1.5
        }
        let loadTask = Task(priority: .utility) {
            _ = try? await asset.load(.isPlayable, .duration)
        }
        prewarmedItem = PrewarmedHttpItem(
            videoId: track.videoId,
            quality: quality,
            qualityBadge: qualityBadge,
            streamUrl: activeUrlString,
            item: item,
            loadTask: loadTask
        )
    }

    func clearPrewarmedTrack() {
        prewarmedItem?.loadTask.cancel()
        prewarmedItem = nil
    }

    func loadDemoTrack(_ track: Track, initialElapsed: Double = 0, autoplay: Bool = true) {
        stopPlayback(clearTrack: false)
        backend = .demo
        currentTrack = track
        duration = max(track.resolvedDurationSecs, 180)
        currentTime = min(initialElapsed, duration)
        qualityLabel = "276 kbps Opus"
        isBuffering = false
        isPlaying = autoplay
        playbackError = nil
        isExternalRouteActive = true
        activeRouteName = "Home · 3 Speakers"
        updateNowPlayingInfo()
        startDemoTimer()
    }

    func loadHttpStream(
        track: Track,
        stream: ResolvedStream,
        quality: AudioQuality,
        onNeedsFreshResolve: (() -> Void)? = nil
    ) {
        guard case .http(let urlString, let fallbackUrlString, let userAgent, _, _, let durationSecs, let ext) = stream else {
            return
        }
        let wasPreparingIncoming = isPreparingIncomingTrack
        let wasActivelyPlaying = (isPlaying && !wasPreparingIncoming && backend != .none && backend != .demo) || isAutoAdvancing
        if wasPreparingIncoming {
            cancelTransientInterruptionTasks()
        } else {
            clearInterruptionAndDuckState()
            isInterrupted = false
        }
        let shouldAutoplay = pendingAutoplay && !isInterrupted
        pendingAutoplay = true
        stopActiveBackend(preservingArtworkFor: track, clearHttpItem: false)
        let generation = loadGeneration
        let qualityBadge = stream.qualityBadgeText
        currentTrack = track
        playbackError = nil
        isPlaying = shouldAutoplay
        isBuffering = shouldAutoplay
        qualityLabel = qualityBadge
        lastReportedNowPlayingDuration = 0
        pendingFreshResolve = onNeedsFreshResolve

        if shouldAutoplay {
            activateAudioSession(force: !wasPreparingIncoming && !wasActivelyPlaying)
        } else if !isInterrupted && isAudioSessionActive && sessionDeactivationTask == nil {
            scheduleSessionDeactivationAfterPause(delaySeconds: 3.0)
        }
        ensureArtworkLoaded(for: track)

        beginHttpPlayback(
            track: track,
            urlString: urlString,
            fallbackUrlString: fallbackUrlString,
            userAgent: userAgent,
            durationSecs: durationSecs,
            ext: ext,
            quality: quality,
            qualityBadge: qualityBadge,
            generation: generation,
            autoplay: shouldAutoplay
        )
    }

    func loadStream(
        track: Track,
        stream: ResolvedStream,
        quality: AudioQuality,
        onNeedsFreshResolve: (() -> Void)? = nil
    ) async {
        switch stream {
        case .http:
            loadHttpStream(
                track: track,
                stream: stream,
                quality: quality,
                onNeedsFreshResolve: onNeedsFreshResolve
            )

        case .spotifyPcm(let trackId, _, _, _, _, let durationSecs):
            let wasPreparingIncoming = isPreparingIncomingTrack
            let wasActivelyPlaying = (isPlaying && !wasPreparingIncoming && backend != .none && backend != .demo) || isAutoAdvancing
            if wasPreparingIncoming {
                cancelTransientInterruptionTasks()
            } else {
                clearInterruptionAndDuckState()
                isInterrupted = false
            }
            let shouldAutoplay = pendingAutoplay && !isInterrupted
            pendingAutoplay = true
            stopActiveBackend(preservingArtworkFor: track)
            let generation = loadGeneration
            currentTrack = track
            playbackError = nil
            isPlaying = shouldAutoplay
            isBuffering = shouldAutoplay
            qualityLabel = stream.qualityBadgeText
            lastReportedNowPlayingDuration = 0
            pendingFreshResolve = nil

            if shouldAutoplay {
                activateAudioSession(force: !wasPreparingIncoming && !wasActivelyPlaying)
            } else if !isInterrupted && isAudioSessionActive && sessionDeactivationTask == nil {
                scheduleSessionDeactivationAfterPause(delaySeconds: 3.0)
            }
            ensureArtworkLoaded(for: track)

            backend = .spotifyPcm
            do {
                try await MuzakCoreBridge.shared.spotifyLoad(trackId: trackId, quality: quality, startPositionMs: 0)
                guard generation == loadGeneration else {
                    MuzakCoreBridge.shared.spotifyStop()
                    return
                }
                let coreDurationMs = MuzakCoreBridge.shared.spotifyDurationMs()
                if coreDurationMs > 0 {
                    duration = Double(coreDurationMs) / 1000.0
                } else {
                    duration = durationSecs ?? track.resolvedDurationSecs
                }
                currentTime = 0
                let shouldPlayAfterLoad = isPlaying && !isInterrupted
                try spotifyEngine.start(startPositionSecs: 0, eq: currentEq, startPaused: !shouldPlayAfterLoad)
                isPlaying = shouldPlayAfterLoad
                isBuffering = false
                updateNowPlayingInfo()
                startSpotifyPollTimer(generation: generation)
            } catch {
                guard generation == loadGeneration else { return }
                spotifyEngine.stop()
                backend = .none
                isBuffering = false
                isPlaying = false
                deactivateAudioSessionNow()
                playbackError = error.localizedDescription
                updateNowPlayingInfo()
                onPlaybackError?(error.localizedDescription)
            }
        }
    }

    private func beginHttpPlayback(
        track: Track,
        urlString: String,
        fallbackUrlString: String?,
        userAgent: String,
        durationSecs: Double?,
        ext: String,
        quality: AudioQuality,
        qualityBadge: String,
        generation: UInt64,
        autoplay: Bool
    ) {
        let primaryUrl = URL(string: urlString)
        let parsedFallbackUrl = fallbackUrlString.flatMap { URL(string: $0) }

        let activeUrl: URL
        let activeUrlString: String
        let retryFallbackUrl: URL?
        let activeIsHls: Bool
        let didUseFallback: Bool

        if let primaryUrl {
            activeUrl = primaryUrl
            activeUrlString = urlString
            retryFallbackUrl = (parsedFallbackUrl != nil && parsedFallbackUrl != primaryUrl) ? parsedFallbackUrl : nil
            activeIsHls = Self.isHlsStream(url: primaryUrl, ext: ext)
            didUseFallback = false
        } else if let parsedFallbackUrl, let fallbackUrlString {
            activeUrl = parsedFallbackUrl
            activeUrlString = fallbackUrlString
            retryFallbackUrl = nil
            activeIsHls = Self.isHlsStream(url: parsedFallbackUrl, ext: nil)
            didUseFallback = true
        } else {
            teardownHttpItem(clearCurrentItem: true)
            if let freshResolve = pendingFreshResolve {
                pendingFreshResolve = nil
                freshResolve()
                return
            }
            isBuffering = false
            isPlaying = false
            deactivateAudioSessionNow()
            let message = "Invalid stream URL"
            playbackError = message
            onPlaybackError?(message)
            return
        }

        let expectedDuration: Double? = {
            if let durationSecs, durationSecs.isFinite, durationSecs > 0 {
                return durationSecs
            }
            let trackDuration = track.resolvedDurationSecs
            return trackDuration > 0 ? trackDuration : nil
        }()

        var consumedPrewarmedItem: AVPlayerItem?
        if let warm = prewarmedItem,
           warm.videoId == track.videoId,
           warm.quality == quality,
           warm.qualityBadge == qualityBadge,
           warm.streamUrl == activeUrlString {
            prewarmedItem = nil
            if warm.item.status != .failed {
                consumedPrewarmedItem = warm.item
            } else {
                warm.loadTask.cancel()
            }
        }

        backend = .http
        duration = expectedDuration ?? 0
        currentTime = 0

        startHttpItem(
            url: activeUrl,
            fallbackUrl: retryFallbackUrl,
            userAgent: userAgent,
            expectedDuration: expectedDuration,
            isHls: activeIsHls,
            generation: generation,
            didUseFallback: didUseFallback,
            autoplay: autoplay,
            prewarmedItem: consumedPrewarmedItem
        )
    }

    func play() {
        cancelPendingSessionDeactivation()
        let wasPlaying = isPlaying
        clearInterruptionAndDuckState()
        isInterrupted = false
        switch backend {
        case .http:
            activateAudioSession(force: !wasPlaying)
            avPlayer.play()
            isPlaying = true
            if avPlayer.timeControlStatus == .waitingToPlayAtSpecifiedRate
                || avPlayer.currentItem?.status == .unknown {
                isBuffering = true
            }
        case .spotifyPcm:
            activateAudioSession(force: !wasPlaying)
            do {
                try spotifyEngine.resume()
                isPlaying = true
            } catch {
                playbackError = error.localizedDescription
                isPlaying = false
                deactivateAudioSessionNow()
                onPlaybackError?(error.localizedDescription)
            }
        case .demo:
            isPlaying = true
            startDemoTimer()
        case .none:
            if isPreparingIncomingTrack, currentTrack != nil {
                activateAudioSession(force: !wasPlaying)
                pendingAutoplay = true
                isPlaying = true
                isBuffering = true
            }
        }
        updateNowPlayingInfo()
    }

    func pause(deactivateImmediately: Bool = false) {
        clearInterruptionAndDuckState()
        pauseForInterruption()
        if deactivateImmediately {
            deactivateAudioSessionNow()
        } else if !isInterrupted {
            scheduleSessionDeactivationAfterPause(delaySeconds: 3.0)
        }
    }

    private func pauseForInterruption() {
        switch backend {
        case .http:
            avPlayer.pause()
            isPlaying = false
            isBuffering = false
        case .spotifyPcm:
            spotifyEngine.setPaused(true)
            isPlaying = false
            isBuffering = false
        case .demo:
            isPlaying = false
        case .none:
            if isPreparingIncomingTrack || isPlaying || isBuffering {
                pendingAutoplay = false
                isPlaying = false
                isBuffering = false
            }
        }
        updateNowPlayingInfo()
    }

    private func cancelTransientInterruptionTasks() {
        interruptionResumeRetryTask?.cancel()
        interruptionResumeRetryTask = nil
        volumeFadeTask?.cancel()
        volumeFadeTask = nil
        avPlayer.volume = 1.0
    }

    private func clearInterruptionAndDuckState() {
        cancelTransientInterruptionTasks()
        wasPlayingBeforeInterruption = false
        wasPausedBySecondaryDuck = false
    }

    private func activateAudioSessionAndResume(withFadeIn: Bool, allowRetry: Bool) {
        guard backend != .none || (isPreparingIncomingTrack && currentTrack != nil) else {
            return
        }
        interruptionResumeRetryTask?.cancel()
        interruptionResumeRetryTask = nil

        do {
            try activateAudioSessionThrowing()
            try resumeBackend(withFadeIn: withFadeIn)
        } catch {
            if allowRetry {
                let generation = loadGeneration
                interruptionResumeRetryTask = Task { @MainActor [weak self] in
                    try? await Task.sleep(nanoseconds: 250_000_000)
                    guard let self,
                          !Task.isCancelled,
                          self.loadGeneration == generation,
                          !self.isInterrupted,
                          !self.isPlaying else { return }
                    self.interruptionResumeRetryTask = nil
                    self.activateAudioSessionAndResume(withFadeIn: withFadeIn, allowRetry: false)
                }
            } else {
                playbackError = error.localizedDescription
                isPlaying = false
                deactivateAudioSessionNow()
                updateNowPlayingInfo()
                if backend == .spotifyPcm {
                    onPlaybackError?(error.localizedDescription)
                }
            }
        }
    }

    private func resumeBackend(withFadeIn: Bool) throws {
        switch backend {
        case .http:
            guard avPlayer.currentItem != nil else { return }
            volumeFadeTask?.cancel()
            volumeFadeTask = nil
            if withFadeIn {
                startVolumeFadeIn()
            } else {
                avPlayer.volume = 1.0
                avPlayer.play()
            }
            isPlaying = true
            if avPlayer.timeControlStatus == .waitingToPlayAtSpecifiedRate
                || avPlayer.currentItem?.status == .unknown {
                isBuffering = true
            }
        case .spotifyPcm:
            try spotifyEngine.resume()
            isPlaying = true
        case .demo:
            isPlaying = true
            startDemoTimer()
        case .none:
            if isPreparingIncomingTrack, currentTrack != nil {
                pendingAutoplay = true
                isPlaying = true
                isBuffering = true
            }
        }
        updateNowPlayingInfo()
    }

    private func startVolumeFadeIn() {
        volumeFadeTask?.cancel()
        volumeFadeTask = nil
        avPlayer.volume = 0.0
        avPlayer.play()
        let generation = loadGeneration
        volumeFadeTask = Task { @MainActor [weak self] in
            for step in 1...14 {
                try? await Task.sleep(nanoseconds: 25_000_000)
                guard let self, !Task.isCancelled else { return }
                guard self.loadGeneration == generation,
                      self.isPlaying,
                      !self.isInterrupted else {
                    self.avPlayer.volume = 1.0
                    self.volumeFadeTask = nil
                    return
                }
                self.avPlayer.volume = Float(step) / 14.0
            }
            guard let self, !Task.isCancelled else { return }
            self.avPlayer.volume = 1.0
            self.volumeFadeTask = nil
        }
    }

    func togglePlayPause() {
        if isPlaying {
            pause()
        } else {
            play()
        }
    }

    func seek(to seconds: Double) {
        let clamped = max(0, min(seconds, max(duration, 0)))
        currentTime = clamped
        switch backend {
        case .http:
            let target = CMTime(seconds: clamped, preferredTimescale: 600)
            avPlayer.seek(to: target, toleranceBefore: .zero, toleranceAfter: .zero)
        case .spotifyPcm:
            spotifyEngine.seek(to: clamped)
        case .demo:
            break
        case .none:
            break
        }
        updateNowPlayingInfo()
    }

    func stopPlayback(clearTrack: Bool = true) {
        clearInterruptionAndDuckState()
        stopActiveBackend(preservingArtworkFor: nil)
        pendingAutoplay = true
        isPlaying = false
        isBuffering = false
        deactivateAudioSessionNow()
        if clearTrack {
            clearPrewarmedTrack()
            currentTrack = nil
            currentTime = 0
            duration = 0
            qualityLabel = ""
            MPNowPlayingInfoCenter.default().nowPlayingInfo = nil
        }
    }

    private func stopActiveBackend(preservingArtworkFor track: Track?, clearHttpItem: Bool = true) {
        loadGeneration &+= 1
        pendingFreshResolve = nil
        isPreparingIncomingTrack = false
        volumeFadeTask?.cancel()
        volumeFadeTask = nil
        avPlayer.volume = 1.0

        let shouldPreserveArtwork: Bool = {
            guard let track,
                  currentTrack?.isSameTrack(as: track) == true,
                  artworkTrackKey == track.trackKey,
                  nowPlayingArtwork != nil || artworkLoadTask != nil else {
                return false
            }
            return true
        }()

        if !shouldPreserveArtwork {
            artworkLoadTask?.cancel()
            artworkLoadTask = nil
            artworkGeneration &+= 1
            nowPlayingArtwork = nil
            artworkTrackKey = nil
        }

        pollTimer?.invalidate()
        pollTimer = nil

        teardownHttpItem(clearCurrentItem: clearHttpItem)

        if backend == .spotifyPcm {
            spotifyEngine.stop()
        }

        backend = .none
        lastReportedNowPlayingDuration = 0
    }

    // MARK: - HTTP Playback Helpers

    private func installPeriodicTimeObserver() {
        let interval = CMTime(seconds: 0.25, preferredTimescale: 600)
        timeObserverToken = avPlayer.addPeriodicTimeObserver(forInterval: interval, queue: .main) { [weak self] cmTime in
            Task { @MainActor [weak self] in
                guard let self,
                      self.backend == .http,
                      let context = self.activeHttpContext,
                      self.loadGeneration == context.generation,
                      self.httpAttemptId == context.attemptId else { return }
                let secs = cmTime.seconds
                if secs.isFinite && secs >= 0 {
                    self.currentTime = secs
                }
                if let itemDuration = self.avPlayer.currentItem?.duration.seconds,
                   let validDuration = Self.validatedItemDuration(
                       itemDuration,
                       expectedDuration: context.expectedDuration,
                       isHls: context.isHls
                   ) {
                    self.duration = validDuration
                    if abs(validDuration - self.lastReportedNowPlayingDuration) > 0.5 {
                        self.updateNowPlayingInfo()
                    }
                }
                if self.avPlayer.timeControlStatus == .playing,
                   let currentItem = self.avPlayer.currentItem,
                   currentItem.preferredForwardBufferDuration > 0 {
                    currentItem.preferredForwardBufferDuration = 0
                }
                let waiting = self.avPlayer.timeControlStatus == .waitingToPlayAtSpecifiedRate
                if self.isBuffering != waiting {
                    self.isBuffering = waiting
                }
            }
        }
    }

    private func teardownHttpItem(clearCurrentItem: Bool = true) {
        httpAttemptId &+= 1
        activeHttpContext = nil

        itemStatusObservation?.invalidate()
        itemStatusObservation = nil

        if let endObserver {
            NotificationCenter.default.removeObserver(endObserver)
            self.endObserver = nil
        }

        if let failedToEndObserver {
            NotificationCenter.default.removeObserver(failedToEndObserver)
            self.failedToEndObserver = nil
        }

        if clearCurrentItem {
            avPlayer.pause()
            avPlayer.replaceCurrentItem(with: nil)
        }
    }

    private func startHttpItem(
        url: URL,
        fallbackUrl: URL?,
        userAgent: String,
        expectedDuration: Double?,
        isHls: Bool,
        generation: UInt64,
        didUseFallback: Bool,
        autoplay: Bool = true,
        prewarmedItem: AVPlayerItem? = nil
    ) {
        teardownHttpItem(clearCurrentItem: false)
        httpAttemptId &+= 1
        let attemptId = httpAttemptId
        activeHttpContext = ActiveHttpContext(
            generation: generation,
            attemptId: attemptId,
            expectedDuration: expectedDuration,
            isHls: isHls
        )

        let item: AVPlayerItem
        if let prewarmedItem {
            item = prewarmedItem
        } else {
            let asset = Self.makeAsset(url: url, userAgent: userAgent)
            item = AVPlayerItem(asset: asset)
        }
        item.allowedAudioSpatializationFormats = .monoStereoAndMultichannel
        if isHls {
            item.preferredForwardBufferDuration = Self.isLoopbackUrl(url) ? 1.0 : 1.5
        }

        itemStatusObservation = item.observe(\.status, options: [.initial, .new]) { [weak self] observedItem, _ in
            let status = observedItem.status
            let errorMessage: String? = (status == .failed)
                ? Self.formatPlaybackError(observedItem.error, fallback: "Stream failed to load")
                : nil
            let itemDuration = observedItem.duration.seconds
            Task { @MainActor [weak self] in
                guard let self,
                      self.backend == .http,
                      self.loadGeneration == generation,
                      self.httpAttemptId == attemptId else { return }
                switch status {
                case .failed:
                    if !didUseFallback, self.currentTime < 1.0, let fallbackUrl {
                        let shouldAutoplay = self.isPlaying
                        self.currentTime = 0
                        self.isBuffering = shouldAutoplay
                        self.playbackError = nil
                        self.startHttpItem(
                            url: fallbackUrl,
                            fallbackUrl: nil,
                            userAgent: userAgent,
                            expectedDuration: expectedDuration,
                            isHls: Self.isHlsStream(url: fallbackUrl, ext: nil),
                            generation: generation,
                            didUseFallback: true,
                            autoplay: shouldAutoplay
                        )
                        return
                    }
                    if self.currentTime < 1.0, let freshResolve = self.pendingFreshResolve {
                        self.pendingFreshResolve = nil
                        self.teardownHttpItem()
                        self.isBuffering = true
                        self.playbackError = nil
                        freshResolve()
                        return
                    }
                    let msg = errorMessage ?? "Stream failed to load"
                    self.pendingFreshResolve = nil
                    self.teardownHttpItem()
                    self.backend = .none
                    self.isPlaying = false
                    self.isBuffering = false
                    self.deactivateAudioSessionNow()
                    self.playbackError = msg
                    self.updateNowPlayingInfo()
                    self.onPlaybackError?(msg)
                case .readyToPlay:
                    if let validDuration = Self.validatedItemDuration(
                        itemDuration,
                        expectedDuration: expectedDuration,
                        isHls: isHls
                    ) {
                        self.duration = validDuration
                        if abs(validDuration - self.lastReportedNowPlayingDuration) > 0.5 {
                            self.updateNowPlayingInfo()
                        }
                    }
                    if self.avPlayer.timeControlStatus == .playing,
                       let currentItem = self.avPlayer.currentItem,
                       currentItem.preferredForwardBufferDuration > 0 {
                        currentItem.preferredForwardBufferDuration = 0
                    }
                    if self.avPlayer.timeControlStatus != .waitingToPlayAtSpecifiedRate {
                        self.isBuffering = false
                    }
                default:
                    break
                }
            }
        }

        endObserver = NotificationCenter.default.addObserver(
            forName: .AVPlayerItemDidPlayToEndTime,
            object: item,
            queue: .main
        ) { [weak self] _ in
            Task { @MainActor [weak self] in
                guard let self,
                      self.backend == .http,
                      self.loadGeneration == generation,
                      self.httpAttemptId == attemptId else { return }
                self.pendingFreshResolve = nil
                self.isPlaying = false
                self.isBuffering = false
                self.updateNowPlayingInfo()
                self.isAutoAdvancing = true
                self.onTrackEnded?()
                self.isAutoAdvancing = false
                if !self.isPlaying && !self.isActivelyPreparingToPlay && !self.isInterrupted && self.sessionDeactivationTask == nil {
                    self.scheduleSessionDeactivationAfterPause(delaySeconds: 3.0)
                }
            }
        }

        failedToEndObserver = NotificationCenter.default.addObserver(
            forName: .AVPlayerItemFailedToPlayToEndTime,
            object: item,
            queue: .main
        ) { [weak self] notification in
            let err = notification.userInfo?[AVPlayerItemFailedToPlayToEndTimeErrorKey] as? Error
            let msg = Self.formatPlaybackError(err, fallback: "Playback interrupted")
            Task { @MainActor [weak self] in
                guard let self,
                      self.backend == .http,
                      self.loadGeneration == generation,
                      self.httpAttemptId == attemptId else { return }
                if !didUseFallback, self.currentTime < 1.0, let fallbackUrl {
                    let shouldAutoplay = self.isPlaying
                    self.currentTime = 0
                    self.isBuffering = shouldAutoplay
                    self.playbackError = nil
                    self.startHttpItem(
                        url: fallbackUrl,
                        fallbackUrl: nil,
                        userAgent: userAgent,
                        expectedDuration: expectedDuration,
                        isHls: Self.isHlsStream(url: fallbackUrl, ext: nil),
                        generation: generation,
                        didUseFallback: true,
                        autoplay: shouldAutoplay
                    )
                    return
                }
                if self.currentTime < 1.0, let freshResolve = self.pendingFreshResolve {
                    self.pendingFreshResolve = nil
                    self.teardownHttpItem()
                    self.isBuffering = true
                    self.playbackError = nil
                    freshResolve()
                    return
                }
                self.pendingFreshResolve = nil
                self.teardownHttpItem()
                self.backend = .none
                self.isPlaying = false
                self.isBuffering = false
                self.deactivateAudioSessionNow()
                self.playbackError = msg
                self.updateNowPlayingInfo()
                self.onPlaybackError?(msg)
            }
        }

        if !autoplay {
            avPlayer.pause()
        }
        avPlayer.replaceCurrentItem(with: item)
        if autoplay {
            avPlayer.play()
        }
        isPlaying = autoplay
        isBuffering = autoplay && (item.status != .readyToPlay || avPlayer.timeControlStatus == .waitingToPlayAtSpecifiedRate)
        playbackError = nil
        updateNowPlayingInfo()
    }

    nonisolated private static func isLoopbackUrl(_ url: URL) -> Bool {
        guard let host = url.host?.lowercased() else { return false }
        return host == "127.0.0.1" || host == "localhost"
    }

    private static func makeAsset(url: URL, userAgent: String) -> AVURLAsset {
        if isLoopbackUrl(url) {
            return AVURLAsset(url: url)
        }
        return AVURLAsset(url: url, options: ["AVURLAssetHTTPHeaderFieldsKey": ["User-Agent": userAgent]])
    }

    nonisolated private static func isHlsStream(url: URL, ext: String?) -> Bool {
        if let ext, ext.lowercased() == "m3u8" {
            return true
        }
        if url.pathExtension.lowercased() == "m3u8" {
            return true
        }
        return url.absoluteString.lowercased().contains(".m3u8")
    }

    nonisolated private static func validatedItemDuration(
        _ itemDuration: Double,
        expectedDuration: Double?,
        isHls: Bool
    ) -> Double? {
        guard itemDuration.isFinite, itemDuration > 0 else { return nil }
        if isHls {
            return itemDuration
        }
        if let expected = expectedDuration, expected.isFinite, expected > 0 {
            guard abs(itemDuration - expected) / expected <= 0.15 else {
                return nil
            }
            return itemDuration
        }
        return itemDuration
    }

    nonisolated private static func formatPlaybackError(_ error: Error?, fallback: String) -> String {
        guard let error else { return fallback }

        var chain: [NSError] = []
        var visited = Set<ObjectIdentifier>()
        var current: NSError? = error as NSError

        while let nsErr = current, chain.count < 6 {
            let id = ObjectIdentifier(nsErr)
            if visited.contains(id) {
                break
            }
            visited.insert(id)
            chain.append(nsErr)
            current = nsErr.userInfo[NSUnderlyingErrorKey] as? NSError
        }

        var firstNonEmpty: String?
        for nsErr in chain.reversed() {
            let candidates: [String?] = [
                nsErr.userInfo[NSLocalizedFailureReasonErrorKey] as? String,
                nsErr.userInfo["NSDescription"] as? String,
                nsErr.localizedDescription,
                nsErr.userInfo[NSDebugDescriptionErrorKey] as? String,
            ]
            for raw in candidates {
                guard let trimmed = raw?.trimmingCharacters(in: .whitespacesAndNewlines),
                      !trimmed.isEmpty else {
                    continue
                }
                if firstNonEmpty == nil {
                    firstNonEmpty = trimmed
                }
                if !isGenericPlaybackErrorText(trimmed) {
                    return trimmed
                }
            }
        }

        if let deepest = chain.last {
            let codeTag = "\(deepest.domain) (\(deepest.code))"
            if let base = firstNonEmpty,
               !base.lowercased().hasPrefix("the operation couldn’t be completed."),
               !base.lowercased().hasPrefix("the operation couldn't be completed."),
               !base.lowercased().hasPrefix("the operation could not be completed") {
                return "\(base) — \(codeTag)"
            }
            return "\(fallback): \(codeTag)"
        }

        return firstNonEmpty ?? fallback
    }

    nonisolated private static func isGenericPlaybackErrorText(_ text: String) -> Bool {
        let normalized = text
            .trimmingCharacters(in: .whitespacesAndNewlines)
            .lowercased()
        if normalized.isEmpty {
            return true
        }
        switch normalized {
        case "unknown error",
             "an unknown error occurred",
             "an unknown error occurred.",
             "the operation couldn’t be completed.",
             "the operation couldn't be completed.",
             "the operation could not be completed",
             "the operation could not be completed.",
             "cannot open",
             "cannot open.":
            return true
        default:
            break
        }
        return normalized.hasPrefix("the operation couldn’t be completed.")
            || normalized.hasPrefix("the operation couldn't be completed.")
            || normalized.hasPrefix("the operation could not be completed")
            || normalized.hasPrefix("an unknown error occurred")
            || normalized.hasPrefix("unknown error")
    }

    // MARK: - Timers

    private func startDemoTimer() {
        pollTimer?.invalidate()
        pollTimer = Timer.scheduledTimer(withTimeInterval: 0.25, repeats: true) { [weak self] _ in
            Task { @MainActor [weak self] in
                guard let self, self.backend == .demo, self.isPlaying else { return }
                self.currentTime += 0.25
                if self.duration > 0 && self.currentTime >= self.duration {
                    self.currentTime = 0
                    self.onTrackEnded?()
                }
            }
        }
    }

    private func startSpotifyPollTimer(generation: UInt64) {
        pollTimer?.invalidate()
        pollTimer = Timer.scheduledTimer(withTimeInterval: 0.25, repeats: true) { [weak self] _ in
            Task { @MainActor [weak self] in
                guard let self, self.backend == .spotifyPcm, self.loadGeneration == generation else { return }

                if self.duration <= 0 {
                    let coreDurationMs = MuzakCoreBridge.shared.spotifyDurationMs()
                    if coreDurationMs > 0 {
                        self.duration = Double(coreDurationMs) / 1000.0
                        self.updateNowPlayingInfo()
                    }
                }

                let status = self.spotifyEngine.statusSnapshot()
                if self.isPlaying {
                    self.currentTime = status.positionSecs
                }

                if status.didEncounterError {
                    let message = "Spotify stream error"
                    self.stopPlayback(clearTrack: false)
                    self.playbackError = message
                    self.updateNowPlayingInfo()
                    self.onPlaybackError?(message)
                } else if status.didReachEnd {
                    self.isPlaying = false
                    self.pollTimer?.invalidate()
                    self.pollTimer = nil
                    self.updateNowPlayingInfo()
                    self.isAutoAdvancing = true
                    self.onTrackEnded?()
                    self.isAutoAdvancing = false
                    if !self.isPlaying && !self.isActivelyPreparingToPlay && !self.isInterrupted && self.sessionDeactivationTask == nil {
                        self.scheduleSessionDeactivationAfterPause(delaySeconds: 3.0)
                    }
                }
            }
        }
    }

    // MARK: - Session & Routes

    private func observeAudioSessionNotifications() {
        routeObserver = NotificationCenter.default.addObserver(
            forName: AVAudioSession.routeChangeNotification,
            object: nil,
            queue: .main
        ) { [weak self] notification in
            let reasonValue = notification.userInfo?[AVAudioSessionRouteChangeReasonKey] as? UInt
            Task { @MainActor [weak self] in
                guard let self else { return }
                if let reasonValue,
                   AVAudioSession.RouteChangeReason(rawValue: reasonValue) == .oldDeviceUnavailable {
                    self.pause(deactivateImmediately: true)
                }
                self.refreshRouteInfo()
            }
        }

        interruptionObserver = NotificationCenter.default.addObserver(
            forName: AVAudioSession.interruptionNotification,
            object: nil,
            queue: .main
        ) { [weak self] notification in
            let typeValue = notification.userInfo?[AVAudioSessionInterruptionTypeKey] as? UInt
            let optionsValue = notification.userInfo?[AVAudioSessionInterruptionOptionKey] as? UInt
            Task { @MainActor [weak self] in
                guard let self, let typeValue,
                      let type = AVAudioSession.InterruptionType(rawValue: typeValue) else { return }
                switch type {
                case .began:
                    self.cancelPendingSessionDeactivation()
                    let hadPendingRetry = self.interruptionResumeRetryTask != nil
                    self.cancelTransientInterruptionTasks()
                    if !self.isInterrupted {
                        self.wasPlayingBeforeInterruption = self.isPlaying
                            || self.isActivelyPreparingToPlay
                            || self.wasPausedBySecondaryDuck
                            || hadPendingRetry
                    }
                    self.isInterrupted = true
                    self.wasPausedBySecondaryDuck = false
                    self.isAudioSessionActive = false
                    self.pauseForInterruption()
                case .ended:
                    let shouldHaveBeenPlaying = self.wasPlayingBeforeInterruption
                    self.isInterrupted = false
                    self.wasPlayingBeforeInterruption = false

                    let options = AVAudioSession.InterruptionOptions(rawValue: optionsValue ?? 0)
                    let shouldResume: Bool
                    switch self.voiceSettings.resumeMode {
                    case .alwaysResume:
                        shouldResume = shouldHaveBeenPlaying
                    case .systemDefault:
                        shouldResume = shouldHaveBeenPlaying && options.contains(.shouldResume)
                    case .stayPaused:
                        shouldResume = false
                    }

                    if shouldResume {
                        self.activateAudioSessionAndResume(
                            withFadeIn: self.voiceSettings.isSmoothFadeInEnabled,
                            allowRetry: true
                        )
                    } else if !self.isPlaying && !self.isActivelyPreparingToPlay {
                        if self.backend == .spotifyPcm {
                            self.spotifyEngine.pauseEngineIfRunning()
                        }
                    }
                @unknown default:
                    break
                }
            }
        }

        secondaryAudioHintObserver = NotificationCenter.default.addObserver(
            forName: AVAudioSession.silenceSecondaryAudioHintNotification,
            object: nil,
            queue: .main
        ) { [weak self] notification in
            let typeValue = notification.userInfo?[AVAudioSessionSilenceSecondaryAudioHintTypeKey] as? UInt
            Task { @MainActor [weak self] in
                guard let self, let typeValue,
                      let hintType = AVAudioSession.SilenceSecondaryAudioHintType(rawValue: typeValue) else { return }
                switch hintType {
                case .begin:
                    if self.voiceSettings.duckBehavior == .pauseAndResume
                        && !self.isInterrupted
                        && (self.isPlaying || self.interruptionResumeRetryTask != nil) {
                        self.cancelTransientInterruptionTasks()
                        self.wasPausedBySecondaryDuck = true
                        self.pauseForInterruption()
                    }
                case .end:
                    if self.wasPausedBySecondaryDuck {
                        self.wasPausedBySecondaryDuck = false
                        if !self.isInterrupted && self.voiceSettings.resumeMode != .stayPaused {
                            self.activateAudioSessionAndResume(
                                withFadeIn: self.voiceSettings.isSmoothFadeInEnabled,
                                allowRetry: true
                            )
                        } else if !self.isPlaying && !self.isActivelyPreparingToPlay && !self.isInterrupted {
                            self.scheduleSessionDeactivationAfterPause(delaySeconds: 3.0)
                        }
                    }
                @unknown default:
                    break
                }
            }
        }

        mediaServicesResetObserver = NotificationCenter.default.addObserver(
            forName: AVAudioSession.mediaServicesWereResetNotification,
            object: nil,
            queue: .main
        ) { [weak self] _ in
            Task { @MainActor [weak self] in
                guard let self else { return }
                self.cancelPendingSessionDeactivation()
                self.clearInterruptionAndDuckState()
                self.isInterrupted = false
                self.stopPlayback(clearTrack: false)
                self.clearPrewarmedTrack()
                if let token = self.timeObserverToken {
                    self.avPlayer.removeTimeObserver(token)
                    self.timeObserverToken = nil
                }
                self.avPlayer = Self.makeAVPlayer()
                self.installPeriodicTimeObserver()
                self.isAudioSessionActive = false
                self.configureAudioSessionCategory()
                self.updateNowPlayingInfo()
                self.refreshRouteInfo()
            }
        }
    }

    func refreshRouteInfo() {
        if DemoData.isDemoMode {
            isExternalRouteActive = true
            activeRouteName = "Home · 3 Speakers"
            return
        }

        let outputs = AVAudioSession.sharedInstance().currentRoute.outputs
        let externalOutputs = outputs.filter { output in
            switch output.portType {
            case .airPlay, .bluetoothA2DP, .bluetoothHFP, .bluetoothLE, .carAudio, .HDMI, .lineOut, .usbAudio, .headphones:
                return true
            default:
                return false
            }
        }

        if let first = externalOutputs.first {
            isExternalRouteActive = true
            if externalOutputs.count > 1 {
                activeRouteName = "\(first.portName) · \(externalOutputs.count) Speakers"
            } else {
                activeRouteName = first.portName
            }
        } else {
            isExternalRouteActive = false
            activeRouteName = "AirPlay"
        }
    }

    // MARK: - MediaPlayer Now Playing & Remote Commands

    private func configureRemoteCommands() {
        let center = MPRemoteCommandCenter.shared()

        center.playCommand.isEnabled = true
        let playToken = center.playCommand.addTarget { [weak self] _ in
            Task { @MainActor [weak self] in
                self?.play()
            }
            return .success
        }
        remoteCommandTokens.append((center.playCommand, playToken))

        center.pauseCommand.isEnabled = true
        let pauseToken = center.pauseCommand.addTarget { [weak self] _ in
            Task { @MainActor [weak self] in
                self?.pause()
            }
            return .success
        }
        remoteCommandTokens.append((center.pauseCommand, pauseToken))

        center.togglePlayPauseCommand.isEnabled = true
        let toggleToken = center.togglePlayPauseCommand.addTarget { [weak self] _ in
            Task { @MainActor [weak self] in
                self?.togglePlayPause()
            }
            return .success
        }
        remoteCommandTokens.append((center.togglePlayPauseCommand, toggleToken))

        center.nextTrackCommand.isEnabled = true
        let nextToken = center.nextTrackCommand.addTarget { [weak self] _ in
            Task { @MainActor [weak self] in
                self?.onNextCommand?()
            }
            return .success
        }
        remoteCommandTokens.append((center.nextTrackCommand, nextToken))

        center.previousTrackCommand.isEnabled = true
        let prevToken = center.previousTrackCommand.addTarget { [weak self] _ in
            Task { @MainActor [weak self] in
                self?.onPreviousCommand?()
            }
            return .success
        }
        remoteCommandTokens.append((center.previousTrackCommand, prevToken))

        center.changePlaybackPositionCommand.isEnabled = true
        let seekToken = center.changePlaybackPositionCommand.addTarget { [weak self] event in
            guard let posEvent = event as? MPChangePlaybackPositionCommandEvent else {
                return .commandFailed
            }
            let target = posEvent.positionTime
            Task { @MainActor [weak self] in
                self?.seek(to: target)
            }
            return .success
        }
        remoteCommandTokens.append((center.changePlaybackPositionCommand, seekToken))
    }

    private func updateNowPlayingInfo() {
        guard let track = currentTrack else { return }
        lastReportedNowPlayingDuration = duration
        var info: [String: Any] = [
            MPMediaItemPropertyTitle: track.title,
            MPMediaItemPropertyArtist: track.artist,
            MPMediaItemPropertyPlaybackDuration: duration,
            MPNowPlayingInfoPropertyElapsedPlaybackTime: currentTime,
            MPNowPlayingInfoPropertyPlaybackRate: isPlaying ? 1.0 : 0.0,
        ]
        if let album = track.album {
            info[MPMediaItemPropertyAlbumTitle] = album
        }
        if let artwork = nowPlayingArtwork {
            info[MPMediaItemPropertyArtwork] = artwork
        }
        MPNowPlayingInfoCenter.default().nowPlayingInfo = info
    }

    private func ensureArtworkLoaded(for track: Track) {
        if artworkTrackKey == track.trackKey && (nowPlayingArtwork != nil || artworkLoadTask != nil) {
            return
        }
        loadNowPlayingArtwork(for: track)
    }

    private func loadNowPlayingArtwork(for track: Track) {
        artworkLoadTask?.cancel()
        artworkGeneration &+= 1
        let artGen = artworkGeneration
        nowPlayingArtwork = nil
        artworkTrackKey = track.trackKey
        guard let raw = track.thumbnailUrl,
              raw.hasPrefix("http"),
              let url = URL(string: raw) else {
            artworkLoadTask = nil
            return
        }
        artworkLoadTask = Task { [weak self] in
            let image = await ArtworkImageCache.shared.loadImage(for: url, targetPointSize: 512)
            guard let self,
                  !Task.isCancelled,
                  self.artworkGeneration == artGen else { return }
            self.artworkLoadTask = nil
            guard let image,
                  self.currentTrack?.isSameTrack(as: track) == true else { return }
            self.nowPlayingArtwork = MPMediaItemArtwork(boundsSize: image.size) { _ in image }
            self.updateNowPlayingInfo()
        }
    }
}
