import Foundation

enum MusicProvider: String, Codable, CaseIterable, Hashable, Identifiable, Sendable {
    case youtubeMusic = "youtube_music"
    case spotify = "spotify"

    var id: String { rawValue }

    var label: String {
        switch self {
        case .youtubeMusic: "YouTube Music"
        case .spotify: "Spotify"
        }
    }

    var shortLabel: String {
        switch self {
        case .youtubeMusic: "YT Music"
        case .spotify: "Spotify"
        }
    }
}

enum BrowseKind: String, Codable, Hashable, Sendable {
    case album = "Album"
    case artist = "Artist"
    case playlist = "Playlist"

    var label: String { rawValue }
}

enum ShelfLayout: String, Codable, Hashable, Sendable {
    case trackList = "TrackList"
    case cardGrid = "CardGrid"
}

enum PlaylistPrivacy: String, Codable, CaseIterable, Hashable, Identifiable, Sendable {
    case `private` = "private"
    case unlisted = "unlisted"
    case `public` = "public"

    var id: String { rawValue }

    var label: String {
        switch self {
        case .private: "Private"
        case .unlisted: "Unlisted"
        case .public: "Public"
        }
    }
}

enum AudioQuality: String, Codable, CaseIterable, Hashable, Identifiable, Sendable {
    case best = "best"
    case high = "high"
    case standard = "standard"

    var id: String { rawValue }

    var label: String {
        switch self {
        case .best: "Best"
        case .high: "High"
        case .standard: "Standard"
        }
    }

    var detailLabel: String {
        switch self {
        case .best: "256k AAC · 320k Spotify"
        case .high: "256k AAC · 160k Spotify"
        case .standard: "128k AAC · 96k Spotify"
        }
    }
}

enum EqPreset: String, Codable, CaseIterable, Hashable, Identifiable, Sendable {
    case flat = "flat"
    case bassBoost = "bass_boost"
    case electronic = "electronic"
    case vocal = "vocal"
    case acoustic = "acoustic"
    case lateNight = "late_night"
    case trebleBoost = "treble_boost"
    case custom = "custom"

    var id: String { rawValue }

    static let selectablePresets: [EqPreset] = [
        .flat, .bassBoost, .electronic, .vocal, .acoustic, .lateNight, .trebleBoost,
    ]

    var label: String {
        switch self {
        case .flat: "Flat"
        case .bassBoost: "Bass Boost"
        case .electronic: "Electronic"
        case .vocal: "Vocal"
        case .acoustic: "Acoustic"
        case .lateNight: "Late Night"
        case .trebleBoost: "Treble Boost"
        case .custom: "Custom"
        }
    }

    var shortLabel: String {
        switch self {
        case .flat: "Flat"
        case .bassBoost: "Bass"
        case .electronic: "Electronic"
        case .vocal: "Vocal"
        case .acoustic: "Acoustic"
        case .lateNight: "Late Night"
        case .trebleBoost: "Treble"
        case .custom: "Custom"
        }
    }

    var bands: [Float] {
        switch self {
        case .flat:
            return Array(repeating: 0, count: 10)
        case .bassBoost:
            return [5.5, 6.0, 4.0, 2.0, 0.5, 0.0, 0.0, 0.0, 0.5, 0.5]
        case .electronic:
            return [4.5, 3.5, 1.5, 0.0, -1.5, 1.0, 2.5, 3.5, 4.0, 3.0]
        case .vocal:
            return [-2.0, -1.5, -0.5, 1.5, 3.0, 3.5, 3.0, 1.5, 0.5, -0.5]
        case .acoustic:
            return [2.0, 1.5, 1.0, 0.5, 1.5, 1.5, 2.0, 2.5, 2.0, 1.0]
        case .lateNight:
            return [2.5, 2.0, 1.0, 0.0, -0.5, -0.5, 0.0, -1.0, -2.0, -3.0]
        case .trebleBoost:
            return [0.0, 0.0, 0.0, 0.0, 0.5, 1.0, 2.5, 4.0, 5.5, 6.0]
        case .custom:
            return Array(repeating: 0, count: 10)
        }
    }
}

struct EqSettings: Codable, Equatable, Sendable {
    static let bandCount = 10
    static let frequenciesHz: [Float] = [32, 64, 125, 250, 500, 1000, 2000, 4000, 8000, 16000]
    static let bandLabels: [String] = ["32", "64", "125", "250", "500", "1k", "2k", "4k", "8k", "16k"]
    static let minDb: Float = -12
    static let maxDb: Float = 12

    var enabled: Bool
    var preset: EqPreset
    var bands: [Float]
    var preampDb: Float

    enum CodingKeys: String, CodingKey {
        case enabled
        case preset
        case bands
        case preampDb = "preamp_db"
    }

    init(
        enabled: Bool = false,
        preset: EqPreset = .flat,
        bands: [Float] = Array(repeating: 0, count: 10),
        preampDb: Float = 0
    ) {
        self.enabled = enabled
        self.preset = preset
        self.bands = Self.paddedBands(bands)
        self.preampDb = preampDb
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        enabled = try c.decodeIfPresent(Bool.self, forKey: .enabled) ?? false
        preset = try c.decodeIfPresent(EqPreset.self, forKey: .preset) ?? .flat
        let rawBands = try c.decodeIfPresent([Float].self, forKey: .bands) ?? Array(repeating: 0, count: 10)
        bands = Self.paddedBands(rawBands)
        preampDb = try c.decodeIfPresent(Float.self, forKey: .preampDb) ?? 0
    }

    private static func paddedBands(_ raw: [Float]) -> [Float] {
        if raw.count == bandCount { return raw }
        var out = Array(repeating: Float(0), count: bandCount)
        for idx in 0..<min(raw.count, bandCount) {
            out[idx] = raw[idx]
        }
        return out
    }
}

enum InterruptionResumeMode: String, CaseIterable, Identifiable, Codable, Hashable, Sendable {
    case alwaysResume = "always_resume"
    case systemDefault = "system_default"
    case stayPaused = "stay_paused"

    var id: String { rawValue }

    var label: String {
        switch self {
        case .alwaysResume: "Always Resume"
        case .systemDefault: "System Default"
        case .stayPaused: "Stay Paused"
        }
    }
}

enum SecondaryAudioDuckBehavior: String, CaseIterable, Identifiable, Codable, Hashable, Sendable {
    case keepPlaying = "keep_playing"
    case pauseAndResume = "pause_and_resume"

    var id: String { rawValue }

    var label: String {
        switch self {
        case .keepPlaying: "Keep Playing"
        case .pauseAndResume: "Pause & Resume"
        }
    }
}

struct VoiceInterruptionSettings: Codable, Equatable, Sendable {
    var resumeMode: InterruptionResumeMode
    var duckBehavior: SecondaryAudioDuckBehavior
    var isSmoothFadeInEnabled: Bool
    var shouldIgnoreSystemAlerts: Bool
    var shouldMixWithOthers: Bool

    init(
        resumeMode: InterruptionResumeMode = .alwaysResume,
        duckBehavior: SecondaryAudioDuckBehavior = .keepPlaying,
        isSmoothFadeInEnabled: Bool = true,
        shouldIgnoreSystemAlerts: Bool = true,
        shouldMixWithOthers: Bool = false
    ) {
        self.resumeMode = resumeMode
        self.duckBehavior = duckBehavior
        self.isSmoothFadeInEnabled = isSmoothFadeInEnabled
        self.shouldIgnoreSystemAlerts = shouldIgnoreSystemAlerts
        self.shouldMixWithOthers = shouldMixWithOthers
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        resumeMode = try c.decodeIfPresent(InterruptionResumeMode.self, forKey: .resumeMode) ?? .alwaysResume
        duckBehavior = try c.decodeIfPresent(SecondaryAudioDuckBehavior.self, forKey: .duckBehavior) ?? .keepPlaying
        isSmoothFadeInEnabled = try c.decodeIfPresent(Bool.self, forKey: .isSmoothFadeInEnabled) ?? true
        shouldIgnoreSystemAlerts = try c.decodeIfPresent(Bool.self, forKey: .shouldIgnoreSystemAlerts) ?? true
        shouldMixWithOthers = try c.decodeIfPresent(Bool.self, forKey: .shouldMixWithOthers) ?? false
    }
}

struct Track: Codable, Equatable, Hashable, Identifiable, Sendable {
    var provider: MusicProvider
    var videoId: String
    var title: String
    var artist: String
    var artistBrowseId: String?
    var album: String?
    var albumBrowseId: String?
    var durationText: String?
    var durationSecs: Double?
    var thumbnailUrl: String?
    var playlistId: String?
    var setVideoId: String?
    var isLiked: Bool

    var id: String {
        if let setVideoId, !setVideoId.isEmpty {
            return "\(provider.rawValue):\(videoId):\(setVideoId)"
        }
        return "\(provider.rawValue):\(videoId)"
    }

    var trackKey: String {
        "\(provider.rawValue):\(videoId)"
    }

    enum CodingKeys: String, CodingKey {
        case provider
        case videoId = "video_id"
        case title
        case artist
        case artistBrowseId = "artist_browse_id"
        case album
        case albumBrowseId = "album_browse_id"
        case durationText = "duration_text"
        case durationSecs = "duration_secs"
        case thumbnailUrl = "thumbnail_url"
        case playlistId = "playlist_id"
        case setVideoId = "set_video_id"
        case isLiked = "is_liked"
    }

    init(
        provider: MusicProvider = .youtubeMusic,
        videoId: String,
        title: String,
        artist: String,
        artistBrowseId: String? = nil,
        album: String? = nil,
        albumBrowseId: String? = nil,
        durationText: String? = nil,
        durationSecs: Double? = nil,
        thumbnailUrl: String? = nil,
        playlistId: String? = nil,
        setVideoId: String? = nil,
        isLiked: Bool = false
    ) {
        self.provider = provider
        self.videoId = videoId
        self.title = title
        self.artist = artist
        self.artistBrowseId = artistBrowseId
        self.album = album
        self.albumBrowseId = albumBrowseId
        self.durationText = durationText
        self.durationSecs = durationSecs
        self.thumbnailUrl = thumbnailUrl
        self.playlistId = playlistId
        self.setVideoId = setVideoId
        self.isLiked = isLiked
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        provider = try c.decodeIfPresent(MusicProvider.self, forKey: .provider) ?? .youtubeMusic
        videoId = try c.decode(String.self, forKey: .videoId)
        title = try c.decode(String.self, forKey: .title)
        artist = try c.decode(String.self, forKey: .artist)
        artistBrowseId = try c.decodeIfPresent(String.self, forKey: .artistBrowseId)
        album = try c.decodeIfPresent(String.self, forKey: .album)
        albumBrowseId = try c.decodeIfPresent(String.self, forKey: .albumBrowseId)
        durationText = try c.decodeIfPresent(String.self, forKey: .durationText)
        durationSecs = try c.decodeIfPresent(Double.self, forKey: .durationSecs)
        thumbnailUrl = try c.decodeIfPresent(String.self, forKey: .thumbnailUrl)
        playlistId = try c.decodeIfPresent(String.self, forKey: .playlistId)
        setVideoId = try c.decodeIfPresent(String.self, forKey: .setVideoId)
        isLiked = try c.decodeIfPresent(Bool.self, forKey: .isLiked) ?? false
    }

    var artistAndAlbum: String {
        if let album, !album.isEmpty {
            return "\(artist) · \(album)"
        }
        return artist
    }

    var displayDuration: String {
        if let durationText, !durationText.isEmpty {
            return durationText
        }
        if let durationSecs {
            return Self.formatSeconds(durationSecs)
        }
        return ""
    }

    var resolvedDurationSecs: Double {
        if let durationSecs, durationSecs > 0 {
            return durationSecs
        }
        if let durationText, let parsed = Self.parseDuration(durationText) {
            return parsed
        }
        return 0
    }

    func isSameTrack(as other: Track?) -> Bool {
        guard let other else { return false }
        return provider == other.provider && videoId == other.videoId
    }

    static func formatSeconds(_ secs: Double) -> String {
        guard secs.isFinite && secs >= 0 else { return "0:00" }
        let total = Int(secs.rounded(.down))
        let hours = total / 3600
        let minutes = (total % 3600) / 60
        let seconds = total % 60
        if hours > 0 {
            return String(format: "%d:%02d:%02d", hours, minutes, seconds)
        }
        return String(format: "%d:%02d", minutes, seconds)
    }

    static func parseDuration(_ text: String) -> Double? {
        let parts = text.split(separator: ":").compactMap { Int($0.trimmingCharacters(in: .whitespaces)) }
        switch parts.count {
        case 2:
            return Double(parts[0] * 60 + parts[1])
        case 3:
            return Double(parts[0] * 3600 + parts[1] * 60 + parts[2])
        default:
            return nil
        }
    }
}

struct BrowseSummary: Codable, Equatable, Hashable, Identifiable, Sendable {
    var provider: MusicProvider
    var browseId: String
    var title: String
    var subtitle: String
    var kind: BrowseKind
    var thumbnailUrl: String?
    var playlistId: String?
    var artistBrowseId: String?
    var artistName: String?

    var id: String {
        "\(provider.rawValue):\(kind.rawValue):\(browseId)"
    }

    enum CodingKeys: String, CodingKey {
        case provider
        case browseId = "browse_id"
        case title
        case subtitle
        case kind
        case thumbnailUrl = "thumbnail_url"
        case playlistId = "playlist_id"
        case artistBrowseId = "artist_browse_id"
        case artistName = "artist_name"
    }

    init(
        provider: MusicProvider = .youtubeMusic,
        browseId: String,
        title: String,
        subtitle: String,
        kind: BrowseKind,
        thumbnailUrl: String? = nil,
        playlistId: String? = nil,
        artistBrowseId: String? = nil,
        artistName: String? = nil
    ) {
        self.provider = provider
        self.browseId = browseId
        self.title = title
        self.subtitle = subtitle
        self.kind = kind
        self.thumbnailUrl = thumbnailUrl
        self.playlistId = playlistId
        self.artistBrowseId = artistBrowseId
        self.artistName = artistName
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        provider = try c.decodeIfPresent(MusicProvider.self, forKey: .provider) ?? .youtubeMusic
        browseId = try c.decode(String.self, forKey: .browseId)
        title = try c.decode(String.self, forKey: .title)
        subtitle = try c.decodeIfPresent(String.self, forKey: .subtitle) ?? ""
        kind = try c.decode(BrowseKind.self, forKey: .kind)
        thumbnailUrl = try c.decodeIfPresent(String.self, forKey: .thumbnailUrl)
        playlistId = try c.decodeIfPresent(String.self, forKey: .playlistId)
        artistBrowseId = try c.decodeIfPresent(String.self, forKey: .artistBrowseId)
        artistName = try c.decodeIfPresent(String.self, forKey: .artistName)
    }

    var route: CollectionRoute {
        CollectionRoute(
            browseId: browseId,
            provider: provider,
            kind: kind,
            titleHint: title,
            thumbnailUrlHint: thumbnailUrl
        )
    }
}

enum ShelfItem: Codable, Equatable, Hashable, Identifiable, Sendable {
    case track(Track)
    case browse(BrowseSummary)

    var id: String {
        switch self {
        case .track(let track): "track:\(track.id)"
        case .browse(let browse): "browse:\(browse.id)"
        }
    }

    private enum CodingKeys: String, CodingKey {
        case track = "Track"
        case browse = "Browse"
    }

    init(from decoder: Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        if let track = try container.decodeIfPresent(Track.self, forKey: .track) {
            self = .track(track)
        } else if let browse = try container.decodeIfPresent(BrowseSummary.self, forKey: .browse) {
            self = .browse(browse)
        } else {
            throw DecodingError.dataCorrupted(
                DecodingError.Context(
                    codingPath: decoder.codingPath,
                    debugDescription: "Expected Track or Browse in ShelfItem"
                )
            )
        }
    }

    func encode(to encoder: Encoder) throws {
        var container = encoder.container(keyedBy: CodingKeys.self)
        switch self {
        case .track(let track):
            try container.encode(track, forKey: .track)
        case .browse(let browse):
            try container.encode(browse, forKey: .browse)
        }
    }
}

struct HomeShelf: Codable, Equatable, Identifiable, Sendable {
    var title: String
    var layout: ShelfLayout
    var items: [ShelfItem]

    var id: String { "\(layout.rawValue):\(title)" }
}

struct CollectionDetail: Codable, Equatable, Sendable {
    var provider: MusicProvider
    var browseId: String
    var title: String
    var subtitle: String
    var kind: BrowseKind
    var thumbnailUrl: String?
    var artistBrowseId: String?
    var artistName: String?
    var tracks: [Track]
    var albums: [BrowseSummary]
    var moreTracksBrowseId: String?

    enum CodingKeys: String, CodingKey {
        case provider
        case browseId = "browse_id"
        case title
        case subtitle
        case kind
        case thumbnailUrl = "thumbnail_url"
        case artistBrowseId = "artist_browse_id"
        case artistName = "artist_name"
        case tracks
        case albums
        case moreTracksBrowseId = "more_tracks_browse_id"
    }

    init(
        provider: MusicProvider = .youtubeMusic,
        browseId: String,
        title: String,
        subtitle: String,
        kind: BrowseKind,
        thumbnailUrl: String? = nil,
        artistBrowseId: String? = nil,
        artistName: String? = nil,
        tracks: [Track] = [],
        albums: [BrowseSummary] = [],
        moreTracksBrowseId: String? = nil
    ) {
        self.provider = provider
        self.browseId = browseId
        self.title = title
        self.subtitle = subtitle
        self.kind = kind
        self.thumbnailUrl = thumbnailUrl
        self.artistBrowseId = artistBrowseId
        self.artistName = artistName
        self.tracks = tracks
        self.albums = albums
        self.moreTracksBrowseId = moreTracksBrowseId
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        provider = try c.decodeIfPresent(MusicProvider.self, forKey: .provider) ?? .youtubeMusic
        browseId = try c.decode(String.self, forKey: .browseId)
        title = try c.decode(String.self, forKey: .title)
        subtitle = try c.decodeIfPresent(String.self, forKey: .subtitle) ?? ""
        kind = try c.decode(BrowseKind.self, forKey: .kind)
        thumbnailUrl = try c.decodeIfPresent(String.self, forKey: .thumbnailUrl)
        artistBrowseId = try c.decodeIfPresent(String.self, forKey: .artistBrowseId)
        artistName = try c.decodeIfPresent(String.self, forKey: .artistName)
        tracks = try c.decodeIfPresent([Track].self, forKey: .tracks) ?? []
        albums = try c.decodeIfPresent([BrowseSummary].self, forKey: .albums) ?? []
        moreTracksBrowseId = try c.decodeIfPresent(String.self, forKey: .moreTracksBrowseId)
    }
}

struct HistorySection: Codable, Equatable, Identifiable, Sendable {
    var title: String
    var tracks: [Track]

    var id: String { title }
}

struct SearchLikedMatches: Codable, Equatable, Sendable {
    var heading: String
    var tracks: [Track]
}

enum SearchFilter: String, Codable, CaseIterable, Hashable, Identifiable, Sendable {
    case all = "all"
    case songs = "songs"
    case albums = "albums"
    case artists = "artists"
    case playlists = "playlists"

    var id: String { rawValue }

    var label: String {
        switch self {
        case .all: "All"
        case .songs: "Songs"
        case .albums: "Albums"
        case .artists: "Artists"
        case .playlists: "Playlists"
        }
    }

    init(from decoder: Decoder) throws {
        let container = try decoder.singleValueContainer()
        let raw = (try? container.decode(String.self))?.lowercased() ?? "all"
        self = SearchFilter(rawValue: raw) ?? .all
    }
}

// MARK: - RPC Payloads

struct YtmAuthStatus: Codable, Equatable, Sendable {
    var authenticated: Bool
    var accountLabel: String?
    var authUser: String?

    enum CodingKeys: String, CodingKey {
        case authenticated
        case accountLabel = "account_label"
        case authUser = "auth_user"
    }

    init(authenticated: Bool = false, accountLabel: String? = nil, authUser: String? = nil) {
        self.authenticated = authenticated
        self.accountLabel = accountLabel
        self.authUser = authUser
    }
}

struct SpotifyAuthStatus: Codable, Equatable, Sendable {
    var authenticated: Bool
    var accountLabel: String?

    enum CodingKeys: String, CodingKey {
        case authenticated
        case accountLabel = "account_label"
    }

    init(authenticated: Bool = false, accountLabel: String? = nil) {
        self.authenticated = authenticated
        self.accountLabel = accountLabel
    }
}

struct AuthStatus: Codable, Equatable, Sendable {
    var ytm: YtmAuthStatus
    var spotify: SpotifyAuthStatus

    init(ytm: YtmAuthStatus = YtmAuthStatus(), spotify: SpotifyAuthStatus = SpotifyAuthStatus()) {
        self.ytm = ytm
        self.spotify = spotify
    }

    var isAnyAuthenticated: Bool {
        ytm.authenticated || spotify.authenticated
    }

    var avatarInitial: String? {
        let candidates: [(Bool, String?)] = [
            (ytm.authenticated, ytm.accountLabel),
            (spotify.authenticated, spotify.accountLabel),
        ]
        for (isAuth, label) in candidates where isAuth {
            if let trimmed = label?.trimmingCharacters(in: .whitespacesAndNewlines),
               let first = trimmed.first {
                return String(first).uppercased()
            }
        }
        return nil
    }
}

struct SpotifyOAuthStart: Codable, Equatable, Sendable {
    var authUrl: String
    var state: String
    var redirectUri: String
    var callbackScheme: String

    enum CodingKeys: String, CodingKey {
        case authUrl = "auth_url"
        case state
        case redirectUri = "redirect_uri"
        case callbackScheme = "callback_scheme"
    }
}

struct HomeResponse: Codable, Sendable {
    var shelves: [HomeShelf]
}

struct SearchResponse: Codable, Equatable, Sendable {
    var query: String
    var filter: SearchFilter
    var topResult: ShelfItem?
    var songs: [Track]
    var albums: [BrowseSummary]
    var artists: [BrowseSummary]
    var playlists: [BrowseSummary]
    var likedMatches: SearchLikedMatches?

    enum CodingKeys: String, CodingKey {
        case query
        case filter
        case topResult = "top_result"
        case songs
        case albums
        case artists
        case playlists
        case likedMatches = "liked_matches"
    }

    init(
        query: String = "",
        filter: SearchFilter = .all,
        topResult: ShelfItem? = nil,
        songs: [Track] = [],
        albums: [BrowseSummary] = [],
        artists: [BrowseSummary] = [],
        playlists: [BrowseSummary] = [],
        likedMatches: SearchLikedMatches? = nil
    ) {
        self.query = query
        self.filter = filter
        self.topResult = topResult
        self.songs = songs
        self.albums = albums
        self.artists = artists
        self.playlists = playlists
        self.likedMatches = likedMatches
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        query = try c.decodeIfPresent(String.self, forKey: .query) ?? ""
        filter = try c.decodeIfPresent(SearchFilter.self, forKey: .filter) ?? .all
        topResult = try c.decodeIfPresent(ShelfItem.self, forKey: .topResult)
        songs = try c.decodeIfPresent([Track].self, forKey: .songs) ?? []
        albums = try c.decodeIfPresent([BrowseSummary].self, forKey: .albums) ?? []
        artists = try c.decodeIfPresent([BrowseSummary].self, forKey: .artists) ?? []
        playlists = try c.decodeIfPresent([BrowseSummary].self, forKey: .playlists) ?? []
        likedMatches = try c.decodeIfPresent(SearchLikedMatches.self, forKey: .likedMatches)
    }

    var isEmpty: Bool {
        likedMatches == nil
            && topResult == nil
            && songs.isEmpty
            && albums.isEmpty
            && artists.isEmpty
            && playlists.isEmpty
    }
}

struct LibraryResponse: Codable, Sendable {
    var likedSongs: [Track]
    var playlists: [BrowseSummary]
    var albums: [BrowseSummary]
    var artists: [BrowseSummary]

    enum CodingKeys: String, CodingKey {
        case likedSongs = "liked_songs"
        case playlists
        case albums
        case artists
    }

    init(
        likedSongs: [Track] = [],
        playlists: [BrowseSummary] = [],
        albums: [BrowseSummary] = [],
        artists: [BrowseSummary] = []
    ) {
        self.likedSongs = likedSongs
        self.playlists = playlists
        self.albums = albums
        self.artists = artists
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        likedSongs = try c.decodeIfPresent([Track].self, forKey: .likedSongs) ?? []
        playlists = try c.decodeIfPresent([BrowseSummary].self, forKey: .playlists) ?? []
        albums = try c.decodeIfPresent([BrowseSummary].self, forKey: .albums) ?? []
        artists = try c.decodeIfPresent([BrowseSummary].self, forKey: .artists) ?? []
    }
}

struct HistoryResponse: Codable, Sendable {
    var sections: [HistorySection]
}

struct CollectionResponse: Codable, Sendable {
    var detail: CollectionDetail
    var likedSongs: [Track]

    enum CodingKeys: String, CodingKey {
        case detail
        case likedSongs = "liked_songs"
    }

    init(detail: CollectionDetail, likedSongs: [Track] = []) {
        self.detail = detail
        self.likedSongs = likedSongs
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        detail = try c.decode(CollectionDetail.self, forKey: .detail)
        likedSongs = try c.decodeIfPresent([Track].self, forKey: .likedSongs) ?? []
    }
}

struct TracksResponse: Codable, Sendable {
    var tracks: [Track]
}

struct ToggleLikeResponse: Codable, Sendable {
    var liked: Bool
}

struct CreatePlaylistResponse: Codable, Sendable {
    var playlist: BrowseSummary
}

struct AddToPlaylistResponse: Codable, Sendable {
    var added: Int

    init(added: Int = 0) {
        self.added = added
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        if let count = try? c.decode(Int.self, forKey: .added) {
            added = count
        } else if let flag = try? c.decode(Bool.self, forKey: .added) {
            added = flag ? 1 : 0
        } else {
            added = 0
        }
    }

    enum CodingKeys: String, CodingKey {
        case added
    }
}

struct RemoveFromPlaylistResponse: Codable, Sendable {
    var removed: Int

    init(removed: Int = 0) {
        self.removed = removed
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        if let count = try? c.decode(Int.self, forKey: .removed) {
            removed = count
        } else if let flag = try? c.decode(Bool.self, forKey: .removed) {
            removed = flag ? 1 : 0
        } else {
            removed = 0
        }
    }

    enum CodingKeys: String, CodingKey {
        case removed
    }
}

struct RecordHistoryResponse: Codable, Sendable {
    var recorded: Bool

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        recorded = (try? c.decode(Bool.self, forKey: .recorded)) ?? true
    }

    enum CodingKeys: String, CodingKey {
        case recorded
    }
}

struct ShareUrlResponse: Codable, Sendable {
    var url: String?
}

struct WebRemixAudioFormat: Codable, Sendable {
    var videoId: String
    var itag: Int
    var url: String
    var cipherS: String?
    var cipherSp: String?
    var mimeType: String
    var codec: String
    var bitrateKbps: Int?
    var contentLength: UInt64?
    var durationSecs: Double?
    var initRange: [UInt64]?
    var indexRange: [UInt64]?
    var userAgent: String

    enum CodingKeys: String, CodingKey {
        case videoId = "video_id"
        case itag
        case url
        case cipherS = "cipher_s"
        case cipherSp = "cipher_sp"
        case mimeType = "mime_type"
        case codec
        case bitrateKbps = "bitrate_kbps"
        case contentLength = "content_length"
        case durationSecs = "duration_secs"
        case initRange = "init_range"
        case indexRange = "index_range"
        case userAgent = "user_agent"
    }

    init(
        videoId: String,
        itag: Int,
        url: String,
        cipherS: String? = nil,
        cipherSp: String? = nil,
        mimeType: String = "",
        codec: String = "AAC",
        bitrateKbps: Int? = nil,
        contentLength: UInt64? = nil,
        durationSecs: Double? = nil,
        initRange: [UInt64]? = nil,
        indexRange: [UInt64]? = nil,
        userAgent: String = "Mozilla/5.0"
    ) {
        self.videoId = videoId
        self.itag = itag
        self.url = url
        self.cipherS = cipherS
        self.cipherSp = cipherSp
        self.mimeType = mimeType
        self.codec = codec
        self.bitrateKbps = bitrateKbps
        self.contentLength = contentLength
        self.durationSecs = durationSecs
        self.initRange = initRange
        self.indexRange = indexRange
        self.userAgent = userAgent
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        videoId = try c.decode(String.self, forKey: .videoId)
        itag = try c.decode(Int.self, forKey: .itag)
        url = try c.decode(String.self, forKey: .url)
        cipherS = try c.decodeIfPresent(String.self, forKey: .cipherS)
        cipherSp = try c.decodeIfPresent(String.self, forKey: .cipherSp)
        mimeType = try c.decodeIfPresent(String.self, forKey: .mimeType) ?? ""
        codec = try c.decodeIfPresent(String.self, forKey: .codec) ?? "AAC"
        bitrateKbps = try c.decodeIfPresent(Int.self, forKey: .bitrateKbps)
        if let len = try? c.decodeIfPresent(UInt64.self, forKey: .contentLength) {
            contentLength = len
        } else if let lenStr = try? c.decodeIfPresent(String.self, forKey: .contentLength),
                  let parsed = UInt64(lenStr) {
            contentLength = parsed
        } else {
            contentLength = nil
        }
        durationSecs = try c.decodeIfPresent(Double.self, forKey: .durationSecs)
        initRange = try c.decodeIfPresent([UInt64].self, forKey: .initRange)
        indexRange = try c.decodeIfPresent([UInt64].self, forKey: .indexRange)
        userAgent = try c.decodeIfPresent(String.self, forKey: .userAgent) ?? "Mozilla/5.0"
    }

    var initRangeTuple: (UInt64, UInt64)? {
        guard let initRange, initRange.count == 2 else { return nil }
        return (initRange[0], initRange[1])
    }

    var indexRangeTuple: (UInt64, UInt64)? {
        guard let indexRange, indexRange.count == 2 else { return nil }
        return (indexRange[0], indexRange[1])
    }
}

enum ResolvedStream: Decodable, Sendable {
    case http(
        url: String,
        fallbackUrl: String?,
        userAgent: String,
        codec: String,
        bitrateKbps: Int?,
        durationSecs: Double?,
        ext: String
    )
    case spotifyPcm(
        trackId: String,
        sampleRate: Int,
        channels: Int,
        codec: String,
        bitrateKbps: Int?,
        durationSecs: Double?
    )

    private enum CodingKeys: String, CodingKey {
        case kind
        case url
        case fallbackUrl = "fallback_url"
        case userAgent = "user_agent"
        case codec
        case bitrateKbps = "bitrate_kbps"
        case durationSecs = "duration_secs"
        case ext
        case trackId = "track_id"
        case sampleRate = "sample_rate"
        case channels
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        let kind = try c.decode(String.self, forKey: .kind)
        if kind == "spotify_pcm" {
            self = .spotifyPcm(
                trackId: try c.decode(String.self, forKey: .trackId),
                sampleRate: try c.decodeIfPresent(Int.self, forKey: .sampleRate) ?? 44_100,
                channels: try c.decodeIfPresent(Int.self, forKey: .channels) ?? 2,
                codec: try c.decodeIfPresent(String.self, forKey: .codec) ?? "Vorbis",
                bitrateKbps: try c.decodeIfPresent(Int.self, forKey: .bitrateKbps),
                durationSecs: try c.decodeIfPresent(Double.self, forKey: .durationSecs)
            )
        } else {
            let trimmedFallback = try c.decodeIfPresent(String.self, forKey: .fallbackUrl)?
                .trimmingCharacters(in: .whitespacesAndNewlines)
            let fallbackUrl = (trimmedFallback?.isEmpty == false) ? trimmedFallback : nil
            self = .http(
                url: try c.decode(String.self, forKey: .url),
                fallbackUrl: fallbackUrl,
                userAgent: try c.decodeIfPresent(String.self, forKey: .userAgent) ?? "Mozilla/5.0",
                codec: try c.decodeIfPresent(String.self, forKey: .codec) ?? "AAC",
                bitrateKbps: try c.decodeIfPresent(Int.self, forKey: .bitrateKbps),
                durationSecs: try c.decodeIfPresent(Double.self, forKey: .durationSecs),
                ext: try c.decodeIfPresent(String.self, forKey: .ext) ?? "m4a"
            )
        }
    }

    var qualityBadgeText: String {
        switch self {
        case .http(_, _, _, let codec, let bitrate, _, _):
            let cleanCodec = Self.formatCodec(codec)
            if let bitrate, bitrate > 0 {
                return "\(bitrate) kbps \(cleanCodec)"
            }
            return cleanCodec
        case .spotifyPcm(_, _, _, let codec, let bitrate, _):
            let cleanCodec = Self.formatCodec(codec)
            if let bitrate, bitrate > 0 {
                return "\(bitrate) kbps \(cleanCodec)"
            }
            return "320 kbps \(cleanCodec)"
        }
    }

    private static func formatCodec(_ raw: String) -> String {
        let lower = raw.lowercased()
        if lower.contains("opus") { return "Opus" }
        if lower.contains("he-aac") { return "HE-AAC" }
        if lower.contains("aac") || lower.contains("mp4a") { return "AAC" }
        if lower.contains("vorbis") { return "Vorbis" }
        if lower.contains("flac") { return "FLAC" }
        if lower.contains("alac") { return "ALAC" }
        if lower.contains("mp3") { return "MP3" }
        return raw.isEmpty ? "AAC" : raw
    }
}

struct QueueItem: Identifiable, Equatable, Sendable {
    let id: UUID
    var track: Track

    init(id: UUID = UUID(), track: Track) {
        self.id = id
        self.track = track
    }
}

// MARK: - Navigation

enum AppTab: String, CaseIterable, Identifiable {
    case home
    case search
    case library

    var id: String { rawValue }

    var label: String {
        switch self {
        case .home: "Home"
        case .search: "Search"
        case .library: "Library"
        }
    }

    var iconName: String {
        switch self {
        case .home: "house.fill"
        case .search: "magnifyingglass"
        case .library: "music.note.list"
        }
    }
}

struct CollectionRoute: Hashable, Identifiable {
    let browseId: String
    let provider: MusicProvider
    let kind: BrowseKind?
    let titleHint: String?
    let thumbnailUrlHint: String?

    var id: String { "\(provider.rawValue):\(browseId)" }
}
