import Foundation

enum DemoScreen: String {
    case home
    case search
    case artist
    case liked
    case nowplaying
}

enum DemoData {
    static var isDemoMode: Bool {
        ProcessInfo.processInfo.arguments.contains("--demo")
    }

    static var initialDemoScreen: DemoScreen? {
        for arg in ProcessInfo.processInfo.arguments {
            if arg.hasPrefix("--demo-screen=") {
                let value = String(arg.dropFirst("--demo-screen=".count)).lowercased()
                return DemoScreen(rawValue: value)
            }
        }
        return nil
    }

    // MARK: - Core Tracks

    static let instantCrush = Track(
        provider: .youtubeMusic,
        videoId: "demo-instant-crush",
        title: "Instant Crush (feat. Julian Casablancas)",
        artist: "Daft Punk",
        artistBrowseId: "demo-artist-daft-punk",
        album: "Random Access Memories",
        albumBrowseId: "demo-album-ram",
        durationText: "5:37",
        durationSecs: 337,
        thumbnailUrl: "demo://ram",
        isLiked: true
    )

    static let instantCrushShort = Track(
        provider: .youtubeMusic,
        videoId: "demo-instant-crush",
        title: "Instant Crush",
        artist: "Daft Punk",
        artistBrowseId: "demo-artist-daft-punk",
        album: "Random Access Memories",
        albumBrowseId: "demo-album-ram",
        durationText: "5:37",
        durationSecs: 337,
        thumbnailUrl: "demo://ram",
        isLiked: true
    )

    static let letItHappen = Track(
        provider: .youtubeMusic,
        videoId: "demo-let-it-happen",
        title: "Let It Happen",
        artist: "Tame Impala",
        artistBrowseId: "demo-artist-tame-impala",
        album: "Currents",
        albumBrowseId: "demo-album-currents",
        durationText: "7:47",
        durationSecs: 467,
        thumbnailUrl: "demo://currents",
        isLiked: true
    )

    static let youveChanged = Track(
        provider: .youtubeMusic,
        videoId: "demo-youve-changed",
        title: "You've Changed",
        artist: "Teebs",
        artistBrowseId: "demo-artist-teebs",
        album: "Ardour",
        albumBrowseId: "demo-album-ardour",
        durationText: "3:44",
        durationSecs: 224,
        thumbnailUrl: "demo://ardour",
        isLiked: false
    )

    static let weirdFishes = Track(
        provider: .youtubeMusic,
        videoId: "demo-weird-fishes",
        title: "Weird Fishes / Arpeggi",
        artist: "Radiohead",
        artistBrowseId: "demo-artist-radiohead",
        album: "In Rainbows",
        albumBrowseId: "demo-album-in-rainbows",
        durationText: "5:18",
        durationSecs: 318,
        thumbnailUrl: "demo://in-rainbows",
        isLiked: true
    )

    static let digitalLove = Track(
        provider: .youtubeMusic,
        videoId: "demo-digital-love",
        title: "Digital Love",
        artist: "Daft Punk",
        artistBrowseId: "demo-artist-daft-punk",
        album: "Discovery",
        albumBrowseId: "demo-album-discovery",
        durationText: "5:01",
        durationSecs: 301,
        thumbnailUrl: "demo://discovery",
        isLiked: true
    )

    static let somethingAboutUs = Track(
        provider: .youtubeMusic,
        videoId: "demo-something-about-us",
        title: "Something About Us",
        artist: "Daft Punk",
        artistBrowseId: "demo-artist-daft-punk",
        album: "Discovery",
        albumBrowseId: "demo-album-discovery",
        durationText: "3:52",
        durationSecs: 232,
        thumbnailUrl: "demo://discovery",
        isLiked: true
    )

    static let getLucky = Track(
        provider: .youtubeMusic,
        videoId: "demo-get-lucky",
        title: "Get Lucky",
        artist: "Daft Punk",
        artistBrowseId: "demo-artist-daft-punk",
        album: "Random Access Memories",
        albumBrowseId: "demo-album-ram",
        durationText: "6:09",
        durationSecs: 369,
        thumbnailUrl: "demo://ram",
        isLiked: false
    )

    static let oneMoreTime = Track(
        provider: .youtubeMusic,
        videoId: "demo-one-more-time",
        title: "One More Time",
        artist: "Daft Punk",
        artistBrowseId: "demo-artist-daft-punk",
        album: "Discovery",
        albumBrowseId: "demo-album-discovery",
        durationText: "5:20",
        durationSecs: 320,
        thumbnailUrl: "demo://discovery",
        isLiked: false
    )

    static let giorgioByMoroder = Track(
        provider: .youtubeMusic,
        videoId: "demo-giorgio",
        title: "Giorgio by Moroder",
        artist: "Daft Punk",
        artistBrowseId: "demo-artist-daft-punk",
        album: "Random Access Memories",
        albumBrowseId: "demo-album-ram",
        durationText: "9:04",
        durationSecs: 544,
        thumbnailUrl: "demo://ram",
        isLiked: false
    )

    static let veridisQuo = Track(
        provider: .youtubeMusic,
        videoId: "demo-veridis-quo",
        title: "Veridis Quo",
        artist: "Daft Punk",
        artistBrowseId: "demo-artist-daft-punk",
        album: "Discovery",
        albumBrowseId: "demo-album-discovery",
        durationText: "5:45",
        durationSecs: 345,
        thumbnailUrl: "demo://discovery",
        isLiked: false
    )

    static let aroundTheWorld = Track(
        provider: .youtubeMusic,
        videoId: "demo-around-the-world",
        title: "Around the World",
        artist: "Daft Punk",
        artistBrowseId: "demo-artist-daft-punk",
        album: "Homework",
        albumBrowseId: "demo-album-homework",
        durationText: "7:09",
        durationSecs: 429,
        thumbnailUrl: "demo://homework",
        isLiked: false
    )

    static let nangs = Track(
        provider: .youtubeMusic,
        videoId: "demo-nangs",
        title: "Nangs",
        artist: "Tame Impala",
        artistBrowseId: "demo-artist-tame-impala",
        album: "Currents",
        albumBrowseId: "demo-album-currents",
        durationText: "1:47",
        durationSecs: 107,
        thumbnailUrl: "demo://currents",
        isLiked: false
    )

    static let reckless = Track(
        provider: .youtubeMusic,
        videoId: "demo-reckoner",
        title: "Reckoner",
        artist: "Radiohead",
        artistBrowseId: "demo-artist-radiohead",
        album: "In Rainbows",
        albumBrowseId: "demo-album-in-rainbows",
        durationText: "4:50",
        durationSecs: 290,
        thumbnailUrl: "demo://in-rainbows",
        isLiked: false
    )

    // MARK: - Browse Summaries

    static let daftPunkArtist = BrowseSummary(
        provider: .youtubeMusic,
        browseId: "demo-artist-daft-punk",
        title: "Daft Punk",
        subtitle: "Artist · 28.4M monthly",
        kind: .artist,
        thumbnailUrl: "demo://ram"
    )

    static let tameImpalaArtist = BrowseSummary(
        provider: .youtubeMusic,
        browseId: "demo-artist-tame-impala",
        title: "Tame Impala",
        subtitle: "Artist · 24.1M monthly",
        kind: .artist,
        thumbnailUrl: "demo://currents"
    )

    static let radioheadArtist = BrowseSummary(
        provider: .youtubeMusic,
        browseId: "demo-artist-radiohead",
        title: "Radiohead",
        subtitle: "Artist · 31.2M monthly",
        kind: .artist,
        thumbnailUrl: "demo://in-rainbows"
    )

    static let teebsArtist = BrowseSummary(
        provider: .youtubeMusic,
        browseId: "demo-artist-teebs",
        title: "Teebs",
        subtitle: "Artist · 620K monthly",
        kind: .artist,
        thumbnailUrl: "demo://ardour"
    )

    static let ramAlbum = BrowseSummary(
        provider: .youtubeMusic,
        browseId: "demo-album-ram",
        title: "Random Access Memories",
        subtitle: "Album · Daft Punk",
        kind: .album,
        thumbnailUrl: "demo://ram",
        artistBrowseId: "demo-artist-daft-punk",
        artistName: "Daft Punk"
    )

    static let currentsAlbum = BrowseSummary(
        provider: .youtubeMusic,
        browseId: "demo-album-currents",
        title: "Currents",
        subtitle: "Album · Tame Impala",
        kind: .album,
        thumbnailUrl: "demo://currents",
        artistBrowseId: "demo-artist-tame-impala",
        artistName: "Tame Impala"
    )

    static let ardourAlbum = BrowseSummary(
        provider: .youtubeMusic,
        browseId: "demo-album-ardour",
        title: "Ardour",
        subtitle: "Album · Teebs",
        kind: .album,
        thumbnailUrl: "demo://ardour",
        artistBrowseId: "demo-artist-teebs",
        artistName: "Teebs"
    )

    static let discoveryAlbum = BrowseSummary(
        provider: .youtubeMusic,
        browseId: "demo-album-discovery",
        title: "Discovery",
        subtitle: "Album · Daft Punk",
        kind: .album,
        thumbnailUrl: "demo://discovery",
        artistBrowseId: "demo-artist-daft-punk",
        artistName: "Daft Punk"
    )

    static let inRainbowsAlbum = BrowseSummary(
        provider: .youtubeMusic,
        browseId: "demo-album-in-rainbows",
        title: "In Rainbows",
        subtitle: "Album · Radiohead",
        kind: .album,
        thumbnailUrl: "demo://in-rainbows",
        artistBrowseId: "demo-artist-radiohead",
        artistName: "Radiohead"
    )

    static let homeworkAlbum = BrowseSummary(
        provider: .youtubeMusic,
        browseId: "demo-album-homework",
        title: "Homework",
        subtitle: "Album · Daft Punk",
        kind: .album,
        thumbnailUrl: "demo://homework",
        artistBrowseId: "demo-artist-daft-punk",
        artistName: "Daft Punk"
    )

    static let lateNightPlaylist = BrowseSummary(
        provider: .youtubeMusic,
        browseId: "demo-pl-late-night",
        title: "Late Night Analog",
        subtitle: "Playlist · 18 tracks",
        kind: .playlist,
        thumbnailUrl: "demo://ardour",
        playlistId: "demo-pl-late-night"
    )

    static let studioRotationPlaylist = BrowseSummary(
        provider: .youtubeMusic,
        browseId: "demo-pl-studio",
        title: "Studio Rotation",
        subtitle: "Playlist · 24 tracks",
        kind: .playlist,
        thumbnailUrl: "demo://currents",
        playlistId: "demo-pl-studio"
    )

    // MARK: - Auth & Home

    static let authStatus = AuthStatus(
        ytm: YtmAuthStatus(authenticated: true, accountLabel: "Alex", authUser: "0"),
        spotify: SpotifyAuthStatus(authenticated: false, accountLabel: nil)
    )

    static let homeShelves: [HomeShelf] = [
        HomeShelf(
            title: "Quick picks",
            layout: .trackList,
            items: [
                .track(instantCrush),
                .track(letItHappen),
                .track(youveChanged),
                .track(weirdFishes),
            ]
        ),
        HomeShelf(
            title: "Listen again",
            layout: .cardGrid,
            items: [
                .browse(ramAlbum),
                .browse(currentsAlbum),
                .browse(ardourAlbum),
                .browse(discoveryAlbum),
                .browse(inRainbowsAlbum),
            ]
        ),
        HomeShelf(
            title: "From your library",
            layout: .cardGrid,
            items: [
                .browse(lateNightPlaylist),
                .browse(studioRotationPlaylist),
                .browse(homeworkAlbum),
            ]
        ),
    ]

    static let likedSongs: [Track] = [
        instantCrushShort,
        digitalLove,
        somethingAboutUs,
        letItHappen,
        weirdFishes,
    ]

    static let playlists: [BrowseSummary] = [
        lateNightPlaylist,
        studioRotationPlaylist,
    ]

    static let libraryAlbums: [BrowseSummary] = [
        ramAlbum,
        currentsAlbum,
        discoveryAlbum,
        inRainbowsAlbum,
        ardourAlbum,
        homeworkAlbum,
    ]

    static let libraryArtists: [BrowseSummary] = [
        daftPunkArtist,
        tameImpalaArtist,
        radioheadArtist,
        teebsArtist,
    ]

    static let historySections: [HistorySection] = [
        HistorySection(title: "Today", tracks: [instantCrushShort, letItHappen, youveChanged]),
        HistorySection(title: "Yesterday", tracks: [weirdFishes, digitalLove, somethingAboutUs]),
    ]

    // MARK: - Search & Collections

    static func search(query: String, filter: SearchFilter, likedSongs: [Track]) -> SearchResponse {
        let q = query.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        guard !q.isEmpty else {
            return SearchResponse(query: query, filter: filter)
        }

        let allTracks = [
            getLucky, oneMoreTime, instantCrushShort, digitalLove, somethingAboutUs,
            giorgioByMoroder, veridisQuo, aroundTheWorld, letItHappen, nangs,
            youveChanged, weirdFishes, reckless,
        ]
        let allAlbums = [ramAlbum, discoveryAlbum, homeworkAlbum, currentsAlbum, ardourAlbum, inRainbowsAlbum]
        let allArtists = [daftPunkArtist, tameImpalaArtist, radioheadArtist, teebsArtist]
        let allPlaylists = playlists

        let matchedLiked = likedSongs.filter {
            $0.artist.lowercased().contains(q)
                || $0.title.lowercased().contains(q)
                || ($0.album?.lowercased().contains(q) ?? false)
        }

        let likedMatches: SearchLikedMatches? = matchedLiked.isEmpty
            ? nil
            : SearchLikedMatches(
                heading: "Liked by \(matchedLiked.first?.artist ?? query)",
                tracks: matchedLiked
            )

        let matchedSongs = allTracks.filter {
            $0.title.lowercased().contains(q)
                || $0.artist.lowercased().contains(q)
                || ($0.album?.lowercased().contains(q) ?? false)
        }
        let matchedAlbums = allAlbums.filter {
            $0.title.lowercased().contains(q) || $0.subtitle.lowercased().contains(q)
        }
        let matchedArtists = allArtists.filter { $0.title.lowercased().contains(q) }
        let matchedPlaylists = allPlaylists.filter {
            $0.title.lowercased().contains(q) || $0.subtitle.lowercased().contains(q)
        }

        let topResult: ShelfItem?
        if let artist = matchedArtists.first {
            topResult = .browse(artist)
        } else if let album = matchedAlbums.first {
            topResult = .browse(album)
        } else if let song = matchedSongs.first {
            topResult = .track(song)
        } else {
            topResult = nil
        }

        return SearchResponse(
            query: query,
            filter: filter,
            topResult: filter == .all ? topResult : nil,
            songs: (filter == .all || filter == .songs) ? matchedSongs : [],
            albums: (filter == .all || filter == .albums) ? matchedAlbums : [],
            artists: (filter == .all || filter == .artists) ? matchedArtists : [],
            playlists: (filter == .all || filter == .playlists) ? matchedPlaylists : [],
            likedMatches: (filter == .all || filter == .songs) ? likedMatches : nil
        )
    }

    static func collection(for browseId: String, likedSongs: [Track]) -> CollectionResponse {
        switch browseId {
        case "demo-artist-daft-punk":
            let artistLiked = likedSongs.filter { $0.artist == "Daft Punk" }
            let detail = CollectionDetail(
                provider: .youtubeMusic,
                browseId: browseId,
                title: "Daft Punk",
                subtitle: "28.4M monthly · 20 releases",
                kind: .artist,
                thumbnailUrl: "demo://ram",
                tracks: [getLucky, oneMoreTime, giorgioByMoroder, veridisQuo],
                albums: [ramAlbum, discoveryAlbum, homeworkAlbum],
                moreTracksBrowseId: "demo-artist-daft-punk-more"
            )
            return CollectionResponse(detail: detail, likedSongs: artistLiked)

        case "demo-artist-tame-impala":
            let artistLiked = likedSongs.filter { $0.artist == "Tame Impala" }
            let detail = CollectionDetail(
                provider: .youtubeMusic,
                browseId: browseId,
                title: "Tame Impala",
                subtitle: "24.1M monthly · 14 releases",
                kind: .artist,
                thumbnailUrl: "demo://currents",
                tracks: [letItHappen, nangs],
                albums: [currentsAlbum]
            )
            return CollectionResponse(detail: detail, likedSongs: artistLiked)

        case "demo-artist-radiohead":
            let artistLiked = likedSongs.filter { $0.artist == "Radiohead" }
            let detail = CollectionDetail(
                provider: .youtubeMusic,
                browseId: browseId,
                title: "Radiohead",
                subtitle: "31.2M monthly · 18 releases",
                kind: .artist,
                thumbnailUrl: "demo://in-rainbows",
                tracks: [weirdFishes, reckless],
                albums: [inRainbowsAlbum]
            )
            return CollectionResponse(detail: detail, likedSongs: artistLiked)

        case "demo-artist-teebs":
            let artistLiked = likedSongs.filter { $0.artist == "Teebs" }
            let detail = CollectionDetail(
                provider: .youtubeMusic,
                browseId: browseId,
                title: "Teebs",
                subtitle: "620K monthly · 8 releases",
                kind: .artist,
                thumbnailUrl: "demo://ardour",
                tracks: [youveChanged],
                albums: [ardourAlbum]
            )
            return CollectionResponse(detail: detail, likedSongs: artistLiked)

        case "demo-album-ram":
            let detail = CollectionDetail(
                provider: .youtubeMusic,
                browseId: browseId,
                title: "Random Access Memories",
                subtitle: "Album · 2013 · 13 tracks",
                kind: .album,
                thumbnailUrl: "demo://ram",
                artistBrowseId: "demo-artist-daft-punk",
                artistName: "Daft Punk",
                tracks: [instantCrushShort, getLucky, giorgioByMoroder]
            )
            return CollectionResponse(detail: detail, likedSongs: [])

        case "demo-album-currents":
            let detail = CollectionDetail(
                provider: .youtubeMusic,
                browseId: browseId,
                title: "Currents",
                subtitle: "Album · 2015 · 13 tracks",
                kind: .album,
                thumbnailUrl: "demo://currents",
                artistBrowseId: "demo-artist-tame-impala",
                artistName: "Tame Impala",
                tracks: [letItHappen, nangs]
            )
            return CollectionResponse(detail: detail, likedSongs: [])

        case "demo-album-discovery":
            let detail = CollectionDetail(
                provider: .youtubeMusic,
                browseId: browseId,
                title: "Discovery",
                subtitle: "Album · 2001 · 14 tracks",
                kind: .album,
                thumbnailUrl: "demo://discovery",
                artistBrowseId: "demo-artist-daft-punk",
                artistName: "Daft Punk",
                tracks: [oneMoreTime, digitalLove, somethingAboutUs, veridisQuo]
            )
            return CollectionResponse(detail: detail, likedSongs: [])

        case "demo-album-in-rainbows":
            let detail = CollectionDetail(
                provider: .youtubeMusic,
                browseId: browseId,
                title: "In Rainbows",
                subtitle: "Album · 2007 · 10 tracks",
                kind: .album,
                thumbnailUrl: "demo://in-rainbows",
                artistBrowseId: "demo-artist-radiohead",
                artistName: "Radiohead",
                tracks: [weirdFishes, reckless]
            )
            return CollectionResponse(detail: detail, likedSongs: [])

        case "demo-album-ardour":
            let detail = CollectionDetail(
                provider: .youtubeMusic,
                browseId: browseId,
                title: "Ardour",
                subtitle: "Album · 2010 · 18 tracks",
                kind: .album,
                thumbnailUrl: "demo://ardour",
                artistBrowseId: "demo-artist-teebs",
                artistName: "Teebs",
                tracks: [youveChanged]
            )
            return CollectionResponse(detail: detail, likedSongs: [])

        case "demo-album-homework":
            let detail = CollectionDetail(
                provider: .youtubeMusic,
                browseId: browseId,
                title: "Homework",
                subtitle: "Album · 1997 · 16 tracks",
                kind: .album,
                thumbnailUrl: "demo://homework",
                artistBrowseId: "demo-artist-daft-punk",
                artistName: "Daft Punk",
                tracks: [aroundTheWorld]
            )
            return CollectionResponse(detail: detail, likedSongs: [])

        default:
            let detail = CollectionDetail(
                provider: .youtubeMusic,
                browseId: browseId,
                title: browseId == "demo-pl-studio" ? "Studio Rotation" : "Late Night Analog",
                subtitle: "Playlist · 4 tracks",
                kind: .playlist,
                thumbnailUrl: browseId == "demo-pl-studio" ? "demo://currents" : "demo://ardour",
                tracks: [instantCrushShort, letItHappen, youveChanged, weirdFishes]
            )
            return CollectionResponse(detail: detail, likedSongs: [])
        }
    }

    static func moreArtistTracks(for browseId: String) -> [Track] {
        [getLucky, oneMoreTime, instantCrushShort, digitalLove, somethingAboutUs, giorgioByMoroder, veridisQuo, aroundTheWorld]
    }
}
