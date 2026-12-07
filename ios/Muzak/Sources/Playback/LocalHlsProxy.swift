import Darwin
import Foundation

struct ProxyPreparedStream: Sendable {
    let localPlaylistUrl: String
    let fallbackUrl: String?
    let userAgent: String
    let codec: String
    let bitrateKbps: Int?
    let durationSecs: Double?
    let itag: Int
    let videoId: String
    let isFromCache: Bool
}

enum LocalHlsProxyError: LocalizedError, Sendable {
    case bindFailed(String)
    case invalidSourceUrl
    case headerFetchFailed(String)
    case sidxParseFailed(String)
    case playlistParseFailed(String)
    case segmentFetchFailed(String)

    var errorDescription: String? {
        switch self {
        case .bindFailed(let message):
            return "Local HLS proxy failed to bind: \(message)"
        case .invalidSourceUrl:
            return "Invalid upstream audio stream URL"
        case .headerFetchFailed(let message):
            return "Failed to fetch audio stream header: \(message)"
        case .sidxParseFailed(let message):
            return "Failed to parse MP4 segment index: \(message)"
        case .playlistParseFailed(let message):
            return "Failed to parse HLS playlist: \(message)"
        case .segmentFetchFailed(let message):
            return "Failed to fetch audio segment: \(message)"
        }
    }
}

final class LocalHlsProxy: @unchecked Sendable {
    static let shared = LocalHlsProxy()

    // MARK: - Internal Models

    private enum SegmentSource: Sendable {
        case byteRange(url: URL, start: UInt64, end: UInt64, duration: Double)
        case remoteUrl(url: URL, duration: Double)
        case diskOnly(duration: Double)

        var duration: Double {
            switch self {
            case .byteRange(_, _, _, let d): return d
            case .remoteUrl(_, let d): return d
            case .diskOnly(let d): return d
            }
        }
    }

    private struct ProxySession: Sendable {
        let token: String
        let videoId: String
        let itag: Int
        let quality: AudioQuality
        let isFmp4: Bool
        let hasInitSegment: Bool
        let initSourceUrl: URL?
        let fallbackUrl: String?
        let userAgent: String
        let codec: String
        let bitrateKbps: Int?
        let durationSecs: Double?
        let segments: [SegmentSource]
        let targetDuration: Int
        let mediaSequence: Int
        let hlsVersion: Int
        let isDiskBacked: Bool
        let createdAt: Date

        var initCacheKey: String {
            "\(videoId)_\(itag)_init"
        }

        func segmentCacheKey(_ index: Int) -> String {
            "\(videoId)_\(itag)_seg_\(index)"
        }

        func buildPlaylist(port: UInt16) -> String {
            let base = "http://127.0.0.1:\(port)/t/\(token)"
            var lines: [String] = []
            lines.reserveCapacity(segments.count * 2 + 8)
            lines.append("#EXTM3U")
            lines.append("#EXT-X-VERSION:\(hlsVersion)")
            lines.append("#EXT-X-PLAYLIST-TYPE:VOD")
            lines.append("#EXT-X-TARGETDURATION:\(max(1, targetDuration))")
            lines.append("#EXT-X-MEDIA-SEQUENCE:\(mediaSequence)")
            if hasInitSegment {
                lines.append("#EXT-X-MAP:URI=\"\(base)/init.mp4\"")
            }
            let ext = isFmp4 ? "m4s" : "ts"
            for (idx, seg) in segments.enumerated() {
                let dur = max(0.001, seg.duration)
                lines.append(String(format: "#EXTINF:%.6f,", dur))
                lines.append("\(base)/seg/\(idx).\(ext)")
            }
            lines.append("#EXT-X-ENDLIST")
            return lines.joined(separator: "\n") + "\n"
        }
    }

    private struct PrepareKey: Hashable, Sendable {
        let videoId: String
        let itag: Int
        let isFmp4: Bool
    }

    private struct InFlightTaskEntry<T: Sendable> {
        let id: UUID
        let task: Task<T, Error>
    }

    private struct DiskCacheMeta: Codable, Sendable {
        let videoId: String
        let itag: Int
        let quality: String
        let codec: String
        let bitrateKbps: Int?
        let durationSecs: Double?
        let isFmp4: Bool
        let hasInitSegment: Bool?
        let segmentCount: Int
        let segmentDurations: [Double]
        let totalBytesHint: UInt64?
        let userAgent: String?
        let targetDuration: Int?
        let mediaSequence: Int?
        let hlsVersion: Int?
    }

    // MARK: - Constants & Queues

    private static let sessionTTL: TimeInterval = 20 * 60
    private static let maxActiveSessions = 192
    private static let ramCacheLimitBytes = 64 * 1024 * 1024
    private static let diskCacheLimitBytes: UInt64 = 300 * 1024 * 1024
    private static let diskSweepWriteThresholdBytes: UInt64 = 4 * 1024 * 1024
    private static let maxHeaderRequestBytes = 16 * 1024
    private static let defaultUserAgent =
        "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.3 Safari/605.1.15"

    private let serverLock = NSLock()
    private let sessionLock = NSLock()
    private let inFlightLock = NSLock()

    private let acceptQueue = DispatchQueue(label: "open.muzak.hls-proxy.accept", qos: .userInitiated)
    private let connectionQueue = DispatchQueue(
        label: "open.muzak.hls-proxy.conn",
        qos: .userInitiated,
        attributes: .concurrent
    )
    private let diskIoQueue = DispatchQueue(label: "open.muzak.hls-proxy.disk-io", qos: .utility)

    private let urlSession: URLSession
    private let ramCache = RamSegmentCache(maxBytes: ramCacheLimitBytes)
    private let diskCacheDirectory: URL

    // Protected by `serverLock`.
    private var listenFd: Int32 = -1
    private var boundPort: UInt16 = 0
    private var isListening = false
    private var serverGeneration: UInt64 = 0

    // Protected by `sessionLock`.
    private var sessionGeneration: UInt64 = 0
    private var sessionsByToken: [String: ProxySession] = [:]
    private var sessionOrder: [String] = []

    // Protected by `inFlightLock`.
    private var inFlightSegments: [String: InFlightTaskEntry<Data>] = [:]
    private var inFlightPrepares: [PrepareKey: InFlightTaskEntry<ProxyPreparedStream>] = [:]

    // Accessed exclusively on `diskIoQueue`.
    private var bytesWrittenSinceSweep: UInt64 = 0

    private init() {
        let config = URLSessionConfiguration.ephemeral
        config.urlCache = nil
        config.requestCachePolicy = .reloadIgnoringLocalCacheData
        config.httpMaximumConnectionsPerHost = 6
        config.timeoutIntervalForRequest = 15
        config.timeoutIntervalForResource = 45
        config.waitsForConnectivity = false
        self.urlSession = URLSession(configuration: config)

        let cachesDir = FileManager.default.urls(for: .cachesDirectory, in: .userDomainMask).first
            ?? FileManager.default.temporaryDirectory
        self.diskCacheDirectory = cachesDir.appendingPathComponent("MuzakAudio", isDirectory: true)
    }

    // MARK: - Public Lifecycle

    @discardableResult
    func ensureStarted() throws -> UInt16 {
        serverLock.lock()
        defer { serverLock.unlock() }

        if isListening, listenFd >= 0, boundPort > 0, Self.isSocketAlive(listenFd) {
            return boundPort
        }

        if listenFd >= 0 {
            let oldFd = listenFd
            listenFd = -1
            Darwin.shutdown(oldFd, SHUT_RDWR)
            Darwin.close(oldFd)
        }
        isListening = false
        boundPort = 0

        let fd = Darwin.socket(AF_INET, SOCK_STREAM, IPPROTO_TCP)
        guard fd >= 0 else {
            throw LocalHlsProxyError.bindFailed("socket() failed with errno \(errno)")
        }

        var one: Int32 = 1
        Darwin.setsockopt(fd, SOL_SOCKET, SO_REUSEADDR, &one, socklen_t(MemoryLayout<Int32>.size))
        Darwin.setsockopt(fd, SOL_SOCKET, SO_NOSIGPIPE, &one, socklen_t(MemoryLayout<Int32>.size))

        var addr = sockaddr_in()
        addr.sin_len = UInt8(MemoryLayout<sockaddr_in>.size)
        addr.sin_family = sa_family_t(AF_INET)
        addr.sin_port = in_port_t(0).bigEndian
        addr.sin_addr = in_addr(s_addr: INADDR_LOOPBACK.bigEndian)

        let bindResult = withUnsafePointer(to: &addr) { ptr in
            ptr.withMemoryRebound(to: sockaddr.self, capacity: 1) { sockPtr in
                Darwin.bind(fd, sockPtr, socklen_t(MemoryLayout<sockaddr_in>.size))
            }
        }
        guard bindResult == 0 else {
            let err = errno
            Darwin.close(fd)
            throw LocalHlsProxyError.bindFailed("bind() failed with errno \(err)")
        }

        guard Darwin.listen(fd, 128) == 0 else {
            let err = errno
            Darwin.close(fd)
            throw LocalHlsProxyError.bindFailed("listen() failed with errno \(err)")
        }

        var boundAddr = sockaddr_in()
        var boundLen = socklen_t(MemoryLayout<sockaddr_in>.size)
        let nameResult = withUnsafeMutablePointer(to: &boundAddr) { ptr in
            ptr.withMemoryRebound(to: sockaddr.self, capacity: 1) { sockPtr in
                Darwin.getsockname(fd, sockPtr, &boundLen)
            }
        }
        guard nameResult == 0 else {
            let err = errno
            Darwin.close(fd)
            throw LocalHlsProxyError.bindFailed("getsockname() failed with errno \(err)")
        }

        let port = UInt16(bigEndian: boundAddr.sin_port)
        guard port > 0 else {
            Darwin.close(fd)
            throw LocalHlsProxyError.bindFailed("getsockname() returned port 0")
        }

        serverGeneration &+= 1
        let generation = serverGeneration
        listenFd = fd
        boundPort = port
        isListening = true

        acceptQueue.async { [self] in
            self.runAcceptLoop(listenFd: fd, generation: generation)
        }

        return port
    }

    func handleForegroundReturn() {
        let needsRestart: Bool = serverLock.withLock {
            !(isListening && listenFd >= 0 && boundPort > 0 && Self.isSocketAlive(listenFd))
        }
        if needsRestart {
            _ = try? ensureStarted()
        }
    }

    func clearMemoryCache() {
        ramCache.clear()
        sessionLock.withLock {
            sessionGeneration &+= 1
            sessionsByToken.removeAll()
            sessionOrder.removeAll()
        }
        let prepareTasksToCancel: [Task<ProxyPreparedStream, Error>] = inFlightLock.withLock {
            let tasks = Array(inFlightPrepares.values.map(\.task))
            inFlightPrepares.removeAll()
            return tasks
        }
        for task in prepareTasksToCancel {
            task.cancel()
        }
    }

    // MARK: - Instant Cache Lookup

    private static func compatibleItags(for quality: AudioQuality, requirePremium: Bool) -> [Int] {
        switch quality {
        case .standard:
            return [140, 233, 234]
        case .best, .high:
            return requirePremium ? [141] : [141, 140, 234]
        }
    }

    func instantPreparedStream(
        videoId: String,
        quality: AudioQuality,
        requirePremium: Bool = false
    ) -> ProxyPreparedStream? {
        guard let port = try? ensureStarted() else {
            return nil
        }

        // 1. Check active in-memory sessions matching videoId within 20-min TTL.
        if let active = findReadyActiveSession(
            videoId: videoId,
            quality: quality,
            requirePremium: requirePremium
        ) {
            return makePreparedStream(from: active, port: port, isFromCache: true)
        }

        // 2. Check disk cache directories for a completely cached track.
        let generation = currentSessionGeneration()
        let diskCandidateItags = Self.compatibleItags(for: quality, requirePremium: requirePremium)
        for itag in diskCandidateItags {
            if let diskSession = loadCompleteDiskSession(videoId: videoId, itag: itag, requestedQuality: quality) {
                guard registerSession(diskSession, expectedGeneration: generation) else {
                    return nil
                }
                return makePreparedStream(from: diskSession, port: port, isFromCache: true)
            }
        }

        return nil
    }

    // MARK: - Prepare fMP4 Stream (ISO BMFF sidx -> HLS)

    func prepareFmp4Stream(
        _ stream: DecipheredPremiumStream,
        fallbackUrl: String? = nil,
        prewarmSegment0: Bool = true
    ) async throws -> ProxyPreparedStream {
        let port = try ensureStarted()
        guard let sourceUrl = URL(string: stream.url) else {
            throw LocalHlsProxyError.invalidSourceUrl
        }

        let key = PrepareKey(videoId: stream.videoId, itag: stream.itag, isFmp4: true)
        let expectedGeneration = currentSessionGeneration()
        let task = getOrCreatePrepareTask(for: key) { entryId in
            Task<ProxyPreparedStream, Error> { [self] in
                defer {
                    self.clearPrepareTask(for: key, id: entryId)
                }
                return try await self.performPrepareFmp4(
                    stream: stream,
                    sourceUrl: sourceUrl,
                    fallbackUrl: fallbackUrl,
                    prewarmSegment0: prewarmSegment0,
                    port: port,
                    expectedGeneration: expectedGeneration
                )
            }
        }
        return try await task.value
    }

    private func performPrepareFmp4(
        stream: DecipheredPremiumStream,
        sourceUrl: URL,
        fallbackUrl: String?,
        prewarmSegment0: Bool,
        port: UInt16,
        expectedGeneration: UInt64
    ) async throws -> ProxyPreparedStream {
        try Task.checkCancellation()
        guard currentSessionGeneration() == expectedGeneration else {
            throw CancellationError()
        }
        var endInclusive = max(UInt64(4095), stream.indexRange?.1 ?? 4095)
        if let contentLength = stream.contentLength, contentLength > 0 {
            endInclusive = min(endInclusive, contentLength - 1)
        }

        var headerData = try await fetchUpstreamRange(
            url: sourceUrl,
            start: 0,
            end: endInclusive,
            userAgent: stream.userAgent
        )

        var parsedResult = Mp4SidxParser.parse(headerData)
        if case .incomplete(let neededEnd) = parsedResult {
            var retryEnd = max(UInt64(16383), neededEnd)
            retryEnd = min(retryEnd, 262_143)
            if let contentLength = stream.contentLength, contentLength > 0 {
                retryEnd = min(retryEnd, contentLength - 1)
            }
            if retryEnd > endInclusive {
                headerData = try await fetchUpstreamRange(
                    url: sourceUrl,
                    start: 0,
                    end: retryEnd,
                    userAgent: stream.userAgent
                )
                parsedResult = Mp4SidxParser.parse(headerData)
            }
        }

        let parsed: Mp4SidxParser.ParsedSidx
        switch parsedResult {
        case .parsed(let value):
            parsed = value
        case .incomplete:
            throw LocalHlsProxyError.sidxParseFailed("MP4 header boxes incomplete within fetched range")
        case .failed(let reason):
            throw LocalHlsProxyError.sidxParseFailed(reason)
        }

        let segments: [SegmentSource] = parsed.segments.map { seg in
            .byteRange(url: sourceUrl, start: seg.startByte, end: seg.endByte, duration: seg.duration)
        }
        let totalDuration = parsed.segments.reduce(0.0) { $0 + $1.duration }
        let resolvedDuration = totalDuration > 0 ? totalDuration : stream.durationSecs
        let maxSegDur = parsed.segments.map(\.duration).max() ?? 10.0
        let targetDuration = max(1, Int(ceil(maxSegDur)))

        let token = UUID().uuidString.replacingOccurrences(of: "-", with: "").lowercased()
        let session = ProxySession(
            token: token,
            videoId: stream.videoId,
            itag: stream.itag,
            quality: stream.quality,
            isFmp4: true,
            hasInitSegment: true,
            initSourceUrl: nil,
            fallbackUrl: fallbackUrl,
            userAgent: stream.userAgent,
            codec: stream.codec,
            bitrateKbps: stream.bitrateKbps,
            durationSecs: resolvedDuration,
            segments: segments,
            targetDuration: targetDuration,
            mediaSequence: 0,
            hlsVersion: 7,
            isDiskBacked: false,
            createdAt: Date()
        )

        try Task.checkCancellation()
        guard registerSession(session, expectedGeneration: expectedGeneration) else {
            throw CancellationError()
        }
        ramCache.set(parsed.initBytes, forKey: session.initCacheKey)
        scheduleDiskInitAndMetaWrite(
            session: session,
            initBytes: parsed.initBytes,
            totalBytesHint: stream.contentLength
        )

        if prewarmSegment0 && !segments.isEmpty {
            _ = try await fetchSegmentData(session: session, index: 0)
        }

        try Task.checkCancellation()
        guard currentSessionGeneration() == expectedGeneration else {
            throw CancellationError()
        }

        let activePort = (try? ensureStarted()) ?? port
        return makePreparedStream(from: session, port: activePort, isFromCache: false)
    }

    // MARK: - Prepare MPEG-TS HLS Stream

    func prepareHlsStream(
        videoId: String,
        quality: AudioQuality,
        playlistUrl: String,
        fallbackUrl: String?,
        userAgent: String,
        codec: String,
        bitrateKbps: Int?,
        durationSecs: Double?,
        prewarmInitialSegments: Bool = true
    ) async throws -> ProxyPreparedStream {
        let port = try ensureStarted()
        guard let initialUrl = URL(string: playlistUrl) else {
            throw LocalHlsProxyError.invalidSourceUrl
        }

        let inferredItag = HlsPlaylistParser.extractItag(from: playlistUrl)
            ?? (quality == .standard ? 233 : 234)
        let key = PrepareKey(videoId: videoId, itag: inferredItag, isFmp4: false)
        let expectedGeneration = currentSessionGeneration()

        let task = getOrCreatePrepareTask(for: key) { entryId in
            Task<ProxyPreparedStream, Error> { [self] in
                defer {
                    self.clearPrepareTask(for: key, id: entryId)
                }
                return try await self.performPrepareHls(
                    videoId: videoId,
                    quality: quality,
                    inferredItag: inferredItag,
                    initialUrl: initialUrl,
                    fallbackUrl: fallbackUrl,
                    userAgent: userAgent,
                    codec: codec,
                    bitrateKbps: bitrateKbps,
                    durationSecs: durationSecs,
                    prewarmInitialSegments: prewarmInitialSegments,
                    port: port,
                    expectedGeneration: expectedGeneration
                )
            }
        }
        return try await task.value
    }

    private func performPrepareHls(
        videoId: String,
        quality: AudioQuality,
        inferredItag: Int,
        initialUrl: URL,
        fallbackUrl: String?,
        userAgent: String,
        codec: String,
        bitrateKbps: Int?,
        durationSecs: Double?,
        prewarmInitialSegments: Bool,
        port: UInt16,
        expectedGeneration: UInt64
    ) async throws -> ProxyPreparedStream {
        try Task.checkCancellation()
        guard currentSessionGeneration() == expectedGeneration else {
            throw CancellationError()
        }
        let initialText = try await fetchUpstreamText(url: initialUrl, userAgent: userAgent)

        let mediaUrl: URL
        let mediaText: String
        if HlsPlaylistParser.isMasterPlaylist(initialText) {
            guard let chosenUrl = HlsPlaylistParser.selectVariantUrl(
                from: initialText,
                baseUrl: initialUrl,
                quality: quality
            ) else {
                throw LocalHlsProxyError.playlistParseFailed("Master playlist contained no playable variant")
            }
            mediaUrl = chosenUrl
            mediaText = try await fetchUpstreamText(url: chosenUrl, userAgent: userAgent)
        } else {
            mediaUrl = initialUrl
            mediaText = initialText
        }

        let parsed = try HlsPlaylistParser.parseMediaPlaylist(mediaText, baseUrl: mediaUrl)
        let resolvedItag = HlsPlaylistParser.extractItag(from: mediaUrl.absoluteString) ?? inferredItag

        let segments: [SegmentSource] = parsed.segments.map { seg in
            .remoteUrl(url: seg.url, duration: seg.duration)
        }
        let totalDuration = parsed.segments.reduce(0.0) { $0 + $1.duration }
        let resolvedDuration = totalDuration > 0 ? totalDuration : durationSecs
        let hasInit = parsed.initMapUrl != nil
        let isFmp4 = hasInit
            || (parsed.segments.first?.url.pathExtension.lowercased() == "m4s")
            || (parsed.segments.first?.url.pathExtension.lowercased() == "mp4")
        let hlsVersion = parsed.version ?? ((hasInit || isFmp4) ? 7 : 3)

        let token = UUID().uuidString.replacingOccurrences(of: "-", with: "").lowercased()
        let session = ProxySession(
            token: token,
            videoId: videoId,
            itag: resolvedItag,
            quality: quality,
            isFmp4: isFmp4,
            hasInitSegment: hasInit,
            initSourceUrl: parsed.initMapUrl,
            fallbackUrl: fallbackUrl,
            userAgent: userAgent,
            codec: codec,
            bitrateKbps: bitrateKbps,
            durationSecs: resolvedDuration,
            segments: segments,
            targetDuration: parsed.targetDuration,
            mediaSequence: parsed.mediaSequence,
            hlsVersion: hlsVersion,
            isDiskBacked: false,
            createdAt: Date()
        )

        try Task.checkCancellation()
        guard registerSession(session, expectedGeneration: expectedGeneration) else {
            throw CancellationError()
        }
        scheduleDiskMetaWrite(session: session, totalBytesHint: nil)

        if prewarmInitialSegments && !segments.isEmpty {
            if hasInit {
                _ = try await fetchInitData(session: session)
            }
            if segments.count > 1 {
                async let seg0Task: Data = fetchSegmentData(session: session, index: 0)
                async let seg1Task: Data? = try? fetchSegmentData(session: session, index: 1)
                _ = try await seg0Task
                _ = await seg1Task
            } else {
                _ = try await fetchSegmentData(session: session, index: 0)
            }
        }

        try Task.checkCancellation()
        guard currentSessionGeneration() == expectedGeneration else {
            throw CancellationError()
        }

        let activePort = (try? ensureStarted()) ?? port
        return makePreparedStream(from: session, port: activePort, isFromCache: false)
    }

    // MARK: - Socket Accept & HTTP Server

    private func runAcceptLoop(listenFd fd: Int32, generation: UInt64) {
        while true {
            var clientAddr = sockaddr_in()
            var clientLen = socklen_t(MemoryLayout<sockaddr_in>.size)
            let clientFd = withUnsafeMutablePointer(to: &clientAddr) { ptr in
                ptr.withMemoryRebound(to: sockaddr.self, capacity: 1) { sockPtr in
                    Darwin.accept(fd, sockPtr, &clientLen)
                }
            }

            if clientFd < 0 {
                let err = errno
                if err == EINTR || err == EAGAIN || err == EWOULDBLOCK {
                    continue
                }
                serverLock.lock()
                if self.serverGeneration == generation && self.listenFd == fd {
                    Darwin.shutdown(fd, SHUT_RDWR)
                    Darwin.close(fd)
                    self.listenFd = -1
                    self.boundPort = 0
                    self.isListening = false
                }
                serverLock.unlock()
                break
            }

            var one: Int32 = 1
            Darwin.setsockopt(clientFd, SOL_SOCKET, SO_NOSIGPIPE, &one, socklen_t(MemoryLayout<Int32>.size))
            var timeout = timeval(tv_sec: 15, tv_usec: 0)
            Darwin.setsockopt(clientFd, SOL_SOCKET, SO_RCVTIMEO, &timeout, socklen_t(MemoryLayout<timeval>.size))
            Darwin.setsockopt(clientFd, SOL_SOCKET, SO_SNDTIMEO, &timeout, socklen_t(MemoryLayout<timeval>.size))

            connectionQueue.async { [self] in
                self.handleClientConnection(clientFd)
            }
        }
    }

    private func handleClientConnection(_ clientFd: Int32) {
        var shouldCloseHere = true
        defer {
            if shouldCloseHere {
                Darwin.close(clientFd)
            }
        }

        guard let request = Self.readHttpRequest(from: clientFd) else {
            return
        }

        let isHead = request.method == "HEAD"
        guard request.method == "GET" || isHead else {
            Self.sendSimpleResponse(
                fd: clientFd,
                statusLine: "405 Method Not Allowed",
                contentType: "text/plain",
                body: Data(),
                isHead: isHead
            )
            return
        }

        guard let route = Self.parseRoute(request.path) else {
            Self.sendNotFound(fd: clientFd, isHead: isHead)
            return
        }

        guard let session = sessionForToken(route.token) else {
            Self.sendNotFound(fd: clientFd, isHead: isHead)
            return
        }

        switch route {
        case .playlist:
            let port = currentBoundPort()
            let playlistData = Data(session.buildPlaylist(port: port).utf8)
            Self.sendDataResponse(
                fd: clientFd,
                data: playlistData,
                contentType: "application/vnd.apple.mpegurl",
                rangeHeader: nil,
                isHead: isHead
            )

        case .initSegment:
            guard session.hasInitSegment else {
                Self.sendNotFound(fd: clientFd, isHead: isHead)
                return
            }
            if let cached = ramCache.get(session.initCacheKey) {
                Self.sendDataResponse(
                    fd: clientFd,
                    data: cached,
                    contentType: "audio/mp4",
                    rangeHeader: request.rangeHeader,
                    isHead: isHead
                )
                return
            }
            if let diskData = readDiskInit(videoId: session.videoId, itag: session.itag) {
                ramCache.set(diskData, forKey: session.initCacheKey)
                touchDiskDirectoryAsync(videoId: session.videoId, itag: session.itag)
                Self.sendDataResponse(
                    fd: clientFd,
                    data: diskData,
                    contentType: "audio/mp4",
                    rangeHeader: request.rangeHeader,
                    isHead: isHead
                )
                return
            }

            shouldCloseHere = false
            Task.detached(priority: .userInitiated) { [self] in
                defer { Darwin.close(clientFd) }
                do {
                    let data = try await self.fetchInitData(session: session)
                    Self.sendDataResponse(
                        fd: clientFd,
                        data: data,
                        contentType: "audio/mp4",
                        rangeHeader: request.rangeHeader,
                        isHead: isHead
                    )
                } catch {
                    Self.sendSimpleResponse(
                        fd: clientFd,
                        statusLine: "502 Bad Gateway",
                        contentType: "text/plain",
                        body: Data(),
                        isHead: isHead
                    )
                }
            }

        case .mediaSegment(_, let index, let isFmp4Ext):
            guard index >= 0 && index < session.segments.count else {
                Self.sendNotFound(fd: clientFd, isHead: isHead)
                return
            }
            let contentType = isFmp4Ext ? "audio/mp4" : "video/mp2t"
            let segKey = session.segmentCacheKey(index)

            if !isHead {
                scheduleLookaheadPrefetch(session: session, currentIndex: index)
            }

            // Fast path: already in RAM cache.
            if let cached = ramCache.get(segKey) {
                Self.sendDataResponse(
                    fd: clientFd,
                    data: cached,
                    contentType: contentType,
                    rangeHeader: request.rangeHeader,
                    isHead: isHead
                )
                return
            }

            // Fast path: already on disk.
            if let diskData = readDiskSegment(videoId: session.videoId, itag: session.itag, index: index) {
                ramCache.set(diskData, forKey: segKey)
                touchDiskDirectoryAsync(videoId: session.videoId, itag: session.itag)
                Self.sendDataResponse(
                    fd: clientFd,
                    data: diskData,
                    contentType: contentType,
                    rangeHeader: request.rangeHeader,
                    isHead: isHead
                )
                return
            }

            // Async upstream fetch path with deduplication.
            shouldCloseHere = false
            Task.detached(priority: .userInitiated) { [self] in
                defer { Darwin.close(clientFd) }
                do {
                    let data = try await self.fetchSegmentData(session: session, index: index)
                    Self.sendDataResponse(
                        fd: clientFd,
                        data: data,
                        contentType: contentType,
                        rangeHeader: request.rangeHeader,
                        isHead: isHead
                    )
                } catch {
                    Self.sendSimpleResponse(
                        fd: clientFd,
                        statusLine: "502 Bad Gateway",
                        contentType: "text/plain",
                        body: Data(),
                        isHead: isHead
                    )
                }
            }
        }
    }

    // MARK: - Segment & Init Fetching with Deduplication & Lookahead

    private func fetchInitData(session: ProxySession) async throws -> Data {
        let key = session.initCacheKey
        if let cached = ramCache.get(key) {
            return cached
        }
        if let diskData = readDiskInit(videoId: session.videoId, itag: session.itag) {
            ramCache.set(diskData, forKey: key)
            touchDiskDirectoryAsync(videoId: session.videoId, itag: session.itag)
            return diskData
        }
        guard let initUrl = session.initSourceUrl else {
            throw LocalHlsProxyError.segmentFetchFailed("Init segment unavailable")
        }

        let task = getOrCreateSegmentTask(for: key) { entryId in
            Task<Data, Error> { [self] in
                defer { self.clearSegmentTask(for: key, id: entryId) }
                let data = try await self.fetchUpstreamBytes(url: initUrl, userAgent: session.userAgent)
                self.ramCache.set(data, forKey: key)
                self.scheduleDiskInitWrite(videoId: session.videoId, itag: session.itag, data: data)
                return data
            }
        }
        return try await task.value
    }

    private func fetchSegmentData(session: ProxySession, index: Int) async throws -> Data {
        guard index >= 0 && index < session.segments.count else {
            throw LocalHlsProxyError.segmentFetchFailed("Segment index \(index) out of range")
        }

        let key = session.segmentCacheKey(index)
        if let cached = ramCache.get(key) {
            return cached
        }
        if let diskData = readDiskSegment(videoId: session.videoId, itag: session.itag, index: index) {
            ramCache.set(diskData, forKey: key)
            touchDiskDirectoryAsync(videoId: session.videoId, itag: session.itag)
            return diskData
        }

        let source = session.segments[index]
        let task = getOrCreateSegmentTask(for: key) { entryId in
            Task<Data, Error> { [self] in
                defer { self.clearSegmentTask(for: key, id: entryId) }
                let data: Data
                switch source {
                case .byteRange(let url, let start, let end, _):
                    data = try await self.fetchUpstreamRange(
                        url: url,
                        start: start,
                        end: end,
                        userAgent: session.userAgent
                    )
                case .remoteUrl(let url, _):
                    data = try await self.fetchUpstreamBytes(url: url, userAgent: session.userAgent)
                case .diskOnly:
                    if let diskData = self.readDiskSegment(videoId: session.videoId, itag: session.itag, index: index) {
                        data = diskData
                    } else {
                        throw LocalHlsProxyError.segmentFetchFailed("Cached segment \(index) missing from disk")
                    }
                }
                self.ramCache.set(data, forKey: key)
                self.scheduleDiskSegmentWrite(
                    videoId: session.videoId,
                    itag: session.itag,
                    index: index,
                    data: data
                )
                return data
            }
        }

        return try await task.value
    }

    private func scheduleLookaheadPrefetch(session: ProxySession, currentIndex: Int) {
        for offset in 1...2 {
            let nextIdx = currentIndex + offset
            guard nextIdx < session.segments.count else { break }
            let segKey = session.segmentCacheKey(nextIdx)
            if ramCache.contains(segKey) {
                continue
            }
            if hasInFlightSegment(for: segKey) {
                continue
            }
            if case .diskOnly = session.segments[nextIdx] {
                continue
            }
            if hasDiskSegment(videoId: session.videoId, itag: session.itag, index: nextIdx) {
                continue
            }
            Task.detached(priority: .utility) { [self] in
                _ = try? await self.fetchSegmentData(session: session, index: nextIdx)
            }
        }
    }

    // MARK: - Upstream HTTP Helpers

    private func fetchUpstreamRange(
        url: URL,
        start: UInt64,
        end: UInt64,
        userAgent: String
    ) async throws -> Data {
        var request = URLRequest(url: url)
        request.httpMethod = "GET"
        request.setValue(userAgent, forHTTPHeaderField: "User-Agent")
        request.setValue("bytes=\(start)-\(end)", forHTTPHeaderField: "Range")
        return try await executeUpstreamRequest(
            request,
            isHeader: start == 0,
            expectedRangeStart: start
        )
    }

    private func fetchUpstreamBytes(url: URL, userAgent: String) async throws -> Data {
        var request = URLRequest(url: url)
        request.httpMethod = "GET"
        request.setValue(userAgent, forHTTPHeaderField: "User-Agent")
        return try await executeUpstreamRequest(request, isHeader: false)
    }

    private func fetchUpstreamText(url: URL, userAgent: String) async throws -> String {
        let data = try await fetchUpstreamBytes(url: url, userAgent: userAgent)
        guard let text = String(data: data, encoding: .utf8), !text.isEmpty else {
            throw LocalHlsProxyError.playlistParseFailed("Empty or non-UTF8 playlist response")
        }
        return text
    }

    private func executeUpstreamRequest(
        _ request: URLRequest,
        isHeader: Bool,
        expectedRangeStart: UInt64? = nil
    ) async throws -> Data {
        var lastError: Error?
        for attempt in 0..<2 {
            if Task.isCancelled {
                throw CancellationError()
            }
            do {
                let (data, response) = try await urlSession.data(for: request)
                guard let http = response as? HTTPURLResponse else {
                    throw isHeader
                        ? LocalHlsProxyError.headerFetchFailed("Non-HTTP response")
                        : LocalHlsProxyError.segmentFetchFailed("Non-HTTP response")
                }
                let isStatusValid: Bool
                if let rangeStart = expectedRangeStart {
                    isStatusValid = rangeStart > 0
                        ? (http.statusCode == 206)
                        : (http.statusCode == 200 || http.statusCode == 206)
                } else {
                    isStatusValid = (200...299).contains(http.statusCode)
                }
                if isStatusValid, !data.isEmpty {
                    return data
                }
                let err: LocalHlsProxyError = isHeader
                    ? .headerFetchFailed("Upstream HTTP \(http.statusCode)")
                    : .segmentFetchFailed("Upstream HTTP \(http.statusCode)")
                // Only retry on transient 5xx responses.
                if http.statusCode >= 500 && attempt == 0 {
                    lastError = err
                    continue
                }
                throw err
            } catch {
                if Task.isCancelled || error is CancellationError {
                    throw CancellationError()
                }
                if let proxyErr = error as? LocalHlsProxyError {
                    throw proxyErr
                }
                lastError = error
                if attempt == 0 {
                    continue
                }
            }
        }
        if Task.isCancelled {
            throw CancellationError()
        }
        let message = lastError?.localizedDescription ?? "Unknown upstream error"
        throw isHeader
            ? LocalHlsProxyError.headerFetchFailed(message)
            : LocalHlsProxyError.segmentFetchFailed(message)
    }

    // MARK: - Session & In-Flight Registry

    private func currentBoundPort() -> UInt16 {
        serverLock.withLock { boundPort }
    }

    private func currentSessionGeneration() -> UInt64 {
        sessionLock.withLock { sessionGeneration }
    }

    private func sessionForToken(_ token: String) -> ProxySession? {
        sessionLock.withLock { sessionsByToken[token] }
    }

    @discardableResult
    private func registerSession(_ session: ProxySession, expectedGeneration: UInt64) -> Bool {
        sessionLock.withLock {
            guard sessionGeneration == expectedGeneration else {
                return false
            }
            sessionsByToken[session.token] = session
            sessionOrder.removeAll { $0 == session.token }
            sessionOrder.append(session.token)

            while sessionOrder.count > Self.maxActiveSessions {
                let oldestToken = sessionOrder.removeFirst()
                sessionsByToken.removeValue(forKey: oldestToken)
            }
            return true
        }
    }

    private func findReadyActiveSession(
        videoId: String,
        quality: AudioQuality,
        requirePremium: Bool
    ) -> ProxySession? {
        let allowedItags = Self.compatibleItags(for: quality, requirePremium: requirePremium)
        let allowedItagSet = Set(allowedItags)
        let now = Date()
        let matchingSessions: [ProxySession] = sessionLock.withLock {
            sessionsByToken.values.filter { session in
                guard session.videoId == videoId else { return false }
                guard !session.segments.isEmpty else { return false }
                guard allowedItagSet.contains(session.itag) else { return false }
                return session.isDiskBacked || now.timeIntervalSince(session.createdAt) < Self.sessionTTL
            }
        }
        guard !matchingSessions.isEmpty else {
            return nil
        }

        let sorted = matchingSessions.sorted { lhs, rhs in
            let lRank = allowedItags.firstIndex(of: lhs.itag) ?? Int.max
            let rRank = allowedItags.firstIndex(of: rhs.itag) ?? Int.max
            if lRank != rRank {
                return lRank < rRank
            }
            return lhs.createdAt > rhs.createdAt
        }

        for session in sorted {
            if isSessionInstantReady(session) {
                return session
            }
        }
        return nil
    }

    private func isSessionInstantReady(_ session: ProxySession) -> Bool {
        if session.hasInitSegment {
            let initReady = ramCache.contains(session.initCacheKey)
                || hasDiskInit(videoId: session.videoId, itag: session.itag)
            guard initReady else { return false }
        }
        let seg0Key = session.segmentCacheKey(0)
        return ramCache.contains(seg0Key)
            || hasDiskSegment(videoId: session.videoId, itag: session.itag, index: 0)
    }

    private func makePreparedStream(
        from session: ProxySession,
        port: UInt16,
        isFromCache: Bool
    ) -> ProxyPreparedStream {
        ProxyPreparedStream(
            localPlaylistUrl: "http://127.0.0.1:\(port)/t/\(session.token)/index.m3u8",
            fallbackUrl: session.fallbackUrl,
            userAgent: session.userAgent,
            codec: session.codec,
            bitrateKbps: session.bitrateKbps,
            durationSecs: session.durationSecs,
            itag: session.itag,
            videoId: session.videoId,
            isFromCache: isFromCache
        )
    }

    private func getOrCreateSegmentTask(
        for key: String,
        create: (UUID) -> Task<Data, Error>
    ) -> Task<Data, Error> {
        inFlightLock.withLock {
            if let existing = inFlightSegments[key] {
                return existing.task
            }
            let id = UUID()
            let task = create(id)
            inFlightSegments[key] = InFlightTaskEntry(id: id, task: task)
            return task
        }
    }

    private func clearSegmentTask(for key: String, id: UUID) {
        inFlightLock.withLock {
            if inFlightSegments[key]?.id == id {
                inFlightSegments.removeValue(forKey: key)
            }
        }
    }

    private func hasInFlightSegment(for key: String) -> Bool {
        inFlightLock.withLock { inFlightSegments[key] != nil }
    }

    private func getOrCreatePrepareTask(
        for key: PrepareKey,
        create: (UUID) -> Task<ProxyPreparedStream, Error>
    ) -> Task<ProxyPreparedStream, Error> {
        inFlightLock.withLock {
            if let existing = inFlightPrepares[key] {
                return existing.task
            }
            let id = UUID()
            let task = create(id)
            inFlightPrepares[key] = InFlightTaskEntry(id: id, task: task)
            return task
        }
    }

    private func clearPrepareTask(for key: PrepareKey, id: UUID) {
        inFlightLock.withLock {
            if inFlightPrepares[key]?.id == id {
                inFlightPrepares.removeValue(forKey: key)
            }
        }
    }

    // MARK: - Disk Cache (Library/Caches/MuzakAudio/<sanitizedVideoId>_<itag>/)

    private func trackDirectoryUrl(videoId: String, itag: Int) -> URL {
        let safeId = Self.sanitizeVideoId(videoId)
        return diskCacheDirectory.appendingPathComponent("\(safeId)_\(itag)", isDirectory: true)
    }

    private func metaFileUrl(videoId: String, itag: Int) -> URL {
        trackDirectoryUrl(videoId: videoId, itag: itag).appendingPathComponent("meta.json", isDirectory: false)
    }

    private func initFileUrl(videoId: String, itag: Int) -> URL {
        trackDirectoryUrl(videoId: videoId, itag: itag).appendingPathComponent("init.mp4", isDirectory: false)
    }

    private func segmentFileUrl(videoId: String, itag: Int, index: Int) -> URL {
        trackDirectoryUrl(videoId: videoId, itag: itag).appendingPathComponent("seg_\(index).bin", isDirectory: false)
    }

    private func hasDiskInit(videoId: String, itag: Int) -> Bool {
        FileManager.default.fileExists(atPath: initFileUrl(videoId: videoId, itag: itag).path)
    }

    private func hasDiskSegment(videoId: String, itag: Int, index: Int) -> Bool {
        FileManager.default.fileExists(atPath: segmentFileUrl(videoId: videoId, itag: itag, index: index).path)
    }

    private func readDiskInit(videoId: String, itag: Int) -> Data? {
        try? Data(contentsOf: initFileUrl(videoId: videoId, itag: itag))
    }

    private func readDiskSegment(videoId: String, itag: Int, index: Int) -> Data? {
        try? Data(contentsOf: segmentFileUrl(videoId: videoId, itag: itag, index: index))
    }

    private func loadCompleteDiskSession(
        videoId: String,
        itag: Int,
        requestedQuality: AudioQuality
    ) -> ProxySession? {
        let fm = FileManager.default
        let metaUrl = metaFileUrl(videoId: videoId, itag: itag)
        guard let metaData = try? Data(contentsOf: metaUrl),
              let meta = try? JSONDecoder().decode(DiskCacheMeta.self, from: metaData),
              meta.segmentCount > 0,
              meta.segmentDurations.count == meta.segmentCount else {
            return nil
        }

        let requiresInit = meta.isFmp4 || (meta.hasInitSegment == true)
        if requiresInit && !fm.fileExists(atPath: initFileUrl(videoId: videoId, itag: itag).path) {
            return nil
        }

        let dir = trackDirectoryUrl(videoId: videoId, itag: itag)
        for idx in 0..<meta.segmentCount {
            let segPath = dir.appendingPathComponent("seg_\(idx).bin", isDirectory: false).path
            if !fm.fileExists(atPath: segPath) {
                return nil
            }
        }

        touchDiskDirectoryAsync(videoId: videoId, itag: itag)

        let segments: [SegmentSource] = meta.segmentDurations.map { .diskOnly(duration: $0) }
        let maxSegDur = meta.segmentDurations.max() ?? 10.0
        let targetDur = meta.targetDuration ?? max(1, Int(ceil(maxSegDur)))
        let hlsVersion = meta.hlsVersion ?? (requiresInit ? 7 : 3)
        let resolvedQuality = AudioQuality(rawValue: meta.quality) ?? requestedQuality
        let token = UUID().uuidString.replacingOccurrences(of: "-", with: "").lowercased()

        return ProxySession(
            token: token,
            videoId: meta.videoId,
            itag: meta.itag,
            quality: resolvedQuality,
            isFmp4: meta.isFmp4,
            hasInitSegment: requiresInit,
            initSourceUrl: nil,
            fallbackUrl: nil,
            userAgent: meta.userAgent ?? Self.defaultUserAgent,
            codec: meta.codec,
            bitrateKbps: meta.bitrateKbps,
            durationSecs: meta.durationSecs,
            segments: segments,
            targetDuration: targetDur,
            mediaSequence: meta.mediaSequence ?? 0,
            hlsVersion: hlsVersion,
            isDiskBacked: true,
            createdAt: Date()
        )
    }

    private func touchDiskDirectoryAsync(videoId: String, itag: Int) {
        let dir = trackDirectoryUrl(videoId: videoId, itag: itag)
        diskIoQueue.async {
            try? FileManager.default.setAttributes([.modificationDate: Date()], ofItemAtPath: dir.path)
        }
    }

    private func scheduleDiskMetaWrite(session: ProxySession, totalBytesHint: UInt64?) {
        let dir = trackDirectoryUrl(videoId: session.videoId, itag: session.itag)
        let meta = DiskCacheMeta(
            videoId: session.videoId,
            itag: session.itag,
            quality: session.quality.rawValue,
            codec: session.codec,
            bitrateKbps: session.bitrateKbps,
            durationSecs: session.durationSecs,
            isFmp4: session.isFmp4,
            hasInitSegment: session.hasInitSegment,
            segmentCount: session.segments.count,
            segmentDurations: session.segments.map(\.duration),
            totalBytesHint: totalBytesHint,
            userAgent: session.userAgent,
            targetDuration: session.targetDuration,
            mediaSequence: session.mediaSequence,
            hlsVersion: session.hlsVersion
        )
        diskIoQueue.async { [self] in
            let fm = FileManager.default
            try? fm.createDirectory(at: dir, withIntermediateDirectories: true)
            if let encoded = try? JSONEncoder().encode(meta) {
                try? encoded.write(to: dir.appendingPathComponent("meta.json", isDirectory: false), options: .atomic)
                try? fm.setAttributes([.modificationDate: Date()], ofItemAtPath: dir.path)
                self.recordDiskWriteAndSweepIfNeeded(bytes: UInt64(encoded.count), protectedDirectory: dir)
            }
        }
    }

    private func scheduleDiskInitAndMetaWrite(
        session: ProxySession,
        initBytes: Data,
        totalBytesHint: UInt64?
    ) {
        let dir = trackDirectoryUrl(videoId: session.videoId, itag: session.itag)
        let meta = DiskCacheMeta(
            videoId: session.videoId,
            itag: session.itag,
            quality: session.quality.rawValue,
            codec: session.codec,
            bitrateKbps: session.bitrateKbps,
            durationSecs: session.durationSecs,
            isFmp4: session.isFmp4,
            hasInitSegment: session.hasInitSegment,
            segmentCount: session.segments.count,
            segmentDurations: session.segments.map(\.duration),
            totalBytesHint: totalBytesHint,
            userAgent: session.userAgent,
            targetDuration: session.targetDuration,
            mediaSequence: session.mediaSequence,
            hlsVersion: session.hlsVersion
        )
        diskIoQueue.async { [self] in
            let fm = FileManager.default
            try? fm.createDirectory(at: dir, withIntermediateDirectories: true)
            try? initBytes.write(to: dir.appendingPathComponent("init.mp4", isDirectory: false), options: .atomic)
            var written = UInt64(initBytes.count)
            if let encoded = try? JSONEncoder().encode(meta) {
                try? encoded.write(to: dir.appendingPathComponent("meta.json", isDirectory: false), options: .atomic)
                written += UInt64(encoded.count)
            }
            try? fm.setAttributes([.modificationDate: Date()], ofItemAtPath: dir.path)
            self.recordDiskWriteAndSweepIfNeeded(bytes: written, protectedDirectory: dir)
        }
    }

    private func scheduleDiskInitWrite(videoId: String, itag: Int, data: Data) {
        let dir = trackDirectoryUrl(videoId: videoId, itag: itag)
        diskIoQueue.async { [self] in
            let fm = FileManager.default
            try? fm.createDirectory(at: dir, withIntermediateDirectories: true)
            try? data.write(to: dir.appendingPathComponent("init.mp4", isDirectory: false), options: .atomic)
            try? fm.setAttributes([.modificationDate: Date()], ofItemAtPath: dir.path)
            self.recordDiskWriteAndSweepIfNeeded(bytes: UInt64(data.count), protectedDirectory: dir)
        }
    }

    private func scheduleDiskSegmentWrite(videoId: String, itag: Int, index: Int, data: Data) {
        let dir = trackDirectoryUrl(videoId: videoId, itag: itag)
        let target = dir.appendingPathComponent("seg_\(index).bin", isDirectory: false)
        diskIoQueue.async { [self] in
            let fm = FileManager.default
            try? fm.createDirectory(at: dir, withIntermediateDirectories: true)
            try? data.write(to: target, options: .atomic)
            try? fm.setAttributes([.modificationDate: Date()], ofItemAtPath: dir.path)
            self.recordDiskWriteAndSweepIfNeeded(bytes: UInt64(data.count), protectedDirectory: dir)
        }
    }

    private func recordDiskWriteAndSweepIfNeeded(bytes: UInt64, protectedDirectory: URL) {
        bytesWrittenSinceSweep &+= bytes
        guard bytesWrittenSinceSweep >= Self.diskSweepWriteThresholdBytes else {
            return
        }
        bytesWrittenSinceSweep = 0
        sweepDiskCacheOnIoQueue(protectedDirectory: protectedDirectory)
    }

    private func sweepDiskCacheOnIoQueue(protectedDirectory: URL) {
        let fm = FileManager.default
        guard let subdirs = try? fm.contentsOfDirectory(
            at: diskCacheDirectory,
            includingPropertiesForKeys: [.isDirectoryKey, .contentModificationDateKey],
            options: [.skipsHiddenFiles]
        ) else {
            return
        }

        struct DirStat {
            let url: URL
            let modified: Date
            let size: UInt64
        }

        var stats: [DirStat] = []
        var totalSize: UInt64 = 0

        for dir in subdirs {
            let values = try? dir.resourceValues(forKeys: [.isDirectoryKey, .contentModificationDateKey])
            guard values?.isDirectory == true else { continue }
            let dirSize = Self.directorySize(at: dir, fileManager: fm)
            totalSize &+= dirSize
            stats.append(DirStat(
                url: dir,
                modified: values?.contentModificationDate ?? .distantPast,
                size: dirSize
            ))
        }

        guard totalSize > Self.diskCacheLimitBytes else {
            return
        }

        let activeDirNames: Set<String> = sessionLock.withLock {
            Set(sessionsByToken.values.map { "\(Self.sanitizeVideoId($0.videoId))_\($0.itag)" })
        }
        let protectedPath = protectedDirectory.standardizedFileURL.path
        let oldestFirst = stats.sorted { $0.modified < $1.modified }
        for entry in oldestFirst {
            if totalSize <= Self.diskCacheLimitBytes {
                break
            }
            if entry.url.standardizedFileURL.path == protectedPath
                || activeDirNames.contains(entry.url.lastPathComponent) {
                continue
            }
            try? fm.removeItem(at: entry.url)
            totalSize = totalSize > entry.size ? (totalSize - entry.size) : 0
        }
    }

    private static func directorySize(at directory: URL, fileManager: FileManager) -> UInt64 {
        guard let files = try? fileManager.contentsOfDirectory(
            at: directory,
            includingPropertiesForKeys: [.fileSizeKey],
            options: [.skipsHiddenFiles]
        ) else {
            return 0
        }
        var sum: UInt64 = 0
        for file in files {
            if let size = (try? file.resourceValues(forKeys: [.fileSizeKey]).fileSize), size > 0 {
                sum &+= UInt64(size)
            }
        }
        return sum
    }

    private static func sanitizeVideoId(_ videoId: String) -> String {
        let allowed = CharacterSet(charactersIn: "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789_-")
        let cleaned = String(videoId.unicodeScalars.map { allowed.contains($0) ? Character($0) : "_" })
        return cleaned.isEmpty ? "unknown" : cleaned
    }

    // MARK: - Socket & HTTP Wire Helpers

    private static func isSocketAlive(_ fd: Int32) -> Bool {
        var addr = sockaddr_in()
        var len = socklen_t(MemoryLayout<sockaddr_in>.size)
        let nameOk = withUnsafeMutablePointer(to: &addr) { ptr in
            ptr.withMemoryRebound(to: sockaddr.self, capacity: 1) { sockPtr in
                Darwin.getsockname(fd, sockPtr, &len) == 0
            }
        }
        guard nameOk, UInt16(bigEndian: addr.sin_port) > 0 else {
            return false
        }
        var soError: Int32 = 0
        var errLen = socklen_t(MemoryLayout<Int32>.size)
        let optOk = Darwin.getsockopt(fd, SOL_SOCKET, SO_ERROR, &soError, &errLen) == 0
        return optOk && soError == 0
    }

    private struct HttpRequest {
        let method: String
        let path: String
        let rangeHeader: String?
    }

    private enum ProxyRoute {
        case playlist(token: String)
        case initSegment(token: String)
        case mediaSegment(token: String, index: Int, isFmp4Ext: Bool)

        var token: String {
            switch self {
            case .playlist(let t): return t
            case .initSegment(let t): return t
            case .mediaSegment(let t, _, _): return t
            }
        }
    }

    private static func parseRoute(_ rawPath: String) -> ProxyRoute? {
        let cleanPath: String
        if let qIdx = rawPath.firstIndex(of: "?") {
            cleanPath = String(rawPath[..<qIdx])
        } else {
            cleanPath = rawPath
        }

        let parts = cleanPath.split(separator: "/", omittingEmptySubsequences: true)
        guard parts.count >= 3, parts[0] == "t" else {
            return nil
        }
        let token = String(parts[1])
        guard !token.isEmpty else { return nil }

        if parts.count == 3 {
            if parts[2] == "index.m3u8" {
                return .playlist(token: token)
            }
            if parts[2] == "init.mp4" {
                return .initSegment(token: token)
            }
            return nil
        }

        if parts.count == 4 && parts[2] == "seg" {
            let filename = String(parts[3])
            if filename.hasSuffix(".m4s"),
               let idx = Int(filename.dropLast(4)),
               idx >= 0 {
                return .mediaSegment(token: token, index: idx, isFmp4Ext: true)
            }
            if filename.hasSuffix(".ts"),
               let idx = Int(filename.dropLast(3)),
               idx >= 0 {
                return .mediaSegment(token: token, index: idx, isFmp4Ext: false)
            }
        }

        return nil
    }

    private static func readHttpRequest(from fd: Int32) -> HttpRequest? {
        var buffer = Data()
        buffer.reserveCapacity(1024)
        var chunk = [UInt8](repeating: 0, count: 2048)
        let separator = Data([0x0D, 0x0A, 0x0D, 0x0A])

        while buffer.count < maxHeaderRequestBytes {
            let n = Darwin.recv(fd, &chunk, chunk.count, 0)
            if n < 0 {
                if errno == EINTR { continue }
                return nil
            }
            if n == 0 {
                break
            }
            buffer.append(chunk, count: n)
            if buffer.range(of: separator) != nil {
                break
            }
        }

        guard let headerEnd = buffer.range(of: separator) else {
            return nil
        }
        let headerData = buffer[..<headerEnd.lowerBound]
        guard let headerText = String(data: headerData, encoding: .utf8)
            ?? String(data: headerData, encoding: .isoLatin1) else {
            return nil
        }

        let lines = headerText.components(separatedBy: "\r\n")
        guard let requestLine = lines.first else {
            return nil
        }
        let tokens = requestLine.split(separator: " ", omittingEmptySubsequences: true)
        guard tokens.count >= 2 else {
            return nil
        }
        let method = String(tokens[0]).uppercased()
        let path = String(tokens[1])

        var rangeHeader: String?
        for line in lines.dropFirst() {
            guard let colonIdx = line.firstIndex(of: ":") else { continue }
            let name = line[..<colonIdx].trimmingCharacters(in: .whitespaces).lowercased()
            if name == "range" {
                rangeHeader = line[line.index(after: colonIdx)...].trimmingCharacters(in: .whitespaces)
                break
            }
        }

        return HttpRequest(method: method, path: path, rangeHeader: rangeHeader)
    }

    private static func parseByteRange(_ header: String, totalLength: Int) -> (Int, Int)? {
        guard totalLength > 0 else { return nil }
        let trimmed = header.trimmingCharacters(in: .whitespaces)
        guard trimmed.lowercased().hasPrefix("bytes=") else { return nil }
        let specPart = trimmed.dropFirst(6)
        // Take the first range if multiple are listed.
        let firstSpec = specPart.split(separator: ",", maxSplits: 1).first.map(String.init)?
            .trimmingCharacters(in: .whitespaces) ?? ""
        guard let dashIdx = firstSpec.firstIndex(of: "-") else { return nil }

        let startStr = String(firstSpec[..<dashIdx]).trimmingCharacters(in: .whitespaces)
        let endStr = String(firstSpec[firstSpec.index(after: dashIdx)...]).trimmingCharacters(in: .whitespaces)

        if startStr.isEmpty {
            // Suffix range: bytes=-N
            guard let suffix = Int(endStr), suffix > 0 else { return nil }
            let start = max(0, totalLength - suffix)
            return (start, totalLength - 1)
        }

        guard let start = Int(startStr), start >= 0, start < totalLength else {
            return nil
        }

        if endStr.isEmpty {
            return (start, totalLength - 1)
        }

        guard let rawEnd = Int(endStr), rawEnd >= start else {
            return nil
        }
        let clampedEnd = min(rawEnd, totalLength - 1)
        return (start, clampedEnd)
    }

    private static func sendNotFound(fd: Int32, isHead: Bool) {
        sendSimpleResponse(
            fd: fd,
            statusLine: "404 Not Found",
            contentType: "text/plain",
            body: Data(),
            isHead: isHead
        )
    }

    private static func sendSimpleResponse(
        fd: Int32,
        statusLine: String,
        contentType: String,
        body: Data,
        isHead: Bool
    ) {
        let headers =
            "HTTP/1.1 \(statusLine)\r\n" +
            "Content-Type: \(contentType)\r\n" +
            "Content-Length: \(body.count)\r\n" +
            "Connection: close\r\n\r\n"
        _ = sendAll(fd: fd, data: Data(headers.utf8))
        if !isHead && !body.isEmpty {
            _ = sendAll(fd: fd, data: body)
        }
    }

    private static func sendDataResponse(
        fd: Int32,
        data: Data,
        contentType: String,
        rangeHeader: String?,
        isHead: Bool
    ) {
        let total = data.count
        if let rangeHeader {
            guard let (lo, hi) = parseByteRange(rangeHeader, totalLength: total) else {
                let headers =
                    "HTTP/1.1 416 Range Not Satisfiable\r\n" +
                    "Content-Range: bytes */\(total)\r\n" +
                    "Content-Length: 0\r\n" +
                    "Connection: close\r\n\r\n"
                _ = sendAll(fd: fd, data: Data(headers.utf8))
                return
            }
            let sliceLength = hi - lo + 1
            let headers =
                "HTTP/1.1 206 Partial Content\r\n" +
                "Content-Type: \(contentType)\r\n" +
                "Accept-Ranges: bytes\r\n" +
                "Content-Range: bytes \(lo)-\(hi)/\(total)\r\n" +
                "Content-Length: \(sliceLength)\r\n" +
                "Connection: close\r\n\r\n"
            guard sendAll(fd: fd, data: Data(headers.utf8)) else { return }
            if !isHead && sliceLength > 0 {
                let startIndex = data.index(data.startIndex, offsetBy: lo)
                let endIndex = data.index(startIndex, offsetBy: sliceLength)
                _ = sendAll(fd: fd, data: data[startIndex..<endIndex])
            }
            return
        }

        let headers =
            "HTTP/1.1 200 OK\r\n" +
            "Content-Type: \(contentType)\r\n" +
            "Accept-Ranges: bytes\r\n" +
            "Content-Length: \(total)\r\n" +
            "Connection: close\r\n\r\n"
        guard sendAll(fd: fd, data: Data(headers.utf8)) else { return }
        if !isHead && !data.isEmpty {
            _ = sendAll(fd: fd, data: data)
        }
    }

    private static func sendAll(fd: Int32, data: Data) -> Bool {
        if data.isEmpty { return true }
        return data.withUnsafeBytes { rawBuffer -> Bool in
            guard let base = rawBuffer.baseAddress else { return true }
            var sentTotal = 0
            let count = rawBuffer.count
            while sentTotal < count {
                let n = Darwin.send(fd, base.advanced(by: sentTotal), count - sentTotal, 0)
                if n > 0 {
                    sentTotal += n
                } else if n < 0 && errno == EINTR {
                    continue
                } else {
                    return false
                }
            }
            return true
        }
    }
}

// MARK: - Bounded Thread-Safe LRU RAM Cache

private final class RamSegmentCache: @unchecked Sendable {
    private final class Node {
        let key: String
        var data: Data
        weak var prev: Node?
        var next: Node?

        init(key: String, data: Data) {
            self.key = key
            self.data = data
        }
    }

    private let lock = NSLock()
    private let maxBytes: Int
    private var totalBytes = 0
    private var map: [String: Node] = [:]
    private var head: Node?
    private var tail: Node?

    init(maxBytes: Int) {
        self.maxBytes = maxBytes
    }

    func contains(_ key: String) -> Bool {
        lock.withLock { map[key] != nil }
    }

    func get(_ key: String) -> Data? {
        lock.withLock {
            guard let node = map[key] else { return nil }
            moveToHeadLocked(node)
            return node.data
        }
    }

    func set(_ data: Data, forKey key: String) {
        guard data.count <= maxBytes else { return }
        lock.withLock {
            if let existing = map[key] {
                totalBytes -= existing.data.count
                existing.data = data
                totalBytes += data.count
                moveToHeadLocked(existing)
            } else {
                let node = Node(key: key, data: data)
                map[key] = node
                insertAtHeadLocked(node)
                totalBytes += data.count
            }

            while totalBytes > maxBytes, let oldest = tail {
                removeNodeLocked(oldest)
                map.removeValue(forKey: oldest.key)
                totalBytes -= oldest.data.count
            }
        }
    }

    func clear() {
        lock.withLock {
            var current = head
            while let node = current {
                let next = node.next
                node.prev = nil
                node.next = nil
                current = next
            }
            map.removeAll()
            head = nil
            tail = nil
            totalBytes = 0
        }
    }

    private func insertAtHeadLocked(_ node: Node) {
        node.prev = nil
        node.next = head
        head?.prev = node
        head = node
        if tail == nil {
            tail = node
        }
    }

    private func removeNodeLocked(_ node: Node) {
        let prev = node.prev
        let next = node.next
        if let prev {
            prev.next = next
        } else {
            head = next
        }
        if let next {
            next.prev = prev
        } else {
            tail = prev
        }
        node.prev = nil
        node.next = nil
    }

    private func moveToHeadLocked(_ node: Node) {
        guard head !== node else { return }
        removeNodeLocked(node)
        insertAtHeadLocked(node)
    }
}

// MARK: - ISO BMFF ftyp / moov / sidx Parser

private enum Mp4SidxParser {
    struct SegmentEntry: Sendable {
        let startByte: UInt64
        let endByte: UInt64
        let duration: Double
    }

    struct ParsedSidx: Sendable {
        let initBytes: Data
        let segments: [SegmentEntry]
    }

    enum ParseResult: Sendable {
        case parsed(ParsedSidx)
        case incomplete(neededEndOffset: UInt64)
        case failed(String)
    }

    static func parse(_ data: Data) -> ParseResult {
        let bytes = [UInt8](data)
        let total = bytes.count
        var offset = 0

        var ftypBytes: Data?
        var moovBytes: Data?
        var segments: [SegmentEntry]?

        while offset + 8 <= total {
            let rawSize = readUInt32BE(bytes, at: offset)
            let boxType = ascii4(bytes, at: offset + 4)

            let boxSize: UInt64
            let headerSize: Int
            if rawSize == 1 {
                guard offset + 16 <= total else {
                    return .incomplete(neededEndOffset: UInt64(offset + 16))
                }
                boxSize = readUInt64BE(bytes, at: offset + 8)
                headerSize = 16
            } else if rawSize == 0 {
                boxSize = UInt64(total - offset)
                headerSize = 8
            } else {
                boxSize = UInt64(rawSize)
                headerSize = 8
            }

            guard boxSize >= UInt64(headerSize) else {
                return .failed("Invalid MP4 box size \(boxSize) for \(boxType)")
            }

            let (boxEnd, boxEndOverflow) = UInt64(offset).addingReportingOverflow(boxSize)
            guard !boxEndOverflow else {
                return .failed("MP4 box size overflow for \(boxType)")
            }
            if boxEnd > UInt64(total) {
                if boxType == "ftyp" || boxType == "moov" || boxType == "sidx" {
                    return .incomplete(neededEndOffset: boxEnd - 1)
                }
                // Non-header box (e.g., mdat) extending beyond header range.
                break
            }

            let boxEndInt = Int(boxEnd)
            switch boxType {
            case "ftyp":
                ftypBytes = Data(bytes[offset..<boxEndInt])
            case "moov":
                moovBytes = Data(bytes[offset..<boxEndInt])
            case "sidx":
                switch parseSidxBox(bytes, boxStart: offset, headerSize: headerSize, boxEnd: boxEndInt) {
                case .success(let parsedSegments):
                    segments = parsedSegments
                case .failure(let err):
                    return .failed(err.message)
                }
            default:
                break
            }

            offset = boxEndInt
            if ftypBytes != nil && moovBytes != nil && segments != nil {
                break
            }
        }

        guard let ftypBytes, let moovBytes else {
            return .incomplete(neededEndOffset: UInt64(max(total, 16383)))
        }
        guard let segments, !segments.isEmpty else {
            return .incomplete(neededEndOffset: UInt64(max(total, 16383)))
        }

        var initBytes = Data()
        initBytes.reserveCapacity(ftypBytes.count + moovBytes.count)
        initBytes.append(ftypBytes)
        initBytes.append(moovBytes)

        return .parsed(ParsedSidx(initBytes: initBytes, segments: segments))
    }

    private struct SidxError: Error {
        let message: String
    }

    private static func parseSidxBox(
        _ bytes: [UInt8],
        boxStart: Int,
        headerSize: Int,
        boxEnd: Int
    ) -> Result<[SegmentEntry], SidxError> {
        var p = boxStart + headerSize
        // FullBox header (4) + reference_ID (4) + timescale (4) = 12 bytes
        guard p + 12 <= boxEnd else {
            return .failure(SidxError(message: "Truncated sidx header"))
        }

        let version = bytes[p]
        p += 4 // version + flags
        p += 4 // reference_ID
        let timescale = readUInt32BE(bytes, at: p)
        p += 4

        guard timescale > 0 else {
            return .failure(SidxError(message: "sidx timescale is zero"))
        }

        let firstOffset: UInt64
        if version == 0 {
            guard p + 8 <= boxEnd else {
                return .failure(SidxError(message: "Truncated sidx v0 timing fields"))
            }
            p += 4 // earliest_presentation_time
            firstOffset = UInt64(readUInt32BE(bytes, at: p))
            p += 4
        } else if version == 1 {
            guard p + 16 <= boxEnd else {
                return .failure(SidxError(message: "Truncated sidx v1 timing fields"))
            }
            p += 8 // earliest_presentation_time
            firstOffset = readUInt64BE(bytes, at: p)
            p += 8
        } else {
            return .failure(SidxError(message: "Unsupported sidx version \(version)"))
        }

        guard p + 4 <= boxEnd else {
            return .failure(SidxError(message: "Truncated sidx reference_count"))
        }
        p += 2 // reserved
        let referenceCount = Int(readUInt16BE(bytes, at: p))
        p += 2

        guard referenceCount > 0 else {
            return .failure(SidxError(message: "sidx reference_count is zero"))
        }
        guard p + referenceCount * 12 <= boxEnd else {
            return .failure(SidxError(message: "Truncated sidx reference entries"))
        }

        let (initialCursor, cursorInitOverflow) = UInt64(boxEnd).addingReportingOverflow(firstOffset)
        guard !cursorInitOverflow else {
            return .failure(SidxError(message: "sidx first_offset overflow"))
        }
        var cursor = initialCursor
        var entries: [SegmentEntry] = []
        entries.reserveCapacity(referenceCount)

        for _ in 0..<referenceCount {
            let word0 = readUInt32BE(bytes, at: p)
            let subsegmentDuration = readUInt32BE(bytes, at: p + 4)
            p += 12 // word0 (4) + subsegment_duration (4) + SAP info (4)

            guard (word0 & 0x8000_0000) == 0 else {
                return .failure(SidxError(message: "Hierarchical sidx references are not supported"))
            }

            let referencedSize = UInt64(word0 & 0x7FFF_FFFF)
            guard referencedSize > 0 else {
                return .failure(SidxError(message: "sidx entry has zero referenced_size"))
            }
            let startByte = cursor
            let (endByte, endOverflow) = startByte.addingReportingOverflow(referencedSize - 1)
            guard !endOverflow else {
                return .failure(SidxError(message: "sidx segment end byte overflow"))
            }
            let (nextCursor, nextCursorOverflow) = cursor.addingReportingOverflow(referencedSize)
            guard !nextCursorOverflow else {
                return .failure(SidxError(message: "sidx cursor overflow"))
            }
            cursor = nextCursor

            let duration = Double(subsegmentDuration) / Double(timescale)
            entries.append(SegmentEntry(startByte: startByte, endByte: endByte, duration: duration))
        }

        return .success(entries)
    }

    private static func readUInt16BE(_ bytes: [UInt8], at offset: Int) -> UInt16 {
        (UInt16(bytes[offset]) << 8) | UInt16(bytes[offset + 1])
    }

    private static func readUInt32BE(_ bytes: [UInt8], at offset: Int) -> UInt32 {
        (UInt32(bytes[offset]) << 24)
            | (UInt32(bytes[offset + 1]) << 16)
            | (UInt32(bytes[offset + 2]) << 8)
            | UInt32(bytes[offset + 3])
    }

    private static func readUInt64BE(_ bytes: [UInt8], at offset: Int) -> UInt64 {
        let hi = UInt64(readUInt32BE(bytes, at: offset))
        let lo = UInt64(readUInt32BE(bytes, at: offset + 4))
        return (hi << 32) | lo
    }

    private static func ascii4(_ bytes: [UInt8], at offset: Int) -> String {
        String(bytes: bytes[offset..<(offset + 4)], encoding: .ascii) ?? "????"
    }
}

// MARK: - HLS Playlist Parser

private enum HlsPlaylistParser {
    struct MediaSegment: Sendable {
        let url: URL
        let duration: Double
    }

    struct ParsedMediaPlaylist: Sendable {
        let segments: [MediaSegment]
        let targetDuration: Int
        let mediaSequence: Int
        let version: Int?
        let initMapUrl: URL?
    }

    static func isMasterPlaylist(_ text: String) -> Bool {
        text.contains("#EXT-X-STREAM-INF:") || text.contains("#EXT-X-MEDIA:")
    }

    static func selectVariantUrl(
        from masterText: String,
        baseUrl: URL,
        quality: AudioQuality
    ) -> URL? {
        let lines = masterText
            .replacingOccurrences(of: "\r\n", with: "\n")
            .components(separatedBy: "\n")

        // Prefer dedicated TYPE=AUDIO renditions with URI="..." when present.
        struct AudioRendition {
            let url: URL
            let isDefault: Bool
            let itag: Int?
        }
        var audioRenditions: [AudioRendition] = []
        for rawLine in lines {
            let line = rawLine.trimmingCharacters(in: .whitespaces)
            guard line.hasPrefix("#EXT-X-MEDIA:") else { continue }
            let attrs = parseAttributeList(String(line.dropFirst("#EXT-X-MEDIA:".count)))
            guard attrs["TYPE"]?.uppercased() == "AUDIO",
                  let rawUri = attrs["URI"], !rawUri.isEmpty,
                  let resolved = resolveUrl(rawUri, relativeTo: baseUrl) else {
                continue
            }
            let isDefault = attrs["DEFAULT"]?.uppercased() == "YES"
            let itag = extractItag(from: resolved.absoluteString)
                ?? attrs["GROUP-ID"].flatMap { Int($0.prefix(while: \.isNumber)) }
            audioRenditions.append(AudioRendition(url: resolved, isDefault: isDefault, itag: itag))
        }

        if !audioRenditions.isEmpty {
            let sorted = audioRenditions.sorted { lhs, rhs in
                if lhs.isDefault != rhs.isDefault {
                    return lhs.isDefault
                }
                let lItag = lhs.itag ?? 0
                let rItag = rhs.itag ?? 0
                if quality == .standard && lItag != rItag {
                    if lItag == 233 { return true }
                    if rItag == 233 { return false }
                }
                return lItag > rItag
            }
            if let bestAudio = sorted.first {
                return bestAudio.url
            }
        }

        // Fall back to highest-bandwidth #EXT-X-STREAM-INF variant.
        var bestVariant: (bandwidth: Int, url: URL)?
        var pendingBandwidth: Int?

        for rawLine in lines {
            let line = rawLine.trimmingCharacters(in: .whitespaces)
            if line.isEmpty { continue }

            if line.hasPrefix("#EXT-X-STREAM-INF:") {
                let attrs = parseAttributeList(String(line.dropFirst("#EXT-X-STREAM-INF:".count)))
                let bw = attrs["BANDWIDTH"].flatMap(Int.init)
                    ?? attrs["AVERAGE-BANDWIDTH"].flatMap(Int.init)
                    ?? 0
                pendingBandwidth = bw
                continue
            }

            if line.hasPrefix("#") {
                continue
            }

            if let bw = pendingBandwidth {
                pendingBandwidth = nil
                if let resolved = resolveUrl(line, relativeTo: baseUrl) {
                    if bestVariant == nil || bw > bestVariant!.bandwidth {
                        bestVariant = (bw, resolved)
                    }
                }
            }
        }

        return bestVariant?.url
    }

    static func parseMediaPlaylist(_ text: String, baseUrl: URL) throws -> ParsedMediaPlaylist {
        let lines = text
            .replacingOccurrences(of: "\r\n", with: "\n")
            .components(separatedBy: "\n")

        var version: Int?
        var targetDuration: Int?
        var mediaSequence = 0
        var initMapUrl: URL?
        var segments: [MediaSegment] = []
        var pendingDuration: Double?

        for rawLine in lines {
            let line = rawLine.trimmingCharacters(in: .whitespaces)
            if line.isEmpty { continue }

            if line.hasPrefix("#EXT-X-VERSION:") {
                version = Int(line.dropFirst("#EXT-X-VERSION:".count).trimmingCharacters(in: .whitespaces))
            } else if line.hasPrefix("#EXT-X-TARGETDURATION:") {
                targetDuration = Int(line.dropFirst("#EXT-X-TARGETDURATION:".count).trimmingCharacters(in: .whitespaces))
            } else if line.hasPrefix("#EXT-X-MEDIA-SEQUENCE:") {
                mediaSequence = Int(line.dropFirst("#EXT-X-MEDIA-SEQUENCE:".count).trimmingCharacters(in: .whitespaces)) ?? 0
            } else if line.hasPrefix("#EXT-X-MAP:") {
                let attrs = parseAttributeList(String(line.dropFirst("#EXT-X-MAP:".count)))
                if let rawUri = attrs["URI"], !rawUri.isEmpty {
                    initMapUrl = resolveUrl(rawUri, relativeTo: baseUrl)
                }
            } else if line.hasPrefix("#EXTINF:") {
                let body = line.dropFirst("#EXTINF:".count)
                let durStr = body.split(separator: ",", maxSplits: 1).first.map(String.init)?
                    .trimmingCharacters(in: .whitespaces) ?? ""
                pendingDuration = Double(durStr) ?? 5.0
            } else if line.hasPrefix("#") {
                continue
            } else if let dur = pendingDuration {
                pendingDuration = nil
                if let resolved = resolveUrl(line, relativeTo: baseUrl) {
                    segments.append(MediaSegment(url: resolved, duration: dur))
                }
            }
        }

        guard !segments.isEmpty else {
            throw LocalHlsProxyError.playlistParseFailed("HLS media playlist contained no segments")
        }

        let maxSegDur = segments.map(\.duration).max() ?? 10.0
        let resolvedTarget = max(1, targetDuration ?? Int(ceil(maxSegDur)))

        return ParsedMediaPlaylist(
            segments: segments,
            targetDuration: resolvedTarget,
            mediaSequence: mediaSequence,
            version: version,
            initMapUrl: initMapUrl
        )
    }

    static func extractItag(from urlString: String) -> Int? {
        let patterns = [#"/itag/(\d+)"#, #"[?&]itag=(\d+)"#]
        for pattern in patterns {
            if let regex = try? NSRegularExpression(pattern: pattern) {
                let range = NSRange(urlString.startIndex..<urlString.endIndex, in: urlString)
                if let match = regex.firstMatch(in: urlString, range: range),
                   let capRange = Range(match.range(at: 1), in: urlString),
                   let value = Int(urlString[capRange]) {
                    return value
                }
            }
        }
        return nil
    }

    private static func resolveUrl(_ rawUri: String, relativeTo baseUrl: URL) -> URL? {
        if let absolute = URL(string: rawUri), absolute.scheme != nil {
            return absolute
        }
        return URL(string: rawUri, relativeTo: baseUrl)?.absoluteURL
    }

    private static func parseAttributeList(_ input: String) -> [String: String] {
        var result: [String: String] = [:]
        var idx = input.startIndex

        while idx < input.endIndex {
            while idx < input.endIndex && (input[idx] == " " || input[idx] == ",") {
                idx = input.index(after: idx)
            }
            guard idx < input.endIndex else { break }

            let keyStart = idx
            while idx < input.endIndex && input[idx] != "=" && input[idx] != "," {
                idx = input.index(after: idx)
            }
            let key = String(input[keyStart..<idx]).trimmingCharacters(in: .whitespaces).uppercased()
            guard idx < input.endIndex && input[idx] == "=" else {
                continue
            }
            idx = input.index(after: idx) // skip '='

            let value: String
            if idx < input.endIndex && input[idx] == "\"" {
                idx = input.index(after: idx)
                let valStart = idx
                while idx < input.endIndex && input[idx] != "\"" {
                    idx = input.index(after: idx)
                }
                value = String(input[valStart..<idx])
                if idx < input.endIndex && input[idx] == "\"" {
                    idx = input.index(after: idx)
                }
            } else {
                let valStart = idx
                while idx < input.endIndex && input[idx] != "," {
                    idx = input.index(after: idx)
                }
                value = String(input[valStart..<idx]).trimmingCharacters(in: .whitespaces)
            }

            if !key.isEmpty {
                result[key] = value
            }
        }

        return result
    }
}
