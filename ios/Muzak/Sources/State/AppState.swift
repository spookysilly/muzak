import Foundation
import SwiftUI
import UIKit

enum RepeatMode: CaseIterable, Hashable, Sendable {
    case off
    case all
    case one
}

enum LibraryViewportSection: Hashable, Sendable {
    case likedSongs
    case playlists
    case albums
    case artists
    case history
}

enum ViewportScope: Hashable, Sendable {
    case home
    case search
    case library
    case collection(String)

    static func collection(route: CollectionRoute, tab: AppTab) -> ViewportScope {
        .collection("\(tab.rawValue):\(route.id)")
    }

    fileprivate var signatureKey: String {
        switch self {
        case .home:
            return "home"
        case .search:
            return "search"
        case .library:
            return "library"
        case .collection(let key):
            return "collection:\(key)"
        }
    }
}

@MainActor
final class AppState: ObservableObject {
    let player: AudioPlayerController
    let isDemoMode: Bool

    // Navigation & Chrome
    @Published var selectedTab: AppTab = .home {
        didSet {
            if oldValue != selectedTab {
                scheduleActiveViewportPrewarm(immediate: true)
            }
        }
    }
    @Published var homePath = NavigationPath() {
        didSet {
            if homePath.isEmpty && !(collectionScopeStackByTab[.home]?.isEmpty ?? true) {
                clearCollectionScopeStack(for: .home)
                if selectedTab == .home {
                    scheduleActiveViewportPrewarm(immediate: true)
                }
            }
        }
    }
    @Published var searchPath = NavigationPath() {
        didSet {
            if searchPath.isEmpty && !(collectionScopeStackByTab[.search]?.isEmpty ?? true) {
                clearCollectionScopeStack(for: .search)
                if selectedTab == .search {
                    scheduleActiveViewportPrewarm(immediate: true)
                }
            }
        }
    }
    @Published var libraryPath = NavigationPath() {
        didSet {
            if libraryPath.isEmpty && !(collectionScopeStackByTab[.library]?.isEmpty ?? true) {
                clearCollectionScopeStack(for: .library)
                if selectedTab == .library {
                    scheduleActiveViewportPrewarm(immediate: true)
                }
            }
        }
    }

    // Sheets
    @Published var showNowPlaying: Bool = false
    @Published var showAccounts: Bool = false
    @Published var showEq: Bool = false
    @Published var showQueue: Bool = false
    @Published var addToPlaylistTrack: Track?
    @Published var showCreatePlaylist: Bool = false
    @Published var createPlaylistSeedTrack: Track?

    // Auth & Preferences
    @Published var authStatus = AuthStatus()
    @Published var activeProvider: MusicProvider = .youtubeMusic
    @Published var audioQuality: AudioQuality = .best
    @Published var eqSettings = EqSettings()
    @Published var voiceInterruptionSettings = VoiceInterruptionSettings()

    // Home
    @Published var homeShelves: [HomeShelf] = []
    @Published var isLoadingHome: Bool = false
    @Published var homeError: String?

    // Search
    @Published var searchQuery: String = ""
    @Published var searchFilter: SearchFilter = .all
    @Published var searchResponse = SearchResponse()
    @Published var isSearching: Bool = false

    // Library
    @Published var likedSongs: [Track] = []
    @Published var playlists: [BrowseSummary] = []
    @Published var libraryAlbums: [BrowseSummary] = []
    @Published var libraryArtists: [BrowseSummary] = []
    @Published var historySections: [HistorySection] = []
    @Published var isLoadingLibrary: Bool = false
    @Published private(set) var likeOverrides: [String: Bool] = [:]

    // Playback Queue
    @Published var queue: [QueueItem] = []
    @Published var currentIndex: Int?
    @Published var isShuffled: Bool = false
    @Published var repeatMode: RepeatMode = .off
    @Published var playingFromContext: String = "Listen Now"

    // Toast
    @Published var toastMessage: String?

    private struct CollectionCacheKey: Hashable {
        let provider: MusicProvider
        let browseId: String
    }

    private struct CachedCollectionEntry {
        var response: CollectionResponse
        var storedAt: Date
        var accessSeq: UInt64
    }

    private struct VisibleTrackEntry {
        var track: Track
        var count: Int
        var firstSeenSeq: UInt64
    }

    private var toastTask: Task<Void, Never>?
    private var searchTask: Task<Void, Never>?
    private var upNextTask: Task<Void, Never>?
    private var startTrackTask: Task<Void, Never>?
    private var prewarmNextItemTask: Task<Void, Never>?
    private var visiblePrewarmTask: Task<Void, Never>?
    private var viewportPrewarmDebounceTask: Task<Void, Never>?
    private var eqPersistTask: Task<Void, Never>?
    private var searchGeneration: UInt64 = 0
    private var homeGeneration: UInt64 = 0
    private var libraryCoreGeneration: UInt64 = 0
    private var historyGeneration: UInt64 = 0
    private var eqGeneration: UInt64 = 0
    private var likeSessionGeneration: UInt64 = 0
    private var collectionCacheGeneration: UInt64 = 0
    private var queuePrewarmGeneration: UInt64 = 0
    private var visiblePrewarmGeneration: UInt64 = 0
    private var visibleTracksByScope: [ViewportScope: [String: VisibleTrackEntry]] = [:]
    private var visibleTrackSeq: UInt64 = 0
    private var scopeTrackListByScope: [ViewportScope: [Track]] = [:]
    private var activeLibrarySection: LibraryViewportSection = .likedSongs
    private var collectionScopeStackByTab: [AppTab: [String]] = [:]
    private var activePrewarmSignature: String?
    private var isResolvingColdPlaybackTrack: Bool = false
    private var coldResolveGeneration: UInt64 = 0
    private var likedTrackKeys: Set<String> = []
    private var collectionCache: [CollectionCacheKey: CachedCollectionEntry] = [:]
    private var collectionCacheSeq: UInt64 = 0
    private let collectionCacheMaxEntries = 24
    private let collectionCacheHardTTL: TimeInterval = 600
    private let collectionCacheSoftTTL: TimeInterval = 120
    private let qualityStorageKey = "muzak.ios.audioQuality"
    private let voiceInterruptionSettingsStorageKey = "muzak.ios.voiceInterruptionSettings"

    var currentQueueItem: QueueItem? {
        guard let idx = currentIndex, queue.indices.contains(idx) else { return nil }
        return queue[idx]
    }

    var currentTrack: Track? {
        currentQueueItem?.track
    }

    init(player: AudioPlayerController? = nil) {
        let resolvedPlayer = player ?? AudioPlayerController()
        self.player = resolvedPlayer
        self.isDemoMode = DemoData.isDemoMode

        if let storedQuality = UserDefaults.standard.string(forKey: qualityStorageKey),
           let parsed = AudioQuality(rawValue: storedQuality) {
            self.audioQuality = parsed
        }
        if let data = UserDefaults.standard.data(forKey: voiceInterruptionSettingsStorageKey),
           let parsed = try? JSONDecoder().decode(VoiceInterruptionSettings.self, from: data) {
            self.voiceInterruptionSettings = parsed
        }
        resolvedPlayer.applyVoiceInterruptionSettings(self.voiceInterruptionSettings)

        resolvedPlayer.onTrackEnded = { [weak self] in
            self?.handleTrackEnded()
        }
        resolvedPlayer.onNextCommand = { [weak self] in
            self?.playNext()
        }
        resolvedPlayer.onPreviousCommand = { [weak self] in
            self?.playPrevious()
        }
        resolvedPlayer.onPlaybackError = { [weak self] message in
            self?.showToast(message)
        }

        if isDemoMode {
            bootstrapDemoState()
        } else {
            hydrateFromDiskCache(for: activeProvider)
        }
    }

    // MARK: - Bootstrap

    func bootstrap() async {
        if isDemoMode { return }
        _ = try? LocalHlsProxy.shared.ensureStarted()
        if activeProvider == .youtubeMusic {
            YouTubeJsCipherSolver.shared.warmUpInBackground()
        }
        do {
            try await MuzakCoreBridge.shared.initializeIfNeeded()
            async let auth = MuzakCoreBridge.shared.authStatus()
            async let eq = MuzakCoreBridge.shared.getEq()
            let (loadedAuth, loadedEq) = try await (auth, eq)
            authStatus = loadedAuth
            eqSettings = loadedEq
            player.applyEq(loadedEq)

            if !authStatus.ytm.authenticated && authStatus.spotify.authenticated {
                if activeProvider != .spotify {
                    visibleTracksByScope.removeAll()
                    cancelActiveViewportPrewarm()
                    activeProvider = .spotify
                    hydrateFromDiskCache(for: .spotify)
                }
            }

            if authStatus.ytm.authenticated {
                startCipherSolverWarmup()
            }

            scheduleActiveViewportPrewarm(immediate: true)

            await reloadActiveProviderContent()
        } catch {
            homeError = error.localizedDescription
        }
    }

    func handleForegroundReturn() {
        LocalHlsProxy.shared.handleForegroundReturn()
        if !isDemoMode && authStatus.ytm.authenticated && !YouTubeJsCipherSolver.shared.isReady {
            startCipherSolverWarmup()
        }
    }

    private func startCipherSolverWarmup() {
        guard !isDemoMode, authStatus.ytm.authenticated else { return }
        YouTubeJsCipherSolver.shared.warmUpInBackground { [weak self] in
            Task { @MainActor [weak self] in
                guard let self, self.authStatus.ytm.authenticated else { return }
                self.scheduleActiveViewportPrewarm(immediate: true)
                self.prewarmUpcomingQueueTracks()
            }
        }
    }

    private func hydrateFromDiskCache(for provider: MusicProvider) {
        if let cachedHome = MuzakDiskCache.shared.loadHome(provider: provider) {
            homeShelves = cachedHome
        } else {
            homeShelves = []
        }

        if let cachedLibrary = MuzakDiskCache.shared.loadLibrary(provider: provider) {
            likeOverrides.removeAll()
            likedSongs = cachedLibrary.likedSongs
            likedTrackKeys = Set(cachedLibrary.likedSongs.map(\.trackKey))
            playlists = cachedLibrary.playlists
            libraryAlbums = cachedLibrary.albums
            libraryArtists = cachedLibrary.artists
        } else {
            likeOverrides.removeAll()
            likedSongs = []
            likedTrackKeys = []
            playlists = []
            libraryAlbums = []
            libraryArtists = []
        }

        if let cachedHistory = MuzakDiskCache.shared.loadHistory(provider: provider) {
            historySections = cachedHistory
        } else {
            historySections = []
        }
    }

    private func invalidateProviderContentGenerations() {
        homeGeneration &+= 1
        libraryCoreGeneration &+= 1
        historyGeneration &+= 1
        likeSessionGeneration &+= 1
        collectionCacheGeneration &+= 1
    }

    private func reloadActiveProviderContent() async {
        async let home: Void = loadHome()
        async let lib: Void = loadLibraryCore()
        async let hist: Void = loadHistory()
        _ = await (home, lib, hist)
    }

    private func bootstrapDemoState() {
        authStatus = DemoData.authStatus
        homeShelves = DemoData.homeShelves
        likedSongs = DemoData.likedSongs
        likedTrackKeys = Set(DemoData.likedSongs.map(\.trackKey))
        playlists = DemoData.playlists
        libraryAlbums = DemoData.libraryAlbums
        libraryArtists = DemoData.libraryArtists
        historySections = DemoData.historySections

        queue = [
            QueueItem(track: DemoData.instantCrushShort),
            QueueItem(track: DemoData.letItHappen),
            QueueItem(track: DemoData.youveChanged),
            QueueItem(track: DemoData.weirdFishes),
            QueueItem(track: DemoData.digitalLove),
            QueueItem(track: DemoData.getLucky),
        ]
        currentIndex = 0
        playingFromContext = "Liked Songs"
        player.loadDemoTrack(DemoData.instantCrushShort, initialElapsed: 142, autoplay: true)

        if let screen = DemoData.initialDemoScreen {
            switch screen {
            case .home:
                selectedTab = .home
            case .search:
                selectedTab = .search
                searchQuery = "Daft Punk"
                searchFilter = .all
                searchResponse = DemoData.search(query: "Daft Punk", filter: .all, likedSongs: likedSongs)
            case .artist:
                selectedTab = .search
                searchQuery = "Daft Punk"
                searchResponse = DemoData.search(query: "Daft Punk", filter: .all, likedSongs: likedSongs)
                searchPath.append(DemoData.daftPunkArtist.route)
            case .liked:
                selectedTab = .library
                libraryPath.append(LikedSongsRoute())
            case .nowplaying:
                selectedTab = .home
                showNowPlaying = true
            }
        }
    }

    // MARK: - Navigation & Viewport Tracking

    var currentActiveScope: ViewportScope {
        let hasCollectionPath: Bool
        switch selectedTab {
        case .home:
            hasCollectionPath = !homePath.isEmpty
        case .search:
            hasCollectionPath = !searchPath.isEmpty
        case .library:
            hasCollectionPath = !libraryPath.isEmpty
        }
        if hasCollectionPath, let topKey = collectionScopeStackByTab[selectedTab]?.last {
            return .collection(topKey)
        }
        switch selectedTab {
        case .home:
            return .home
        case .search:
            return .search
        case .library:
            return .library
        }
    }

    func viewportTrackAppeared(_ track: Track, in scope: ViewportScope) {
        guard !isDemoMode, track.provider == .youtubeMusic, !track.videoId.isEmpty else { return }
        if visibleTracksByScope[scope]?[track.videoId] != nil {
            visibleTracksByScope[scope]?[track.videoId]?.track = track
            visibleTracksByScope[scope]?[track.videoId]?.count += 1
        } else {
            visibleTrackSeq &+= 1
            visibleTracksByScope[scope, default: [:]][track.videoId] = VisibleTrackEntry(
                track: track,
                count: 1,
                firstSeenSeq: visibleTrackSeq
            )
        }
        if scope == currentActiveScope {
            scheduleActiveViewportPrewarm(immediate: false)
        }
    }

    func viewportTrackDisappeared(videoId: String, in scope: ViewportScope) {
        guard !isDemoMode, !videoId.isEmpty else { return }
        guard let currentCount = visibleTracksByScope[scope]?[videoId]?.count else { return }
        if currentCount <= 1 {
            visibleTracksByScope[scope]?.removeValue(forKey: videoId)
            if visibleTracksByScope[scope]?.isEmpty == true {
                visibleTracksByScope.removeValue(forKey: scope)
            }
        } else {
            visibleTracksByScope[scope]?[videoId]?.count = currentCount - 1
        }
        if scope == currentActiveScope {
            scheduleActiveViewportPrewarm(immediate: false)
        }
    }

    func setViewportContextTracks(_ tracks: [Track], for scope: ViewportScope) {
        scopeTrackListByScope[scope] = tracks
        if scope == currentActiveScope {
            scheduleActiveViewportPrewarm(immediate: false)
        }
    }

    func setActiveLibrarySection(_ section: LibraryViewportSection) {
        activeLibrarySection = section
        if currentActiveScope == .library {
            scheduleActiveViewportPrewarm(immediate: false)
        }
    }

    func collectionDidAppear(scopeKey: String, in tab: AppTab) {
        var stack = collectionScopeStackByTab[tab] ?? []
        stack.removeAll { $0 == scopeKey }
        stack.append(scopeKey)
        collectionScopeStackByTab[tab] = stack
        if tab == selectedTab {
            scheduleActiveViewportPrewarm(immediate: true)
        }
    }

    func collectionDidDisappear(scopeKey: String, in tab: AppTab) {
        collectionScopeStackByTab[tab]?.removeAll { $0 == scopeKey }
        if !(collectionScopeStackByTab[tab]?.contains(scopeKey) ?? false) {
            let scope = ViewportScope.collection(scopeKey)
            visibleTracksByScope[scope] = nil
            scopeTrackListByScope[scope] = nil
        }
        if tab == selectedTab {
            scheduleActiveViewportPrewarm()
        }
    }

    func popTabToRoot(_ tab: AppTab) {
        clearCollectionScopeStack(for: tab)
        switch tab {
        case .home:
            if !homePath.isEmpty {
                homePath = NavigationPath()
            }
        case .search:
            if !searchPath.isEmpty {
                searchPath = NavigationPath()
            }
        case .library:
            if !libraryPath.isEmpty {
                libraryPath = NavigationPath()
            }
        }
        if tab == selectedTab {
            scheduleActiveViewportPrewarm(immediate: true)
        }
    }

    private func clearCollectionScopeStack(for tab: AppTab) {
        if let poppedKeys = collectionScopeStackByTab[tab] {
            for key in poppedKeys {
                let scope = ViewportScope.collection(key)
                visibleTracksByScope[scope] = nil
                scopeTrackListByScope[scope] = nil
            }
        }
        collectionScopeStackByTab[tab] = []
    }

    func openCollection(_ route: CollectionRoute, dismissNowPlaying: Bool = false) {
        if dismissNowPlaying {
            showNowPlaying = false
        }
        switch selectedTab {
        case .home:
            homePath.append(route)
        case .search:
            searchPath.append(route)
        case .library:
            libraryPath.append(route)
        }
    }

    func openArtist(for track: Track, dismissNowPlaying: Bool = false) {
        guard let browseId = track.artistBrowseId, !browseId.isEmpty else {
            showToast("Artist page unavailable")
            return
        }
        openCollection(
            CollectionRoute(
                browseId: browseId,
                provider: track.provider,
                kind: .artist,
                titleHint: track.artist,
                thumbnailUrlHint: track.thumbnailUrl
            ),
            dismissNowPlaying: dismissNowPlaying
        )
    }

    func openAlbum(for track: Track, dismissNowPlaying: Bool = false) {
        guard let browseId = track.albumBrowseId, !browseId.isEmpty else {
            showToast("Album page unavailable")
            return
        }
        openCollection(
            CollectionRoute(
                browseId: browseId,
                provider: track.provider,
                kind: .album,
                titleHint: track.album,
                thumbnailUrlHint: track.thumbnailUrl
            ),
            dismissNowPlaying: dismissNowPlaying
        )
    }

    // MARK: - Data Loading

    func switchProvider(_ provider: MusicProvider) async {
        guard activeProvider != provider else { return }
        invalidateProviderContentGenerations()
        visibleTracksByScope.removeAll()
        cancelActiveViewportPrewarm()
        activeProvider = provider
        homeError = nil
        if !isDemoMode {
            hydrateFromDiskCache(for: provider)
            scheduleActiveViewportPrewarm(immediate: true)
        }
        if !searchQuery.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
            submitSearch()
        }
        await reloadActiveProviderContent()
    }

    func loadHome() async {
        if isDemoMode {
            homeShelves = DemoData.homeShelves
            return
        }
        let requestedProvider = activeProvider
        homeGeneration &+= 1
        let generation = homeGeneration
        isLoadingHome = true
        homeError = nil
        do {
            let response = try await MuzakCoreBridge.shared.getHome(provider: requestedProvider)
            guard requestedProvider == activeProvider && generation == homeGeneration else { return }
            homeShelves = response.shelves
            isLoadingHome = false
            MuzakDiskCache.shared.saveHome(response.shelves, provider: requestedProvider)
            if currentActiveScope == .home {
                scheduleActiveViewportPrewarm(immediate: true)
            }
        } catch {
            guard requestedProvider == activeProvider && generation == homeGeneration else { return }
            homeError = error.localizedDescription
            isLoadingHome = false
        }
    }

    func loadLibrary() async {
        if isDemoMode {
            return
        }
        async let lib: Void = loadLibraryCore()
        async let hist: Void = loadHistory()
        _ = await (lib, hist)
    }

    func loadLibraryCore() async {
        if isDemoMode {
            return
        }
        let requestedProvider = activeProvider
        libraryCoreGeneration &+= 1
        let generation = libraryCoreGeneration
        isLoadingLibrary = true
        do {
            let libRes = try await MuzakCoreBridge.shared.getLibrary(provider: requestedProvider)
            guard requestedProvider == activeProvider && generation == libraryCoreGeneration else { return }
            likeOverrides.removeAll()
            likedSongs = libRes.likedSongs
            likedTrackKeys = Set(libRes.likedSongs.map(\.trackKey))
            playlists = libRes.playlists
            libraryAlbums = libRes.albums
            libraryArtists = libRes.artists
            isLoadingLibrary = false
            MuzakDiskCache.shared.saveLibrary(
                LibraryResponse(
                    likedSongs: likedSongs,
                    playlists: playlists,
                    albums: libraryAlbums,
                    artists: libraryArtists
                ),
                provider: requestedProvider
            )
            if currentActiveScope == .library {
                scheduleActiveViewportPrewarm(immediate: true)
            }
        } catch {
            guard requestedProvider == activeProvider && generation == libraryCoreGeneration else { return }
            showToast(error.localizedDescription)
            isLoadingLibrary = false
        }
    }

    func loadHistory() async {
        if isDemoMode {
            return
        }
        let requestedProvider = activeProvider
        historyGeneration &+= 1
        let generation = historyGeneration
        do {
            let histRes = try await MuzakCoreBridge.shared.getHistory(provider: requestedProvider)
            guard requestedProvider == activeProvider && generation == historyGeneration else { return }
            historySections = histRes.sections
            MuzakDiskCache.shared.saveHistory(histRes.sections, provider: requestedProvider)
            if currentActiveScope == .library {
                scheduleActiveViewportPrewarm(immediate: false)
            }
        } catch {
            guard requestedProvider == activeProvider && generation == historyGeneration else { return }
            showToast(error.localizedDescription)
        }
    }

    func clearSearch() {
        searchTask?.cancel()
        searchGeneration &+= 1
        searchQuery = ""
        searchResponse = SearchResponse(query: "", filter: searchFilter)
        isSearching = false
        visibleTracksByScope[.search] = nil
        if currentActiveScope == .search {
            cancelActiveViewportPrewarm()
        }
    }

    func scheduleSearch() {
        searchTask?.cancel()
        searchGeneration &+= 1
        let generation = searchGeneration
        let query = searchQuery
        let filter = searchFilter
        if query.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
            searchResponse = SearchResponse(query: "", filter: filter)
            isSearching = false
            visibleTracksByScope[.search] = nil
            if currentActiveScope == .search {
                cancelActiveViewportPrewarm()
            }
            return
        }
        searchTask = Task {
            try? await Task.sleep(nanoseconds: 220_000_000)
            guard !Task.isCancelled && generation == searchGeneration else { return }
            await performSearch(query: query, filter: filter, generation: generation)
        }
    }

    func submitSearch() {
        searchTask?.cancel()
        searchGeneration &+= 1
        let generation = searchGeneration
        let query = searchQuery
        let filter = searchFilter
        if query.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
            searchResponse = SearchResponse(query: "", filter: filter)
            isSearching = false
            visibleTracksByScope[.search] = nil
            if currentActiveScope == .search {
                cancelActiveViewportPrewarm()
            }
            return
        }
        searchTask = Task {
            await performSearch(query: query, filter: filter, generation: generation)
        }
    }

    private func performSearch(query: String, filter: SearchFilter, generation: UInt64) async {
        let trimmed = query.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else {
            if generation == searchGeneration {
                searchResponse = SearchResponse(query: "", filter: filter)
                isSearching = false
            }
            return
        }
        if isDemoMode {
            if generation == searchGeneration {
                searchResponse = DemoData.search(query: trimmed, filter: filter, likedSongs: likedSongs)
                isSearching = false
            }
            return
        }
        let requestedProvider = activeProvider
        isSearching = true
        do {
            let response = try await MuzakCoreBridge.shared.search(
                query: trimmed,
                filter: filter,
                provider: requestedProvider
            )
            guard !Task.isCancelled,
                  generation == searchGeneration,
                  requestedProvider == activeProvider else { return }
            searchResponse = response
            isSearching = false
            if currentActiveScope == .search {
                scheduleActiveViewportPrewarm(immediate: true)
            }
        } catch {
            guard !Task.isCancelled,
                  generation == searchGeneration,
                  requestedProvider == activeProvider else { return }
            showToast(error.localizedDescription)
            isSearching = false
        }
    }

    func cachedCollection(for route: CollectionRoute) -> (response: CollectionResponse, needsBackgroundRefresh: Bool)? {
        if isDemoMode {
            return (DemoData.collection(for: route.browseId, likedSongs: likedSongs), false)
        }
        let key = CollectionCacheKey(provider: route.provider, browseId: route.browseId)
        guard var entry = collectionCache[key] else { return nil }
        let age = Date().timeIntervalSince(entry.storedAt)
        if age >= collectionCacheHardTTL {
            collectionCache.removeValue(forKey: key)
            return nil
        }
        collectionCacheSeq &+= 1
        entry.accessSeq = collectionCacheSeq
        collectionCache[key] = entry
        return (syncCollectionLikes(entry.response), age >= collectionCacheSoftTTL)
    }

    func loadCollection(_ route: CollectionRoute, forceRefresh: Bool = false) async throws -> CollectionResponse {
        if isDemoMode {
            return DemoData.collection(for: route.browseId, likedSongs: likedSongs)
        }
        if !forceRefresh, let cached = cachedCollection(for: route), !cached.needsBackgroundRefresh {
            return cached.response
        }
        let cacheGen = collectionCacheGeneration
        let response = try await MuzakCoreBridge.shared.browseCollection(
            browseId: route.browseId,
            provider: route.provider,
            kind: route.kind
        )
        if cacheGen == collectionCacheGeneration {
            storeCollectionInCache(response, for: route)
        }
        return syncCollectionLikes(response)
    }

    private func storeCollectionInCache(_ response: CollectionResponse, for route: CollectionRoute) {
        let key = CollectionCacheKey(provider: route.provider, browseId: route.browseId)
        collectionCacheSeq &+= 1
        collectionCache[key] = CachedCollectionEntry(
            response: response,
            storedAt: Date(),
            accessSeq: collectionCacheSeq
        )
        while collectionCache.count > collectionCacheMaxEntries {
            if let lruKey = collectionCache.min(by: { $0.value.accessSeq < $1.value.accessSeq })?.key {
                collectionCache.removeValue(forKey: lruKey)
            } else {
                break
            }
        }
    }

    private func syncCollectionLikes(_ response: CollectionResponse) -> CollectionResponse {
        var synced = response
        synced.detail.tracks = response.detail.tracks.map { withSyncedLike($0) }
        synced.likedSongs = response.likedSongs.map { withSyncedLike($0) }.filter(\.isLiked)
        return synced
    }

    private func invalidatePlaylistCollectionCache(provider: MusicProvider, playlistId: String, browseId: String? = nil) {
        collectionCacheGeneration &+= 1
        var ids = Set<String>([playlistId])
        if let browseId, !browseId.isEmpty {
            ids.insert(browseId)
        }
        if !playlistId.hasPrefix("VL") {
            ids.insert("VL\(playlistId)")
        } else {
            let stripped = String(playlistId.dropFirst(2))
            if !stripped.isEmpty {
                ids.insert(stripped)
            }
        }
        if let browseId, browseId.hasPrefix("VL") {
            let stripped = String(browseId.dropFirst(2))
            if !stripped.isEmpty {
                ids.insert(stripped)
            }
        }
        for id in ids {
            collectionCache.removeValue(forKey: CollectionCacheKey(provider: provider, browseId: id))
        }
    }

    private func clearCachedCollections(for provider: MusicProvider) {
        collectionCacheGeneration &+= 1
        collectionCache = collectionCache.filter { $0.key.provider != provider }
    }

    func loadMoreArtistTracks(browseId: String, provider: MusicProvider) async throws -> [Track] {
        if isDemoMode {
            return DemoData.moreArtistTracks(for: browseId)
        }
        return try await MuzakCoreBridge.shared.loadMoreArtistTracks(browseId: browseId, provider: provider).tracks
    }

    // MARK: - Playback & Queue

    private func resolvedPlayingContext(explicit: String?, track: Track?) -> String {
        if let explicit {
            let trimmed = explicit.trimmingCharacters(in: .whitespacesAndNewlines)
            if !trimmed.isEmpty {
                return trimmed
            }
        }
        if case .collection = currentActiveScope,
           let album = track?.album?.trimmingCharacters(in: .whitespacesAndNewlines),
           !album.isEmpty {
            return album
        }
        switch selectedTab {
        case .home:
            return "Listen Now"
        case .search:
            return "Search"
        case .library:
            switch activeLibrarySection {
            case .likedSongs:
                return "Liked Songs"
            case .playlists:
                return "Playlists"
            case .albums:
                return "Albums"
            case .artists:
                return "Artists"
            case .history:
                return "History"
            }
        }
    }

    func playTrack(_ track: Track, in contextTracks: [Track]? = nil, contextName: String? = nil) {
        upNextTask?.cancel()
        let resolvedTrack = withSyncedLike(track)
        isShuffled = false
        playingFromContext = resolvedPlayingContext(explicit: contextName, track: resolvedTrack)
        if let contextTracks, !contextTracks.isEmpty {
            let synced = contextTracks.map { QueueItem(track: withSyncedLike($0)) }
            queue = synced
            if let idx = synced.firstIndex(where: { $0.track.isSameTrack(as: resolvedTrack) }) {
                currentIndex = idx
            } else {
                queue.insert(QueueItem(track: resolvedTrack), at: 0)
                currentIndex = 0
            }
        } else {
            let item = QueueItem(track: resolvedTrack)
            queue = [item]
            currentIndex = 0
            fetchUpNext(for: resolvedTrack, expectedQueueItemId: item.id)
        }
        startCurrentTrack()
    }

    func playTracks(_ tracks: [Track], shuffle: Bool = false, contextName: String? = nil) {
        guard !tracks.isEmpty else { return }
        upNextTask?.cancel()
        var list = tracks.map { QueueItem(track: withSyncedLike($0)) }
        if shuffle {
            list.shuffle()
        }
        isShuffled = shuffle
        playingFromContext = resolvedPlayingContext(explicit: contextName, track: tracks.first)
        queue = list
        currentIndex = 0
        startCurrentTrack()
    }

    func toggleShuffle() {
        isShuffled.toggle()
        if isShuffled, let idx = currentIndex, idx + 2 < queue.count {
            let upcomingStart = idx + 1
            var upcoming = Array(queue[upcomingStart...])
            upcoming.shuffle()
            queue.replaceSubrange(upcomingStart..., with: upcoming)
            prewarmUpcomingQueueTracks()
        }
    }

    func cycleRepeatMode() {
        switch repeatMode {
        case .off:
            repeatMode = .all
        case .all:
            repeatMode = .one
        case .one:
            repeatMode = .off
        }
    }

    func jumpToQueueIndex(_ index: Int) {
        guard queue.indices.contains(index) else { return }
        currentIndex = index
        startCurrentTrack()
    }

    func handleTrackEnded() {
        guard currentIndex != nil, !queue.isEmpty else { return }
        if repeatMode == .one {
            startCurrentTrack()
        } else {
            playNext()
        }
    }

    func playNext() {
        guard let idx = currentIndex, !queue.isEmpty else { return }
        if idx + 1 < queue.count {
            currentIndex = idx + 1
            startCurrentTrack()
        } else if repeatMode == .all {
            currentIndex = 0
            startCurrentTrack()
        } else {
            player.pause()
        }
    }

    func playPrevious() {
        if player.currentTime > 3.0 {
            player.seek(to: 0)
            return
        }
        guard let idx = currentIndex, !queue.isEmpty else { return }
        if idx > 0 {
            currentIndex = idx - 1
            startCurrentTrack()
        } else {
            player.seek(to: 0)
        }
    }

    func insertPlayNext(_ track: Track) {
        let item = QueueItem(track: withSyncedLike(track))
        if let idx = currentIndex {
            let target = min(idx + 1, queue.count)
            queue.insert(item, at: target)
            prewarmUpcomingQueueTracks()
        } else {
            queue = [item]
            currentIndex = 0
            startCurrentTrack()
        }
        showToast("Playing next")
    }

    func appendToQueue(_ track: Track) {
        let item = QueueItem(track: withSyncedLike(track))
        if currentIndex == nil {
            queue = [item]
            currentIndex = 0
            startCurrentTrack()
        } else {
            queue.append(item)
            prewarmUpcomingQueueTracks()
        }
        showToast("Added to queue")
    }

    func removeFromQueue(at offsets: IndexSet) {
        upNextTask?.cancel()
        guard let currentIdx = currentIndex else {
            queue.remove(atOffsets: offsets)
            return
        }
        let removingCurrent = offsets.contains(currentIdx)
        let shiftedBefore = offsets.filter { $0 < currentIdx }.count
        queue.remove(atOffsets: offsets)

        if queue.isEmpty {
            startTrackTask?.cancel()
            prewarmNextItemTask?.cancel()
            queuePrewarmGeneration &+= 1
            currentIndex = nil
            player.stopPlayback(clearTrack: true)
            if isResolvingColdPlaybackTrack {
                coldResolveGeneration &+= 1
                isResolvingColdPlaybackTrack = false
                scheduleActiveViewportPrewarm()
            }
        } else if removingCurrent {
            let nextIdx = min(currentIdx - shiftedBefore, queue.count - 1)
            currentIndex = nextIdx
            startCurrentTrack()
        } else {
            currentIndex = currentIdx - shiftedBefore
            prewarmUpcomingQueueTracks()
        }
    }

    func moveQueueItems(from source: IndexSet, to destination: Int) {
        let playingId = currentQueueItem?.id
        queue.move(fromOffsets: source, toOffset: destination)
        if let playingId, let newIdx = queue.firstIndex(where: { $0.id == playingId }) {
            currentIndex = newIdx
        }
        prewarmUpcomingQueueTracks()
    }

    func clearUpNext() {
        upNextTask?.cancel()
        guard let currentIdx = currentIndex, queue.indices.contains(currentIdx) else { return }
        let current = queue[currentIdx]
        queue = [current]
        currentIndex = 0
        prewarmUpcomingQueueTracks()
    }

    private func startCurrentTrack(bypassCache: Bool = false) {
        startTrackTask?.cancel()
        prewarmNextItemTask?.cancel()
        queuePrewarmGeneration &+= 1
        guard let item = currentQueueItem else { return }
        let track = item.track
        let expectedItemId = item.id

        if isDemoMode {
            player.loadDemoTrack(track, initialElapsed: 0, autoplay: true)
            return
        }

        let quality = audioQuality
        let freshResolveHandler: (() -> Void)? = bypassCache ? nil : { [weak self] in
            guard let self, self.currentQueueItem?.id == expectedItemId else { return }
            self.startCurrentTrack(bypassCache: true)
        }

        let isSolverReady = authStatus.ytm.authenticated && YouTubeJsCipherSolver.shared.isReady
        let requirePremium = Self.shouldRequirePremium(
            videoId: track.videoId,
            quality: quality,
            isSolverReady: isSolverReady
        )

        if !bypassCache,
           track.provider == .youtubeMusic,
           let prepared = LocalHlsProxy.shared.instantPreparedStream(
               videoId: track.videoId,
               quality: quality,
               requirePremium: requirePremium
           ) {
            if isResolvingColdPlaybackTrack {
                coldResolveGeneration &+= 1
                isResolvingColdPlaybackTrack = false
                scheduleActiveViewportPrewarm()
            }
            let instantStream = ResolvedStream.http(
                url: prepared.localPlaylistUrl,
                fallbackUrl: prepared.fallbackUrl,
                userAgent: prepared.userAgent,
                codec: prepared.codec,
                bitrateKbps: prepared.bitrateKbps,
                durationSecs: prepared.durationSecs ?? track.durationSecs,
                ext: "m3u8"
            )
            player.loadHttpStream(
                track: track,
                stream: instantStream,
                quality: quality,
                onNeedsFreshResolve: freshResolveHandler
            )
            guard currentQueueItem?.id == expectedItemId else { return }
            prewarmUpcomingQueueTracks()
            startTrackTask = Task { [weak self] in
                guard let self, !Task.isCancelled, self.currentQueueItem?.id == expectedItemId else { return }
                _ = try? await MuzakCoreBridge.shared.recordHistory(track: track)
            }
            return
        }

        coldResolveGeneration &+= 1
        let coldGen = coldResolveGeneration
        isResolvingColdPlaybackTrack = true
        cancelActiveViewportPrewarm()

        player.prepareForIncomingTrack(track)

        startTrackTask = Task { [weak self] in
            defer {
                if let self, self.coldResolveGeneration == coldGen, self.isResolvingColdPlaybackTrack {
                    self.isResolvingColdPlaybackTrack = false
                    self.scheduleActiveViewportPrewarm()
                }
            }
            do {
                guard let self else { return }
                let stream = try await self.resolvePlaybackStream(
                    track: track,
                    quality: quality,
                    bypassCache: bypassCache,
                    isPrewarm: false
                )
                guard !Task.isCancelled, self.currentQueueItem?.id == expectedItemId else { return }
                await self.player.loadStream(
                    track: track,
                    stream: stream,
                    quality: quality,
                    onNeedsFreshResolve: freshResolveHandler
                )
                guard !Task.isCancelled, self.currentQueueItem?.id == expectedItemId else { return }
                self.prewarmUpcomingQueueTracks()
                if self.coldResolveGeneration == coldGen && self.isResolvingColdPlaybackTrack {
                    self.isResolvingColdPlaybackTrack = false
                    self.scheduleActiveViewportPrewarm()
                }
                _ = try? await MuzakCoreBridge.shared.recordHistory(track: track)
            } catch {
                guard let self, !Task.isCancelled, !(error is CancellationError) else { return }
                if self.currentQueueItem?.id == expectedItemId {
                    self.player.failIncomingTrack(error.localizedDescription)
                }
                self.showToast(error.localizedDescription)
            }
        }
    }

    private func resolvePlaybackStream(
        track: Track,
        quality: AudioQuality,
        bypassCache: Bool,
        isPrewarm: Bool
    ) async throws -> ResolvedStream {
        try await Self.resolvePlaybackStream(
            track: track,
            quality: quality,
            isYtmAuthenticated: authStatus.ytm.authenticated,
            bypassCache: bypassCache,
            isPrewarm: isPrewarm
        )
    }

    nonisolated private static func shouldRequirePremium(
        videoId: String,
        quality: AudioQuality,
        isSolverReady: Bool
    ) -> Bool {
        guard isSolverReady, quality != .standard else { return false }
        return !YouTubeJsCipherSolver.shared.hasKnownNonPremiumFallback(videoId: videoId, quality: quality)
    }

    nonisolated private static func resolvePlaybackStream(
        track: Track,
        quality: AudioQuality,
        isYtmAuthenticated: Bool,
        bypassCache: Bool,
        isPrewarm: Bool
    ) async throws -> ResolvedStream {
        switch track.provider {
        case .spotify:
            return try await MuzakCoreBridge.shared.resolveStream(
                track: track,
                quality: quality,
                bypassCache: bypassCache,
                usePrewarmQueue: isPrewarm
            )

        case .youtubeMusic:
            let isSolverReady = isYtmAuthenticated && YouTubeJsCipherSolver.shared.isReady
            if !bypassCache {
                let requirePremium = Self.shouldRequirePremium(
                    videoId: track.videoId,
                    quality: quality,
                    isSolverReady: isSolverReady
                )
                if let prepared = LocalHlsProxy.shared.instantPreparedStream(
                    videoId: track.videoId,
                    quality: quality,
                    requirePremium: requirePremium
                ) {
                    return .http(
                        url: prepared.localPlaylistUrl,
                        fallbackUrl: prepared.fallbackUrl,
                        userAgent: prepared.userAgent,
                        codec: prepared.codec,
                        bitrateKbps: prepared.bitrateKbps,
                        durationSecs: prepared.durationSecs ?? track.durationSecs,
                        ext: "m3u8"
                    )
                }
            }

            if isSolverReady {
                do {
                    try Task.checkCancellation()
                    let deciphered = try await YouTubeJsCipherSolver.shared.resolvePremiumStream(
                        videoId: track.videoId,
                        quality: quality,
                        bypassCache: bypassCache,
                        usePrewarmQueue: isPrewarm
                    )
                    try Task.checkCancellation()
                    let prepared = try await LocalHlsProxy.shared.prepareFmp4Stream(
                        deciphered,
                        fallbackUrl: nil,
                        prewarmSegment0: true
                    )
                    return .http(
                        url: prepared.localPlaylistUrl,
                        fallbackUrl: nil,
                        userAgent: prepared.userAgent,
                        codec: prepared.codec,
                        bitrateKbps: prepared.bitrateKbps,
                        durationSecs: prepared.durationSecs ?? track.durationSecs,
                        ext: "m3u8"
                    )
                } catch is CancellationError {
                    throw CancellationError()
                } catch {
                    YouTubeJsCipherSolver.shared.markNonPremiumFallback(videoId: track.videoId, quality: quality)
                    // Fall through to VISIONOS HLS.
                }
            }

            try Task.checkCancellation()
            if !bypassCache,
               let existing = LocalHlsProxy.shared.instantPreparedStream(
                   videoId: track.videoId,
                   quality: quality,
                   requirePremium: false
               ) {
                return .http(
                    url: existing.localPlaylistUrl,
                    fallbackUrl: existing.fallbackUrl,
                    userAgent: existing.userAgent,
                    codec: existing.codec,
                    bitrateKbps: existing.bitrateKbps,
                    durationSecs: existing.durationSecs ?? track.durationSecs,
                    ext: "m3u8"
                )
            }

            let rawStream = try await MuzakCoreBridge.shared.resolveStream(
                track: track,
                quality: quality,
                bypassCache: bypassCache,
                usePrewarmQueue: isPrewarm
            )
            try Task.checkCancellation()

            if case .http(let url, let fallbackUrl, let userAgent, let codec, let bitrateKbps, let durationSecs, let ext) = rawStream,
               ext.lowercased() == "m3u8" || url.lowercased().contains(".m3u8") {
                do {
                    let prepared = try await LocalHlsProxy.shared.prepareHlsStream(
                        videoId: track.videoId,
                        quality: quality,
                        playlistUrl: url,
                        fallbackUrl: fallbackUrl ?? url,
                        userAgent: userAgent,
                        codec: codec,
                        bitrateKbps: bitrateKbps,
                        durationSecs: durationSecs,
                        prewarmInitialSegments: true
                    )
                    return .http(
                        url: prepared.localPlaylistUrl,
                        fallbackUrl: url,
                        userAgent: userAgent,
                        codec: codec,
                        bitrateKbps: bitrateKbps,
                        durationSecs: prepared.durationSecs ?? durationSecs,
                        ext: "m3u8"
                    )
                } catch is CancellationError {
                    throw CancellationError()
                } catch {
                    return rawStream
                }
            }

            return rawStream
        }
    }

    nonisolated private static func prewarmTracksIntoProxy(
        _ tracks: [Track],
        quality: AudioQuality,
        isYtmAuthenticated: Bool,
        maxConcurrency: Int
    ) async {
        guard !tracks.isEmpty, maxConcurrency > 0 else { return }
        _ = try? LocalHlsProxy.shared.ensureStarted()

        await withTaskGroup(of: Void.self) { group in
            var nextIndex = 0
            let initialCount = min(maxConcurrency, tracks.count)
            for _ in 0..<initialCount {
                let track = tracks[nextIndex]
                nextIndex += 1
                group.addTask {
                    guard !Task.isCancelled else { return }
                    _ = try? await Self.resolvePlaybackStream(
                        track: track,
                        quality: quality,
                        isYtmAuthenticated: isYtmAuthenticated,
                        bypassCache: false,
                        isPrewarm: true
                    )
                }
            }
            while await group.next() != nil {
                guard !Task.isCancelled, nextIndex < tracks.count else { continue }
                let track = tracks[nextIndex]
                nextIndex += 1
                group.addTask {
                    guard !Task.isCancelled else { return }
                    _ = try? await Self.resolvePlaybackStream(
                        track: track,
                        quality: quality,
                        isYtmAuthenticated: isYtmAuthenticated,
                        bypassCache: false,
                        isPrewarm: true
                    )
                }
            }
        }
    }

    private func prewarmUpcomingQueueTracks() {
        prewarmNextItemTask?.cancel()
        queuePrewarmGeneration &+= 1
        let generation = queuePrewarmGeneration

        guard !isDemoMode, let idx = currentIndex, queue.indices.contains(idx) else {
            player.clearPrewarmedTrack()
            return
        }

        let quality = audioQuality
        let isYtmAuthenticated = authStatus.ytm.authenticated
        let expectedCurrentId = queue[idx].id

        var seenIds = Set<String>()
        var upcomingYtmTracks: [Track] = []
        upcomingYtmTracks.reserveCapacity(3)
        for item in queue.dropFirst(idx + 1) where item.track.provider == .youtubeMusic {
            guard !item.track.videoId.isEmpty, seenIds.insert(item.track.videoId).inserted else { continue }
            upcomingYtmTracks.append(item.track)
            if upcomingYtmTracks.count >= 3 { break }
        }

        let rustPrewarmIds = upcomingYtmTracks.map(\.videoId)
        if !rustPrewarmIds.isEmpty {
            MuzakCoreBridge.shared.prewarmStreams(videoIds: rustPrewarmIds, quality: quality)
        }

        let nextIndex = idx + 1
        let nextYtmItem: QueueItem? = {
            guard queue.indices.contains(nextIndex), queue[nextIndex].track.provider == .youtubeMusic else {
                return nil
            }
            return queue[nextIndex]
        }()

        if nextYtmItem == nil {
            player.clearPrewarmedTrack()
        }

        guard !upcomingYtmTracks.isEmpty else { return }

        let expectedNextId = nextYtmItem?.id
        let nextTrack = nextYtmItem?.track

        prewarmNextItemTask = Task { [weak self] in
            try? await Task.sleep(nanoseconds: 350_000_000)
            guard let self,
                  !Task.isCancelled,
                  self.queuePrewarmGeneration == generation,
                  self.currentQueueItem?.id == expectedCurrentId,
                  self.audioQuality == quality else { return }

            if let nextTrack, let expectedNextId {
                if let stream = try? await Self.resolvePlaybackStream(
                    track: nextTrack,
                    quality: quality,
                    isYtmAuthenticated: isYtmAuthenticated,
                    bypassCache: false,
                    isPrewarm: true
                ) {
                    guard !Task.isCancelled,
                          self.queuePrewarmGeneration == generation,
                          self.currentQueueItem?.id == expectedCurrentId,
                          let currentIdx = self.currentIndex,
                          self.queue.indices.contains(currentIdx + 1),
                          self.queue[currentIdx + 1].id == expectedNextId,
                          self.audioQuality == quality else { return }

                    self.player.prewarmNextTrack(track: nextTrack, stream: stream, quality: quality)
                }
            }

            guard !Task.isCancelled,
                  self.queuePrewarmGeneration == generation,
                  self.currentQueueItem?.id == expectedCurrentId,
                  self.audioQuality == quality else { return }

            let remainingTracks: [Track]
            if let nextTrack {
                remainingTracks = upcomingYtmTracks.filter { $0.videoId != nextTrack.videoId }
            } else {
                remainingTracks = upcomingYtmTracks
            }
            guard !remainingTracks.isEmpty else { return }

            let isSolverReady = isYtmAuthenticated && YouTubeJsCipherSolver.shared.isReady
            let pendingTracks = remainingTracks.filter { track in
                let requirePremium = Self.shouldRequirePremium(
                    videoId: track.videoId,
                    quality: quality,
                    isSolverReady: isSolverReady
                )
                return LocalHlsProxy.shared.instantPreparedStream(
                    videoId: track.videoId,
                    quality: quality,
                    requirePremium: requirePremium
                ) == nil
            }
            guard !pendingTracks.isEmpty else { return }

            await Self.prewarmTracksIntoProxy(
                pendingTracks,
                quality: quality,
                isYtmAuthenticated: isYtmAuthenticated,
                maxConcurrency: 2
            )
        }
    }

    private func canonicalTracks(for scope: ViewportScope) -> [Track] {
        switch scope {
        case .home:
            return tracksFromHomeShelves(homeShelves)
        case .search:
            var tracks: [Track] = []
            if case .track(let topTrack) = searchResponse.topResult {
                tracks.append(topTrack)
            }
            if let likedMatches = searchResponse.likedMatches {
                tracks.append(contentsOf: likedMatches.tracks)
            }
            tracks.append(contentsOf: searchResponse.songs)
            return tracks
        case .library:
            switch activeLibrarySection {
            case .likedSongs:
                return likedSongs
            case .history:
                return historySections.flatMap(\.tracks)
            case .playlists, .albums, .artists:
                return []
            }
        case .collection(_):
            return scopeTrackListByScope[scope] ?? []
        }
    }

    private func cancelActiveViewportPrewarm() {
        viewportPrewarmDebounceTask?.cancel()
        viewportPrewarmDebounceTask = nil
        visiblePrewarmTask?.cancel()
        visiblePrewarmTask = nil
        visiblePrewarmGeneration &+= 1
        activePrewarmSignature = nil
    }

    private func scheduleActiveViewportPrewarm(immediate: Bool = false) {
        guard !isDemoMode, !isResolvingColdPlaybackTrack else { return }
        viewportPrewarmDebounceTask?.cancel()
        viewportPrewarmDebounceTask = nil

        if immediate {
            executeActiveViewportPrewarm()
        } else {
            viewportPrewarmDebounceTask = Task { [weak self] in
                try? await Task.sleep(nanoseconds: 100_000_000)
                guard let self, !Task.isCancelled else { return }
                self.viewportPrewarmDebounceTask = nil
                self.executeActiveViewportPrewarm()
            }
        }
    }

    private func executeActiveViewportPrewarm() {
        guard !isDemoMode, !isResolvingColdPlaybackTrack else { return }

        let scope = currentActiveScope
        let quality = audioQuality
        let isYtmAuthenticated = authStatus.ytm.authenticated

        let canonical = canonicalTracks(for: scope)
        var canonicalUnique: [Track] = []
        var canonicalIndex: [String: Int] = [:]
        canonicalUnique.reserveCapacity(canonical.count)
        canonicalIndex.reserveCapacity(canonical.count)
        for track in canonical where track.provider == .youtubeMusic && !track.videoId.isEmpty {
            if canonicalIndex[track.videoId] == nil {
                canonicalIndex[track.videoId] = canonicalUnique.count
                canonicalUnique.append(track)
            }
        }

        let visibleEntries = (visibleTracksByScope[scope] ?? [:]).values.filter {
            canonicalIndex[$0.track.videoId] != nil
        }
        let orderedTracks: [Track]
        if !visibleEntries.isEmpty {
            let sortedVisible = visibleEntries.sorted { lhs, rhs in
                let lhsIdx = canonicalIndex[lhs.track.videoId] ?? Int.max
                let rhsIdx = canonicalIndex[rhs.track.videoId] ?? Int.max
                if lhsIdx != rhsIdx {
                    return lhsIdx < rhsIdx
                }
                return lhs.firstSeenSeq < rhs.firstSeenSeq
            }

            var selected = Array(sortedVisible.prefix(16).map(\.track))
            var selectedIds = Set(selected.map(\.videoId))

            if let maxIdx = selected.compactMap({ canonicalIndex[$0.videoId] }).max(),
               maxIdx + 1 < canonicalUnique.count {
                var lookaheadCount = 0
                for candidate in canonicalUnique[(maxIdx + 1)...] {
                    if selectedIds.insert(candidate.videoId).inserted {
                        selected.append(candidate)
                        lookaheadCount += 1
                        if lookaheadCount >= 2 { break }
                    }
                }
            }
            orderedTracks = selected
        } else {
            orderedTracks = Array(canonicalUnique.prefix(16))
        }

        guard !orderedTracks.isEmpty else {
            visiblePrewarmTask?.cancel()
            visiblePrewarmTask = nil
            visiblePrewarmGeneration &+= 1
            activePrewarmSignature = nil
            return
        }

        let isSolverReady = isYtmAuthenticated && YouTubeJsCipherSolver.shared.isReady
        let preferPremium = isSolverReady && quality != .standard

        let pendingTracks = orderedTracks.filter { track in
            let requirePremium = Self.shouldRequirePremium(
                videoId: track.videoId,
                quality: quality,
                isSolverReady: isSolverReady
            )
            return LocalHlsProxy.shared.instantPreparedStream(
                videoId: track.videoId,
                quality: quality,
                requirePremium: requirePremium
            ) == nil
        }

        if pendingTracks.isEmpty {
            visiblePrewarmTask?.cancel()
            visiblePrewarmTask = nil
            visiblePrewarmGeneration &+= 1
            activePrewarmSignature = nil
            return
        }

        let signature = "\(scope.signatureKey)|\(quality.rawValue)|\(preferPremium)|\(pendingTracks.map(\.videoId).joined(separator: ","))"
        if visiblePrewarmTask != nil && activePrewarmSignature == signature {
            return
        }

        if !isSolverReady || quality == .standard {
            MuzakCoreBridge.shared.prewarmStreams(
                videoIds: pendingTracks.map(\.videoId),
                quality: quality
            )
        }

        visiblePrewarmTask?.cancel()
        visiblePrewarmGeneration &+= 1
        let generation = visiblePrewarmGeneration
        activePrewarmSignature = signature

        visiblePrewarmTask = Task.detached(priority: .userInitiated) { [weak self] in
            if !Task.isCancelled {
                let isCurrent = await MainActor.run { [weak self] in
                    self?.visiblePrewarmGeneration == generation
                }
                if isCurrent && !Task.isCancelled {
                    await Self.prewarmTracksIntoProxy(
                        pendingTracks,
                        quality: quality,
                        isYtmAuthenticated: isYtmAuthenticated,
                        maxConcurrency: 4
                    )
                }
            }
            await MainActor.run { [weak self] in
                guard let self, self.visiblePrewarmGeneration == generation else { return }
                self.visiblePrewarmTask = nil
                self.activePrewarmSignature = nil
            }
        }
    }

    private func tracksFromHomeShelves(_ shelves: [HomeShelf]) -> [Track] {
        var result: [Track] = []
        for shelf in shelves {
            for item in shelf.items {
                if case .track(let track) = item {
                    result.append(track)
                }
            }
        }
        return result
    }

    private func fetchUpNext(for track: Track, expectedQueueItemId: UUID) {
        upNextTask?.cancel()
        if isDemoMode { return }
        upNextTask = Task {
            guard let response = try? await MuzakCoreBridge.shared.getUpNext(
                videoId: track.videoId,
                playlistId: track.playlistId,
                provider: track.provider
            ), !Task.isCancelled else { return }
            guard currentQueueItem?.id == expectedQueueItemId,
                  currentTrack?.isSameTrack(as: track) == true else { return }
            let additions = response.tracks
                .filter { !$0.isSameTrack(as: track) }
                .map { QueueItem(track: withSyncedLike($0)) }
            if !additions.isEmpty {
                queue.append(contentsOf: additions)
                prewarmUpcomingQueueTracks()
            }
        }
    }

    // MARK: - Likes, Playlists, Share

    func isTrackLiked(_ track: Track) -> Bool {
        if let override = likeOverrides[track.trackKey] {
            return override
        }
        return likedTrackKeys.contains(track.trackKey) || track.isLiked
    }

    func toggleLike(_ track: Track) {
        let targetLiked = !isTrackLiked(track)
        applyLikeLocally(track: track, liked: targetLiked)

        if isDemoMode {
            showToast(targetLiked ? "Added to Liked Songs" : "Removed from Liked Songs")
            return
        }

        let sessionGen = likeSessionGeneration
        Task {
            do {
                let res = try await MuzakCoreBridge.shared.toggleLike(track: track, liked: targetLiked)
                guard sessionGen == likeSessionGeneration else { return }
                applyLikeLocally(track: track, liked: res.liked)
                if track.provider == activeProvider {
                    MuzakDiskCache.shared.saveLibrary(
                        LibraryResponse(
                            likedSongs: likedSongs,
                            playlists: playlists,
                            albums: libraryAlbums,
                            artists: libraryArtists
                        ),
                        provider: activeProvider
                    )
                }
            } catch {
                guard sessionGen == likeSessionGeneration else { return }
                applyLikeLocally(track: track, liked: !targetLiked)
                showToast(error.localizedDescription)
            }
        }
    }

    private func applyLikeLocally(track: Track, liked: Bool) {
        likeOverrides[track.trackKey] = liked

        if liked {
            likedTrackKeys.insert(track.trackKey)
            if !likedSongs.contains(where: { $0.isSameTrack(as: track) }) {
                var updated = track
                updated.isLiked = true
                likedSongs.insert(updated, at: 0)
            }
        } else {
            likedTrackKeys.remove(track.trackKey)
            likedSongs.removeAll { $0.isSameTrack(as: track) }
        }

        for i in queue.indices where queue[i].track.isSameTrack(as: track) {
            queue[i].track.isLiked = liked
        }

        for sIdx in homeShelves.indices {
            for iIdx in homeShelves[sIdx].items.indices {
                if case .track(var itemTrack) = homeShelves[sIdx].items[iIdx], itemTrack.isSameTrack(as: track) {
                    itemTrack.isLiked = liked
                    homeShelves[sIdx].items[iIdx] = .track(itemTrack)
                }
            }
        }

        if case .track(var topTrack) = searchResponse.topResult, topTrack.isSameTrack(as: track) {
            topTrack.isLiked = liked
            searchResponse.topResult = .track(topTrack)
        }
        for i in searchResponse.songs.indices where searchResponse.songs[i].isSameTrack(as: track) {
            searchResponse.songs[i].isLiked = liked
        }
        if var likedMatches = searchResponse.likedMatches {
            if liked {
                for i in likedMatches.tracks.indices where likedMatches.tracks[i].isSameTrack(as: track) {
                    likedMatches.tracks[i].isLiked = true
                }
                searchResponse.likedMatches = likedMatches
            } else {
                likedMatches.tracks.removeAll { $0.isSameTrack(as: track) }
                searchResponse.likedMatches = likedMatches.tracks.isEmpty ? nil : likedMatches
            }
        }

        for sIdx in historySections.indices {
            for tIdx in historySections[sIdx].tracks.indices where historySections[sIdx].tracks[tIdx].isSameTrack(as: track) {
                historySections[sIdx].tracks[tIdx].isLiked = liked
            }
        }
    }

    private func withSyncedLike(_ track: Track) -> Track {
        var copy = track
        copy.isLiked = isTrackLiked(track)
        return copy
    }

    func createPlaylist(
        title: String,
        description: String?,
        privacy: PlaylistPrivacy,
        seedTrack: Track?
    ) async throws -> BrowseSummary {
        let trimmedTitle = title.trimmingCharacters(in: .whitespacesAndNewlines)
        let provider = seedTrack?.provider ?? activeProvider
        let videoIds = seedTrack.map { [$0.videoId] } ?? []

        if isDemoMode {
            let created = BrowseSummary(
                provider: provider,
                browseId: "demo-pl-\(UUID().uuidString.prefix(8))",
                title: trimmedTitle,
                subtitle: "Playlist · \(videoIds.count) \(videoIds.count == 1 ? "track" : "tracks")",
                kind: .playlist,
                thumbnailUrl: seedTrack?.thumbnailUrl ?? "demo://ardour",
                playlistId: "demo-pl-\(UUID().uuidString.prefix(8))"
            )
            playlists.insert(created, at: 0)
            showToast("Created \(trimmedTitle)")
            return created
        }

        let response = try await MuzakCoreBridge.shared.createPlaylist(
            title: trimmedTitle,
            description: description?.isEmpty == true ? nil : description,
            privacy: privacy,
            videoIds: videoIds,
            provider: provider
        )
        playlists.insert(response.playlist, at: 0)
        if provider == activeProvider {
            MuzakDiskCache.shared.saveLibrary(
                LibraryResponse(
                    likedSongs: likedSongs,
                    playlists: playlists,
                    albums: libraryAlbums,
                    artists: libraryArtists
                ),
                provider: activeProvider
            )
        }
        showToast("Created \(trimmedTitle)")
        return response.playlist
    }

    func addTrack(_ track: Track, to playlist: BrowseSummary) async {
        let playlistId = playlist.playlistId ?? playlist.browseId
        if isDemoMode {
            showToast("Added to \(playlist.title)")
            return
        }
        do {
            _ = try await MuzakCoreBridge.shared.addToPlaylist(
                playlistId: playlistId,
                videoIds: [track.videoId],
                provider: playlist.provider
            )
            invalidatePlaylistCollectionCache(
                provider: playlist.provider,
                playlistId: playlistId,
                browseId: playlist.browseId
            )
            showToast("Added to \(playlist.title)")
        } catch {
            showToast(error.localizedDescription)
        }
    }

    func removeTrack(_ track: Track, fromPlaylistId playlistId: String) async -> Bool {
        if isDemoMode {
            showToast("Removed from playlist")
            return true
        }
        do {
            let res = try await MuzakCoreBridge.shared.removeFromPlaylist(
                playlistId: playlistId,
                items: [(track.videoId, track.setVideoId)],
                provider: track.provider
            )
            if res.removed > 0 {
                invalidatePlaylistCollectionCache(provider: track.provider, playlistId: playlistId)
                showToast("Removed from playlist")
            }
            return res.removed > 0
        } catch {
            showToast(error.localizedDescription)
            return false
        }
    }

    func copyShareLink(track: Track? = nil, browse: BrowseSummary? = nil) {
        if isDemoMode {
            if let track {
                UIPasteboard.general.string = "https://music.youtube.com/watch?v=\(track.videoId)"
            } else if let browse {
                UIPasteboard.general.string = "https://music.youtube.com/browse/\(browse.browseId)"
            }
            showToast("Link copied")
            return
        }
        Task {
            do {
                let res = try await MuzakCoreBridge.shared.shareUrl(track: track, browse: browse)
                if let url = res.url, !url.isEmpty {
                    UIPasteboard.general.string = url
                    showToast("Link copied")
                } else {
                    showToast("No share link available")
                }
            } catch {
                showToast(error.localizedDescription)
            }
        }
    }

    // MARK: - EQ & Quality & Auth

    func updateAudioQuality(_ quality: AudioQuality) {
        let didChange = audioQuality != quality
        audioQuality = quality
        UserDefaults.standard.set(quality.rawValue, forKey: qualityStorageKey)
        if didChange {
            cancelActiveViewportPrewarm()
            prewarmNextItemTask?.cancel()
            queuePrewarmGeneration &+= 1
            player.clearPrewarmedTrack()
            prewarmUpcomingQueueTracks()
            scheduleActiveViewportPrewarm(immediate: true)
        }
    }

    func setVoiceInterruptionSettings(_ updated: VoiceInterruptionSettings) {
        guard voiceInterruptionSettings != updated else { return }
        voiceInterruptionSettings = updated
        if let data = try? JSONEncoder().encode(updated) {
            UserDefaults.standard.set(data, forKey: voiceInterruptionSettingsStorageKey)
        }
        player.applyVoiceInterruptionSettings(updated)
    }

    func updateEq(_ updated: EqSettings) {
        eqSettings = updated
        player.applyEq(updated)
        if isDemoMode { return }
        eqGeneration &+= 1
        let generation = eqGeneration
        eqPersistTask?.cancel()
        eqPersistTask = Task {
            try? await Task.sleep(nanoseconds: 150_000_000)
            guard !Task.isCancelled && generation == eqGeneration else { return }
            guard let persisted = try? await MuzakCoreBridge.shared.setEq(updated) else { return }
            guard !Task.isCancelled && generation == eqGeneration else { return }
            eqSettings = persisted
            player.applyEq(persisted)
        }
    }

    func setYtmCookies(cookie: String, accountLabel: String?, authUser: String?) async throws {
        if isDemoMode {
            authStatus.ytm = YtmAuthStatus(authenticated: true, accountLabel: accountLabel ?? "YouTube Music", authUser: authUser)
            showToast("YouTube Music connected")
            return
        }
        let updated = try await MuzakCoreBridge.shared.setYtmCookies(
            cookie: cookie,
            accountLabel: accountLabel,
            authUser: authUser
        )
        invalidateProviderContentGenerations()
        visibleTracksByScope.removeAll()
        cancelActiveViewportPrewarm()
        prewarmNextItemTask?.cancel()
        queuePrewarmGeneration &+= 1
        player.clearPrewarmedTrack()
        let previousProvider = activeProvider
        authStatus = updated
        activeProvider = .youtubeMusic
        if previousProvider != .youtubeMusic {
            hydrateFromDiskCache(for: .youtubeMusic)
        }
        _ = try? LocalHlsProxy.shared.ensureStarted()
        YouTubeJsCipherSolver.shared.clearCache()
        LocalHlsProxy.shared.clearMemoryCache()
        startCipherSolverWarmup()
        scheduleActiveViewportPrewarm(immediate: true)
        showToast("YouTube Music connected")
        await reloadActiveProviderContent()
    }

    func signOutYtm() async {
        if isDemoMode {
            authStatus.ytm = YtmAuthStatus(authenticated: false)
            likeOverrides.removeAll()
            return
        }
        do {
            authStatus = try await MuzakCoreBridge.shared.ytmSignOut()
            invalidateProviderContentGenerations()
            visibleTracksByScope.removeAll()
            cancelActiveViewportPrewarm()
            prewarmNextItemTask?.cancel()
            queuePrewarmGeneration &+= 1
            player.clearPrewarmedTrack()
            YouTubeJsCipherSolver.shared.clearCache()
            LocalHlsProxy.shared.clearMemoryCache()
            MuzakDiskCache.shared.clear(provider: .youtubeMusic)
            clearCachedCollections(for: .youtubeMusic)
            likeOverrides.removeAll()
            if activeProvider == .youtubeMusic {
                likedSongs = []
                likedTrackKeys = []
                playlists = []
                libraryAlbums = []
                libraryArtists = []
                historySections = []
            }
            showToast("Signed out of YouTube Music")
            await reloadActiveProviderContent()
        } catch {
            showToast(error.localizedDescription)
        }
    }

    func completeSpotifyOAuth(callbackUrl: URL) async {
        if isDemoMode {
            authStatus.spotify = SpotifyAuthStatus(authenticated: true, accountLabel: "Spotify")
            showToast("Spotify connected")
            return
        }
        do {
            authStatus = try await MuzakCoreBridge.shared.spotifyCompleteOAuth(callbackUrl: callbackUrl.absoluteString)
            invalidateProviderContentGenerations()
            visibleTracksByScope.removeAll()
            cancelActiveViewportPrewarm()
            let previousProvider = activeProvider
            activeProvider = .spotify
            if previousProvider != .spotify {
                hydrateFromDiskCache(for: .spotify)
            }
            showToast("Spotify connected")
            await reloadActiveProviderContent()
        } catch {
            showToast(error.localizedDescription)
        }
    }

    func signOutSpotify() async {
        if isDemoMode {
            authStatus.spotify = SpotifyAuthStatus(authenticated: false)
            likeOverrides.removeAll()
            return
        }
        do {
            authStatus = try await MuzakCoreBridge.shared.spotifySignOut()
            invalidateProviderContentGenerations()
            MuzakDiskCache.shared.clear(provider: .spotify)
            clearCachedCollections(for: .spotify)
            likeOverrides.removeAll()
            if activeProvider == .spotify && authStatus.ytm.authenticated {
                visibleTracksByScope.removeAll()
                cancelActiveViewportPrewarm()
                activeProvider = .youtubeMusic
                hydrateFromDiskCache(for: .youtubeMusic)
                scheduleActiveViewportPrewarm(immediate: true)
            } else if activeProvider == .spotify {
                visibleTracksByScope.removeAll()
                cancelActiveViewportPrewarm()
                homeShelves = []
                likedSongs = []
                likedTrackKeys = []
                playlists = []
                libraryAlbums = []
                libraryArtists = []
                historySections = []
            }
            showToast("Signed out of Spotify")
            await reloadActiveProviderContent()
        } catch {
            showToast(error.localizedDescription)
        }
    }

    // MARK: - Toast

    func showToast(_ message: String) {
        toastTask?.cancel()
        withAnimation(UIAccessibility.isReduceMotionEnabled ? nil : .easeOut(duration: 0.22)) {
            toastMessage = message
        }
        toastTask = Task {
            try? await Task.sleep(nanoseconds: 2_200_000_000)
            guard !Task.isCancelled else { return }
            withAnimation(UIAccessibility.isReduceMotionEnabled ? nil : .easeOut(duration: 0.15)) {
                toastMessage = nil
            }
        }
    }
}
