import Foundation
import MuzakCoreFFI

enum MuzakBridgeError: LocalizedError {
    case encodingFailed
    case nullResponse
    case invalidResponse
    case rpcFailed(String)

    var errorDescription: String? {
        switch self {
        case .encodingFailed:
            return "Failed to encode request"
        case .nullResponse:
            return "Core returned empty response"
        case .invalidResponse:
            return "Malformed response from core"
        case .rpcFailed(let message):
            return message
        }
    }
}

private struct RpcRequestEnvelope<Params: Encodable>: Encodable {
    let method: String
    let params: Params
}

private struct EmptyParams: Encodable {}

private struct RpcResponseEnvelope<Result: Decodable>: Decodable {
    let ok: Bool
    let result: Result?
    let error: String?
}

final class MuzakCoreBridge: @unchecked Sendable {
    static let shared = MuzakCoreBridge()

    private let queue = DispatchQueue(label: "open.muzak.ffi", qos: .userInitiated, attributes: .concurrent)
    private let playbackQueue = DispatchQueue(label: "open.muzak.ffi.playback", qos: .userInteractive, attributes: .concurrent)
    private let prewarmQueue = DispatchQueue(label: "open.muzak.ffi.prewarm", qos: .utility, attributes: .concurrent)
    private let initLock = NSLock()
    private var isInitialized = false

    private init() {}

    func initializeIfNeeded() async throws {
        if initLock.withLock({ isInitialized }) {
            return
        }

        try await withCheckedThrowingContinuation { (continuation: CheckedContinuation<Void, Error>) in
            queue.async { [self] in
                initLock.lock()
                defer { initLock.unlock() }

                if isInitialized {
                    continuation.resume()
                    return
                }
                let baseDir = FileManager.default.urls(for: .applicationSupportDirectory, in: .userDomainMask).first
                    ?? FileManager.default.temporaryDirectory
                let dataDir = baseDir.appendingPathComponent("Muzak", isDirectory: true)
                try? FileManager.default.createDirectory(at: dataDir, withIntermediateDirectories: true)

                let rawPtr = dataDir.path.withCString { cPath in
                    muzak_ios_init(cPath)
                }
                guard let rawPtr else {
                    continuation.resume(throwing: MuzakBridgeError.nullResponse)
                    return
                }
                let responseStr = String(cString: rawPtr)
                muzak_ios_free_string(rawPtr)

                guard let data = responseStr.data(using: .utf8),
                      let parsed = try? JSONSerialization.jsonObject(with: data) as? [String: Any],
                      let ok = parsed["ok"] as? Bool else {
                    continuation.resume(throwing: MuzakBridgeError.invalidResponse)
                    return
                }
                guard ok else {
                    let msg = (parsed["error"] as? String) ?? "Core init failed"
                    continuation.resume(throwing: MuzakBridgeError.rpcFailed(msg))
                    return
                }

                isInitialized = true
                continuation.resume()
            }
        }
    }

    func shutdown() {
        queue.sync(flags: .barrier) {
            initLock.lock()
            defer { initLock.unlock() }
            if isInitialized {
                muzak_ios_shutdown()
                isInitialized = false
            }
        }
    }

    func call<Result: Decodable>(_ method: String, on targetQueue: DispatchQueue? = nil) async throws -> Result {
        try await call(method, params: EmptyParams(), on: targetQueue)
    }

    func call<Params: Encodable, Result: Decodable>(
        _ method: String,
        params: Params,
        on targetQueue: DispatchQueue? = nil
    ) async throws -> Result {
        try await initializeIfNeeded()
        let requestData: Data
        do {
            let encoder = JSONEncoder()
            requestData = try encoder.encode(RpcRequestEnvelope(method: method, params: params))
        } catch {
            throw MuzakBridgeError.encodingFailed
        }
        guard let requestString = String(data: requestData, encoding: .utf8) else {
            throw MuzakBridgeError.encodingFailed
        }

        let dispatchQueue = targetQueue ?? queue
        let responseData: Data = try await withCheckedThrowingContinuation { continuation in
            dispatchQueue.async {
                let rawPtr = requestString.withCString { cReq in
                    muzak_ios_call(cReq)
                }
                guard let rawPtr else {
                    continuation.resume(throwing: MuzakBridgeError.nullResponse)
                    return
                }
                let responseString = String(cString: rawPtr)
                muzak_ios_free_string(rawPtr)
                guard let data = responseString.data(using: .utf8) else {
                    continuation.resume(throwing: MuzakBridgeError.invalidResponse)
                    return
                }
                continuation.resume(returning: data)
            }
        }

        let envelope: RpcResponseEnvelope<Result>
        do {
            let decoder = JSONDecoder()
            envelope = try decoder.decode(RpcResponseEnvelope<Result>.self, from: responseData)
        } catch {
            if let fallback = try? JSONSerialization.jsonObject(with: responseData) as? [String: Any],
               let ok = fallback["ok"] as? Bool,
               !ok,
               let msg = fallback["error"] as? String {
                throw MuzakBridgeError.rpcFailed(msg)
            }
            throw MuzakBridgeError.invalidResponse
        }

        if envelope.ok, let result = envelope.result {
            return result
        }
        throw MuzakBridgeError.rpcFailed(envelope.error ?? "Unknown error")
    }

    // MARK: - Spotify Direct PCM FFI

    func spotifyLoad(trackId: String, quality: AudioQuality, startPositionMs: UInt32 = 0) async throws {
        try await initializeIfNeeded()
        try await withCheckedThrowingContinuation { (continuation: CheckedContinuation<Void, Error>) in
            playbackQueue.async {
                let rawPtr = trackId.withCString { cTrack in
                    quality.rawValue.withCString { cQuality in
                        muzak_ios_spotify_load(cTrack, cQuality, startPositionMs)
                    }
                }
                guard let rawPtr else {
                    continuation.resume(throwing: MuzakBridgeError.nullResponse)
                    return
                }
                let responseString = String(cString: rawPtr)
                muzak_ios_free_string(rawPtr)
                guard let data = responseString.data(using: .utf8),
                      let json = try? JSONSerialization.jsonObject(with: data) as? [String: Any],
                      let ok = json["ok"] as? Bool else {
                    continuation.resume(throwing: MuzakBridgeError.invalidResponse)
                    return
                }
                guard ok else {
                    continuation.resume(throwing: MuzakBridgeError.rpcFailed((json["error"] as? String) ?? "Spotify load failed"))
                    return
                }
                continuation.resume()
            }
        }
    }

    func spotifyReadPcm(into buffer: UnsafeMutablePointer<Float>, maxSamples: Int) -> Int32 {
        guard maxSamples > 0 else { return 0 }
        return muzak_ios_spotify_read_pcm(buffer, maxSamples)
    }

    func spotifySeek(positionMs: UInt32) -> Bool {
        muzak_ios_spotify_seek(positionMs)
    }

    func spotifySetPaused(_ paused: Bool) {
        muzak_ios_spotify_set_paused(paused)
    }

    func spotifyStop() {
        muzak_ios_spotify_stop()
    }

    func spotifyDurationMs() -> UInt32 {
        muzak_ios_spotify_duration_ms()
    }

    // MARK: - Typed RPC Methods

    func authStatus() async throws -> AuthStatus {
        try await call("auth_status")
    }

    func setYtmCookies(cookie: String, accountLabel: String?, authUser: String?) async throws -> AuthStatus {
        struct Params: Encodable {
            let cookie: String
            let account_label: String?
            let auth_user: String?
        }
        return try await call("ytm_set_cookies", params: Params(cookie: cookie, account_label: accountLabel, auth_user: authUser))
    }

    func ytmSignOut() async throws -> AuthStatus {
        try await call("ytm_sign_out")
    }

    func spotifyStartOAuth(redirectUri: String? = nil) async throws -> SpotifyOAuthStart {
        struct Params: Encodable {
            let redirect_uri: String?
        }
        return try await call("spotify_start_oauth", params: Params(redirect_uri: redirectUri))
    }

    func spotifyCompleteOAuth(callbackUrl: String) async throws -> AuthStatus {
        struct Params: Encodable {
            let callback_url: String
        }
        return try await call("spotify_complete_oauth", params: Params(callback_url: callbackUrl))
    }

    func spotifySignOut() async throws -> AuthStatus {
        try await call("spotify_sign_out")
    }

    func getHome(provider: MusicProvider) async throws -> HomeResponse {
        struct Params: Encodable { let provider: MusicProvider }
        return try await call("get_home", params: Params(provider: provider))
    }

    func search(query: String, filter: SearchFilter, provider: MusicProvider) async throws -> SearchResponse {
        struct Params: Encodable {
            let query: String
            let filter: SearchFilter
            let provider: MusicProvider
        }
        return try await call("search", params: Params(query: query, filter: filter, provider: provider))
    }

    func getLibrary(provider: MusicProvider) async throws -> LibraryResponse {
        struct Params: Encodable { let provider: MusicProvider }
        return try await call("get_library", params: Params(provider: provider))
    }

    func getHistory(provider: MusicProvider) async throws -> HistoryResponse {
        struct Params: Encodable { let provider: MusicProvider }
        return try await call("get_history", params: Params(provider: provider))
    }

    func browseCollection(browseId: String, provider: MusicProvider, kind: BrowseKind?) async throws -> CollectionResponse {
        struct Params: Encodable {
            let browse_id: String
            let provider: MusicProvider
            let kind: BrowseKind?
        }
        return try await call("browse_collection", params: Params(browse_id: browseId, provider: provider, kind: kind))
    }

    func loadMoreArtistTracks(browseId: String, provider: MusicProvider) async throws -> TracksResponse {
        struct Params: Encodable {
            let browse_id: String
            let provider: MusicProvider
        }
        return try await call("load_more_artist_tracks", params: Params(browse_id: browseId, provider: provider))
    }

    func getUpNext(videoId: String, playlistId: String?, provider: MusicProvider) async throws -> TracksResponse {
        struct Params: Encodable {
            let video_id: String
            let playlist_id: String?
            let provider: MusicProvider
        }
        return try await call("get_up_next", params: Params(video_id: videoId, playlist_id: playlistId, provider: provider))
    }

    func toggleLike(track: Track, liked: Bool) async throws -> ToggleLikeResponse {
        struct Params: Encodable {
            let track: Track
            let liked: Bool
        }
        return try await call("toggle_like", params: Params(track: track, liked: liked))
    }

    func createPlaylist(
        title: String,
        description: String?,
        privacy: PlaylistPrivacy,
        videoIds: [String],
        provider: MusicProvider
    ) async throws -> CreatePlaylistResponse {
        struct Params: Encodable {
            let title: String
            let description: String
            let privacy: PlaylistPrivacy
            let video_ids: [String]
            let provider: MusicProvider
        }
        return try await call(
            "create_playlist",
            params: Params(
                title: title,
                description: description ?? "",
                privacy: privacy,
                video_ids: videoIds,
                provider: provider
            )
        )
    }

    func addToPlaylist(playlistId: String, videoIds: [String], provider: MusicProvider) async throws -> AddToPlaylistResponse {
        struct Params: Encodable {
            let playlist_id: String
            let video_ids: [String]
            let provider: MusicProvider
        }
        return try await call("add_to_playlist", params: Params(playlist_id: playlistId, video_ids: videoIds, provider: provider))
    }

    func removeFromPlaylist(
        playlistId: String,
        items: [(videoId: String, setVideoId: String?)],
        provider: MusicProvider
    ) async throws -> RemoveFromPlaylistResponse {
        struct Item: Encodable {
            let video_id: String
            let set_video_id: String?
        }
        struct Params: Encodable {
            let playlist_id: String
            let items: [Item]
            let provider: MusicProvider
        }
        return try await call(
            "remove_from_playlist",
            params: Params(
                playlist_id: playlistId,
                items: items.map { Item(video_id: $0.videoId, set_video_id: $0.setVideoId) },
                provider: provider
            )
        )
    }

    func recordHistory(track: Track) async throws -> RecordHistoryResponse {
        struct Params: Encodable { let track: Track }
        return try await call("record_history", params: Params(track: track))
    }

    func resolveStream(
        track: Track,
        quality: AudioQuality,
        bypassCache: Bool = false,
        usePrewarmQueue: Bool = false
    ) async throws -> ResolvedStream {
        struct Params: Encodable {
            let track: Track
            let quality: AudioQuality
            let bypass_cache: Bool
        }
        return try await call(
            "resolve_stream",
            params: Params(track: track, quality: quality, bypass_cache: bypassCache),
            on: usePrewarmQueue ? prewarmQueue : playbackQueue
        )
    }

    func ytmPremiumFormat(
        videoId: String,
        quality: AudioQuality,
        signatureTimestamp: UInt64? = nil,
        usePrewarmQueue: Bool = false
    ) async throws -> WebRemixAudioFormat {
        struct Params: Encodable {
            let video_id: String
            let quality: AudioQuality
            let signature_timestamp: UInt64?
        }
        return try await call(
            "ytm_premium_format",
            params: Params(video_id: videoId, quality: quality, signature_timestamp: signatureTimestamp),
            on: usePrewarmQueue ? prewarmQueue : playbackQueue
        )
    }

    func prewarmStreams(videoIds: [String], quality: AudioQuality) {
        var seen = Set<String>()
        var cleaned: [String] = []
        cleaned.reserveCapacity(videoIds.count)
        for raw in videoIds {
            let trimmed = raw.trimmingCharacters(in: .whitespacesAndNewlines)
            guard !trimmed.isEmpty, seen.insert(trimmed).inserted else { continue }
            cleaned.append(trimmed)
        }
        guard !cleaned.isEmpty else { return }

        struct Params: Encodable {
            let video_ids: [String]
            let quality: AudioQuality
        }
        struct PrewarmResponse: Decodable {
            let queued: Int
        }

        Task.detached(priority: .utility) { [self] in
            let _: PrewarmResponse? = try? await self.call(
                "prewarm_streams",
                params: Params(video_ids: cleaned, quality: quality),
                on: self.prewarmQueue
            )
        }
    }

    func getEq() async throws -> EqSettings {
        try await call("get_eq")
    }

    func setEq(_ settings: EqSettings) async throws -> EqSettings {
        try await call("set_eq", params: settings)
    }

    func shareUrl(track: Track? = nil, browse: BrowseSummary? = nil) async throws -> ShareUrlResponse {
        struct Params: Encodable {
            let track: Track?
            let browse: BrowseSummary?
        }
        return try await call("share_url", params: Params(track: track, browse: browse))
    }
}
