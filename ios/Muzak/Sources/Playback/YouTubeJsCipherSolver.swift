import Foundation
import JavaScriptCore

struct DecipheredPremiumStream: Sendable {
    let videoId: String
    let quality: AudioQuality
    let itag: Int
    let url: String
    let codec: String
    let bitrateKbps: Int?
    let durationSecs: Double?
    let contentLength: UInt64?
    let initRange: (UInt64, UInt64)?
    let indexRange: (UInt64, UInt64)?
    let userAgent: String
    let resolvedAt: Date
}

enum YouTubeJsCipherError: LocalizedError, Sendable {
    case solverScriptsMissing
    case solverNotReady
    case jsContextFailed(String)
    case playerDiscoveryFailed(String)
    case decipherFailed(String)

    var errorDescription: String? {
        switch self {
        case .solverScriptsMissing:
            return "Bundled YouTube solver scripts are missing"
        case .solverNotReady:
            return "YouTube JS cipher solver is not ready yet"
        case .jsContextFailed(let message):
            return "JavaScriptCore solver error: \(message)"
        case .playerDiscoveryFailed(let message):
            return "Failed to discover YouTube player script: \(message)"
        case .decipherFailed(let message):
            return "Failed to decipher YouTube stream URL: \(message)"
        }
    }
}

final class YouTubeJsCipherSolver: @unchecked Sendable {
    static let shared = YouTubeJsCipherSolver()

    private struct StreamCacheKey: Hashable, Sendable {
        let videoId: String
        let quality: AudioQuality
    }

    private struct InFlightEntry {
        let id: UUID
        let task: Task<DecipheredPremiumStream, Error>
    }

    private static let safariUserAgent =
        "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.3 Safari/605.1.15"
    private static let streamCacheTTL: TimeInterval = 20 * 60
    private static let maxCachedStreams = 192
    private static let rfc3986Unreserved = CharacterSet(
        charactersIn: "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-._~"
    )

    private let jsQueue = DispatchQueue(label: "open.muzak.ejs-solver", qos: .userInitiated)
    private let stateLock = NSLock()
    private let cacheLock = NSLock()
    private let urlSession: URLSession
    private let cacheDirectory: URL

    // Accessed exclusively on `jsQueue`.
    private var jsVM: JSVirtualMachine?
    private var jsContext: JSContext?
    private var lastJsException: String?

    // Protected by `stateLock`.
    private var preprocessedPlayer: String?
    private var currentPlayerHash: String?
    private var currentSignatureTimestamp: UInt64?
    private var warmupTask: Task<Void, Error>?
    private var backgroundRefreshTask: Task<Void, Never>?
    private var backgroundRefreshId: UUID?
    private var readyCallbacks: [@Sendable () -> Void] = []

    // Protected by `cacheLock`.
    private var cacheGeneration: UInt64 = 0
    private var streamCache: [StreamCacheKey: DecipheredPremiumStream] = [:]
    private var streamCacheOrder: [StreamCacheKey] = []
    private var inFlightResolutions: [StreamCacheKey: InFlightEntry] = [:]
    private var nonPremiumFallbackKeys: Set<StreamCacheKey> = []

    private init() {
        let config = URLSessionConfiguration.ephemeral
        config.urlCache = nil
        config.requestCachePolicy = .reloadIgnoringLocalCacheData
        config.timeoutIntervalForRequest = 15
        config.timeoutIntervalForResource = 30
        config.waitsForConnectivity = false
        self.urlSession = URLSession(configuration: config)

        let cachesDir = FileManager.default.urls(for: .cachesDirectory, in: .userDomainMask).first
            ?? FileManager.default.temporaryDirectory
        self.cacheDirectory = cachesDir.appendingPathComponent("MuzakEjs", isDirectory: true)
    }

    var isReady: Bool {
        stateLock.withLock { preprocessedPlayer != nil }
    }

    func warmUpInBackground(onReady: (@Sendable () -> Void)? = nil) {
        let immediateCallback = startOrAttachWarmup(onReady: onReady)
        if let immediateCallback {
            immediateCallback()
        }
    }

    func ensureWarmedUp() async throws {
        if let task = currentOrNewWarmupTask() {
            try await task.value
        }
    }

    func cachedStream(videoId: String, quality: AudioQuality) -> DecipheredPremiumStream? {
        let key = StreamCacheKey(videoId: videoId, quality: quality)
        return cacheLock.withLock {
            guard let entry = streamCache[key] else {
                return nil
            }
            if Date().timeIntervalSince(entry.resolvedAt) >= Self.streamCacheTTL {
                streamCache.removeValue(forKey: key)
                streamCacheOrder.removeAll { $0 == key }
                return nil
            }
            touchStreamCacheKeyLocked(key)
            return entry
        }
    }

    func decipher(baseUrl: String, cipherS: String?, cipherSp: String?) async throws -> String {
        guard let preprocessed = readPreprocessedPlayer() else {
            throw YouTubeJsCipherError.solverNotReady
        }

        let nChallenge = Self.extractQueryParameter(named: "n", from: baseUrl)
        let sChallenge: String? = {
            guard let s = cipherS, !s.isEmpty else { return nil }
            return s
        }()

        var requests: [[String: Any]] = []
        var requestKinds: [(kind: String, challenge: String)] = []

        if let nChallenge, !nChallenge.isEmpty {
            requests.append([
                "type": "n",
                "challenges": [nChallenge],
            ])
            requestKinds.append((kind: "n", challenge: nChallenge))
        }

        if let sChallenge {
            requests.append([
                "type": "sig",
                "challenges": [sChallenge],
            ])
            requestKinds.append((kind: "sig", challenge: sChallenge))
        }

        if requests.isEmpty {
            return baseUrl
        }

        let payload: [String: Any] = [
            "type": "preprocessed",
            "preprocessed_player": preprocessed,
            "requests": requests,
        ]
        guard let inputData = try? JSONSerialization.data(withJSONObject: payload),
              let inputJson = String(data: inputData, encoding: .utf8) else {
            throw YouTubeJsCipherError.decipherFailed("Failed to encode solver request")
        }

        let outputJson = try await runJscJson(inputJson)
        guard let outputData = outputJson.data(using: .utf8),
              let root = try? JSONSerialization.jsonObject(with: outputData) as? [String: Any] else {
            throw YouTubeJsCipherError.decipherFailed("Invalid JSON returned by solver")
        }

        let rootType = root["type"] as? String
        guard rootType == "result" else {
            let errMsg = (root["error"] as? String) ?? "Solver returned \(rootType ?? "unknown")"
            throw YouTubeJsCipherError.decipherFailed(errMsg)
        }

        guard let responses = root["responses"] as? [[String: Any]],
              responses.count == requestKinds.count else {
            throw YouTubeJsCipherError.decipherFailed("Unexpected solver response count")
        }

        var solvedN: String?
        var solvedSig: String?

        for (index, meta) in requestKinds.enumerated() {
            let resp = responses[index]
            let respType = resp["type"] as? String
            guard respType == "result" else {
                let errMsg = (resp["error"] as? String) ?? "Challenge \(meta.kind) failed"
                throw YouTubeJsCipherError.decipherFailed(errMsg)
            }
            guard let dataMap = resp["data"] as? [String: Any],
                  let solved = dataMap[meta.challenge] as? String,
                  !solved.isEmpty else {
                throw YouTubeJsCipherError.decipherFailed("Missing solved value for \(meta.kind)")
            }
            if meta.kind == "n" {
                solvedN = solved
            } else if meta.kind == "sig" {
                solvedSig = solved
            }
        }

        var updatedUrl = baseUrl
        if let solvedN {
            updatedUrl = Self.replacingOrAppendingQueryParam(
                in: updatedUrl,
                name: "n",
                value: solvedN,
                appendIfMissing: false
            )
        }
        if let solvedSig {
            let spName = (cipherSp?.isEmpty == false) ? cipherSp! : "sig"
            updatedUrl = Self.replacingOrAppendingQueryParam(
                in: updatedUrl,
                name: spName,
                value: solvedSig,
                appendIfMissing: true
            )
        }

        return updatedUrl
    }

    func resolvePremiumStream(
        videoId: String,
        quality: AudioQuality,
        bypassCache: Bool = false,
        usePrewarmQueue: Bool = false
    ) async throws -> DecipheredPremiumStream {
        guard isReady else {
            throw YouTubeJsCipherError.solverNotReady
        }

        let key = StreamCacheKey(videoId: videoId, quality: quality)

        if !bypassCache {
            if let cached = cachedStream(videoId: videoId, quality: quality) {
                return cached
            }
            let coalescedTask = getOrCreateInFlightTask(for: key) { entryId, generation in
                Task<DecipheredPremiumStream, Error> { [self] in
                    defer {
                        self.clearInFlightTask(for: key, id: entryId)
                    }
                    return try await self.fetchAndDecipherPremiumStream(
                        videoId: videoId,
                        quality: quality,
                        usePrewarmQueue: usePrewarmQueue,
                        cacheKey: key,
                        expectedGeneration: generation
                    )
                }
            }
            return try await coalescedTask.value
        }

        let gen = currentCacheGeneration()
        return try await fetchAndDecipherPremiumStream(
            videoId: videoId,
            quality: quality,
            usePrewarmQueue: usePrewarmQueue,
            cacheKey: key,
            expectedGeneration: gen
        )
    }

    private func fetchAndDecipherPremiumStream(
        videoId: String,
        quality: AudioQuality,
        usePrewarmQueue: Bool,
        cacheKey: StreamCacheKey,
        expectedGeneration: UInt64
    ) async throws -> DecipheredPremiumStream {
        try Task.checkCancellation()
        let sts = readSignatureTimestamp()
        let fmt = try await MuzakCoreBridge.shared.ytmPremiumFormat(
            videoId: videoId,
            quality: quality,
            signatureTimestamp: sts,
            usePrewarmQueue: usePrewarmQueue
        )
        try Task.checkCancellation()
        let decipheredUrl = try await decipher(
            baseUrl: fmt.url,
            cipherS: fmt.cipherS,
            cipherSp: fmt.cipherSp
        )
        let stream = DecipheredPremiumStream(
            videoId: fmt.videoId.isEmpty ? videoId : fmt.videoId,
            quality: quality,
            itag: fmt.itag,
            url: decipheredUrl,
            codec: fmt.codec,
            bitrateKbps: fmt.bitrateKbps,
            durationSecs: fmt.durationSecs,
            contentLength: fmt.contentLength,
            initRange: fmt.initRangeTuple,
            indexRange: fmt.indexRangeTuple,
            userAgent: fmt.userAgent,
            resolvedAt: Date()
        )
        storeCachedStream(stream, for: cacheKey, expectedGeneration: expectedGeneration)
        return stream
    }

    func hasKnownNonPremiumFallback(videoId: String, quality: AudioQuality) -> Bool {
        let key = StreamCacheKey(videoId: videoId, quality: quality)
        return cacheLock.withLock {
            if let entry = streamCache[key],
               Date().timeIntervalSince(entry.resolvedAt) < Self.streamCacheTTL,
               entry.itag != 141 {
                return true
            }
            return nonPremiumFallbackKeys.contains(key)
        }
    }

    func markNonPremiumFallback(videoId: String, quality: AudioQuality) {
        let key = StreamCacheKey(videoId: videoId, quality: quality)
        cacheLock.withLock {
            if nonPremiumFallbackKeys.count >= 512 {
                nonPremiumFallbackKeys.removeAll(keepingCapacity: true)
            }
            nonPremiumFallbackKeys.insert(key)
        }
    }

    func clearCache() {
        let tasksToCancel: [Task<DecipheredPremiumStream, Error>] = cacheLock.withLock {
            cacheGeneration &+= 1
            let tasks = Array(inFlightResolutions.values.map(\.task))
            streamCache.removeAll()
            streamCacheOrder.removeAll()
            inFlightResolutions.removeAll()
            nonPremiumFallbackKeys.removeAll()
            return tasks
        }
        for task in tasksToCancel {
            task.cancel()
        }
    }

    // MARK: - Warmup Lifecycle

    private func startOrAttachWarmup(onReady: (@Sendable () -> Void)?) -> (@Sendable () -> Void)? {
        stateLock.withLock {
            if preprocessedPlayer != nil {
                return onReady
            }
            if let onReady {
                readyCallbacks.append(onReady)
            }
            if warmupTask == nil {
                warmupTask = makeWarmupTaskLocked()
            }
            return nil
        }
    }

    private func currentOrNewWarmupTask() -> Task<Void, Error>? {
        stateLock.withLock {
            if preprocessedPlayer != nil {
                return nil
            }
            if let existing = warmupTask {
                return existing
            }
            let created = makeWarmupTaskLocked()
            warmupTask = created
            return created
        }
    }

    private func makeWarmupTaskLocked() -> Task<Void, Error> {
        Task.detached(priority: .userInitiated) { [self] in
            do {
                let result = try await self.performWarmUp()
                let callbacks = self.completeWarmupSuccess(
                    preprocessed: result.preprocessed,
                    hash: result.hash,
                    signatureTimestamp: result.signatureTimestamp
                )
                for cb in callbacks {
                    cb()
                }
                if result.didBootFromDisk {
                    self.scheduleBackgroundPlayerRefresh()
                }
            } catch {
                self.completeWarmupFailure()
                throw error
            }
        }
    }

    private func completeWarmupSuccess(
        preprocessed: String,
        hash: String,
        signatureTimestamp: UInt64?
    ) -> [@Sendable () -> Void] {
        stateLock.withLock {
            preprocessedPlayer = preprocessed
            currentPlayerHash = hash
            currentSignatureTimestamp = signatureTimestamp
            warmupTask = nil
            let callbacks = readyCallbacks
            readyCallbacks.removeAll()
            return callbacks
        }
    }

    private func completeWarmupFailure() {
        stateLock.withLock {
            warmupTask = nil
            readyCallbacks.removeAll()
        }
    }

    private func readPreprocessedPlayer() -> String? {
        stateLock.withLock { preprocessedPlayer }
    }

    private func readSignatureTimestamp() -> UInt64? {
        stateLock.withLock { currentSignatureTimestamp }
    }

    private func readCurrentPlayerMetadata() -> (hash: String?, signatureTimestamp: UInt64?) {
        stateLock.withLock { (currentPlayerHash, currentSignatureTimestamp) }
    }

    private func updatePreprocessedPlayerIfChanged(
        preprocessed: String,
        hash: String,
        signatureTimestamp: UInt64?
    ) -> Bool {
        stateLock.withLock {
            let oldHash = currentPlayerHash
            let oldSts = currentSignatureTimestamp
            preprocessedPlayer = preprocessed
            currentPlayerHash = hash
            currentSignatureTimestamp = signatureTimestamp
            return (oldHash != hash) || (oldSts != signatureTimestamp)
        }
    }

    private func clearBackgroundRefreshTask(id: UUID) {
        stateLock.withLock {
            if backgroundRefreshId == id {
                backgroundRefreshTask = nil
                backgroundRefreshId = nil
            }
        }
    }

    private func scheduleBackgroundPlayerRefresh() {
        let refreshId = UUID()
        stateLock.withLock {
            if backgroundRefreshTask != nil {
                return
            }
            backgroundRefreshId = refreshId
            backgroundRefreshTask = Task.detached(priority: .utility) { [self] in
                defer {
                    self.clearBackgroundRefreshTask(id: refreshId)
                }
                await self.performBackgroundPlayerRefresh()
            }
        }
    }

    private func performBackgroundPlayerRefresh() async {
        do {
            let discovered = try await discoverCurrentPlayer()
            let (currentHash, currentSts) = readCurrentPlayerMetadata()
            if discovered.hash == currentHash && currentSts != nil {
                return
            }

            let newPreprocessed: String
            let newSts: UInt64?

            let cachedUrl = preprocessedFileUrl(forHash: discovered.hash)
            if let cachedContent = try? String(contentsOf: cachedUrl, encoding: .utf8),
               !cachedContent.isEmpty,
               let cachedSts = loadStsFromDisk(forHash: discovered.hash) {
                newPreprocessed = cachedContent
                newSts = cachedSts
            } else {
                let rawPlayerJs = try await downloadText(from: discovered.fullUrl)
                let signatureTimestamp = Self.extractSignatureTimestamp(from: rawPlayerJs)
                try await ensureJsContextInitialized()
                let preprocessed = try await preprocessPlayer(rawJs: rawPlayerJs)
                savePreprocessedToDisk(
                    preprocessed,
                    hash: discovered.hash,
                    signatureTimestamp: signatureTimestamp
                )
                newPreprocessed = preprocessed
                newSts = signatureTimestamp
            }

            let didChange = updatePreprocessedPlayerIfChanged(
                preprocessed: newPreprocessed,
                hash: discovered.hash,
                signatureTimestamp: newSts
            )
            if didChange {
                clearCache()
            }
        } catch {
            // Silently ignore refresh failures and keep the working disk-cached player ready.
        }
    }

    private func performWarmUp() async throws -> (
        preprocessed: String,
        hash: String,
        signatureTimestamp: UInt64?,
        didBootFromDisk: Bool
    ) {
        // Initialize JSContext in parallel with loading the disk-cached player.
        async let jsReady: Void = ensureJsContextInitialized()

        if let (diskPreprocessed, diskHash, diskSts) = loadNewestDiskPreprocessed() {
            try await jsReady
            return (diskPreprocessed, diskHash, diskSts, true)
        }

        do {
            let discovered = try await discoverCurrentPlayer()
            let cachedUrl = preprocessedFileUrl(forHash: discovered.hash)

            if let cachedContent = try? String(contentsOf: cachedUrl, encoding: .utf8),
               !cachedContent.isEmpty,
               let cachedSts = loadStsFromDisk(forHash: discovered.hash) {
                try await jsReady
                return (cachedContent, discovered.hash, cachedSts, false)
            }

            let rawPlayerJs = try await downloadText(from: discovered.fullUrl)
            let signatureTimestamp = Self.extractSignatureTimestamp(from: rawPlayerJs)
            try await jsReady

            let preprocessed = try await preprocessPlayer(rawJs: rawPlayerJs)
            savePreprocessedToDisk(
                preprocessed,
                hash: discovered.hash,
                signatureTimestamp: signatureTimestamp
            )
            return (preprocessed, discovered.hash, signatureTimestamp, false)
        } catch {
            if let cipherError = error as? YouTubeJsCipherError {
                throw cipherError
            }
            throw YouTubeJsCipherError.playerDiscoveryFailed(error.localizedDescription)
        }
    }

    // MARK: - Player Discovery & Preprocessing

    private struct DiscoveredPlayer {
        let hash: String
        let jsUrl: String
        let fullUrl: URL
    }

    private func discoverCurrentPlayer() async throws -> DiscoveredPlayer {
        guard let pageUrl = URL(string: "https://music.youtube.com/") else {
            throw YouTubeJsCipherError.playerDiscoveryFailed("Invalid YouTube Music URL")
        }
        let html = try await downloadText(from: pageUrl)

        let pattern = #"\\?/s\\?/player\\?/([A-Za-z0-9_-]+)\\?/[^"'\s<>]*?base\.js"#
        guard let regex = try? NSRegularExpression(pattern: pattern) else {
            throw YouTubeJsCipherError.playerDiscoveryFailed("Invalid player discovery regex")
        }
        let fullRange = NSRange(html.startIndex..<html.endIndex, in: html)
        guard let match = regex.firstMatch(in: html, range: fullRange),
              let fullMatchRange = Range(match.range, in: html),
              let hashRange = Range(match.range(at: 1), in: html) else {
            throw YouTubeJsCipherError.playerDiscoveryFailed("Could not locate base.js player URL")
        }

        let rawPath = String(html[fullMatchRange]).replacingOccurrences(of: #"\/"#, with: "/")
        let normalizedPath = rawPath.hasPrefix("/") ? rawPath : "/\(rawPath)"
        let rawHash = String(html[hashRange])
        let sanitizedHash = Self.sanitizeFilenameComponent(rawHash)

        guard !sanitizedHash.isEmpty,
              let fullUrl = URL(string: "https://music.youtube.com\(normalizedPath)") else {
            throw YouTubeJsCipherError.playerDiscoveryFailed("Malformed player URL: \(normalizedPath)")
        }

        return DiscoveredPlayer(hash: sanitizedHash, jsUrl: normalizedPath, fullUrl: fullUrl)
    }

    private func downloadText(from url: URL) async throws -> String {
        var request = URLRequest(url: url)
        request.httpMethod = "GET"
        request.setValue(Self.safariUserAgent, forHTTPHeaderField: "User-Agent")
        request.setValue("en-US,en;q=0.9", forHTTPHeaderField: "Accept-Language")

        let (data, response) = try await urlSession.data(for: request)
        guard let http = response as? HTTPURLResponse,
              (200...299).contains(http.statusCode) else {
            let code = (response as? HTTPURLResponse)?.statusCode ?? -1
            throw YouTubeJsCipherError.playerDiscoveryFailed("HTTP \(code) fetching \(url.path)")
        }
        guard let text = String(data: data, encoding: .utf8), !text.isEmpty else {
            throw YouTubeJsCipherError.playerDiscoveryFailed("Empty or non-UTF8 response from \(url.path)")
        }
        return text
    }

    private func preprocessPlayer(rawJs: String) async throws -> String {
        let payload: [String: Any] = [
            "type": "player",
            "player": rawJs,
            "requests": [],
            "output_preprocessed": true,
        ]
        guard let inputData = try? JSONSerialization.data(withJSONObject: payload),
              let inputJson = String(data: inputData, encoding: .utf8) else {
            throw YouTubeJsCipherError.jsContextFailed("Failed to serialize preprocess request")
        }

        let outputJson = try await runJscJson(inputJson)
        guard let outputData = outputJson.data(using: .utf8),
              let root = try? JSONSerialization.jsonObject(with: outputData) as? [String: Any] else {
            throw YouTubeJsCipherError.jsContextFailed("Malformed JSON from player preprocessing")
        }

        guard (root["type"] as? String) == "result" else {
            let errMsg = (root["error"] as? String) ?? "Preprocessing returned error"
            throw YouTubeJsCipherError.jsContextFailed(errMsg)
        }
        guard let preprocessed = root["preprocessed_player"] as? String, !preprocessed.isEmpty else {
            throw YouTubeJsCipherError.jsContextFailed("Missing preprocessed_player output")
        }
        return preprocessed
    }

    private static func extractSignatureTimestamp(from rawJs: String) -> UInt64? {
        let patterns = [#"signatureTimestamp\s*:\s*(\d+)"#, #"\bsts\s*:\s*(\d+)"#]
        let fullRange = NSRange(rawJs.startIndex..<rawJs.endIndex, in: rawJs)
        for pattern in patterns {
            guard let regex = try? NSRegularExpression(pattern: pattern),
                  let match = regex.firstMatch(in: rawJs, range: fullRange),
                  let capRange = Range(match.range(at: 1), in: rawJs),
                  let value = UInt64(rawJs[capRange]) else {
                continue
            }
            return value
        }
        return nil
    }

    // MARK: - Disk Cache (Library/Caches/MuzakEjs/)

    private func preprocessedFileUrl(forHash hash: String) -> URL {
        cacheDirectory.appendingPathComponent("\(hash).preprocessed.js", isDirectory: false)
    }

    private func stsFileUrl(forHash hash: String) -> URL {
        cacheDirectory.appendingPathComponent("\(hash).sts", isDirectory: false)
    }

    private func loadStsFromDisk(forHash hash: String) -> UInt64? {
        let url = stsFileUrl(forHash: hash)
        guard let raw = try? String(contentsOf: url, encoding: .utf8) else {
            return nil
        }
        let trimmed = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty, let value = UInt64(trimmed) else {
            return nil
        }
        return value
    }

    private func savePreprocessedToDisk(_ content: String, hash: String, signatureTimestamp: UInt64?) {
        let fm = FileManager.default
        try? fm.createDirectory(at: cacheDirectory, withIntermediateDirectories: true)
        let targetUrl = preprocessedFileUrl(forHash: hash)
        let stsUrl = stsFileUrl(forHash: hash)
        guard let data = content.data(using: .utf8) else { return }
        try? data.write(to: targetUrl, options: .atomic)

        if let signatureTimestamp, let stsData = String(signatureTimestamp).data(using: .utf8) {
            try? stsData.write(to: stsUrl, options: .atomic)
        }

        // Evict older .preprocessed.js and .sts files so only the current player remains on disk.
        let keepPreprocessedName = targetUrl.lastPathComponent
        let keepStsName = stsUrl.lastPathComponent
        if let items = try? fm.contentsOfDirectory(at: cacheDirectory, includingPropertiesForKeys: nil) {
            for item in items {
                let name = item.lastPathComponent
                if name.hasSuffix(".preprocessed.js") && name != keepPreprocessedName {
                    try? fm.removeItem(at: item)
                } else if name.hasSuffix(".sts") && (signatureTimestamp == nil || name != keepStsName) {
                    try? fm.removeItem(at: item)
                }
            }
        }
    }

    private func loadNewestDiskPreprocessed() -> (String, String, UInt64?)? {
        let fm = FileManager.default
        guard let items = try? fm.contentsOfDirectory(
            at: cacheDirectory,
            includingPropertiesForKeys: [.contentModificationDateKey],
            options: [.skipsHiddenFiles]
        ) else {
            return nil
        }

        let candidates = items
            .filter { $0.lastPathComponent.hasSuffix(".preprocessed.js") }
            .sorted { lhs, rhs in
                let lDate = (try? lhs.resourceValues(forKeys: [.contentModificationDateKey]).contentModificationDate) ?? .distantPast
                let rDate = (try? rhs.resourceValues(forKeys: [.contentModificationDateKey]).contentModificationDate) ?? .distantPast
                return lDate > rDate
            }

        var fallbackWithoutSts: (String, String, UInt64?)?
        for url in candidates {
            if let text = try? String(contentsOf: url, encoding: .utf8), !text.isEmpty {
                let hash = url.lastPathComponent.replacingOccurrences(of: ".preprocessed.js", with: "")
                if let sts = loadStsFromDisk(forHash: hash) {
                    return (text, hash, sts)
                }
                if fallbackWithoutSts == nil {
                    fallbackWithoutSts = (text, hash, nil)
                }
            }
        }
        return fallbackWithoutSts
    }

    // MARK: - JavaScriptCore Context (Serial Queue)

    private func ensureJsContextInitialized() async throws {
        try await withCheckedThrowingContinuation { (continuation: CheckedContinuation<Void, Error>) in
            jsQueue.async { [self] in
                do {
                    try self.initJsContextOnQueueIfNeeded()
                    continuation.resume()
                } catch {
                    continuation.resume(throwing: error)
                }
            }
        }
    }

    private func runJscJson(_ inputJson: String) async throws -> String {
        try await withCheckedThrowingContinuation { (continuation: CheckedContinuation<String, Error>) in
            jsQueue.async { [self] in
                do {
                    try self.initJsContextOnQueueIfNeeded()
                    guard let context = self.jsContext,
                          let runner = context.objectForKeyedSubscript("__muzakRunJsc"),
                          !runner.isUndefined else {
                        throw YouTubeJsCipherError.jsContextFailed("__muzakRunJsc function unavailable")
                    }

                    self.lastJsException = nil
                    let result = runner.call(withArguments: [inputJson])
                    if let exc = self.lastJsException {
                        throw YouTubeJsCipherError.jsContextFailed(exc)
                    }
                    guard let jsonString = result?.toString(), !jsonString.isEmpty, result?.isUndefined == false else {
                        throw YouTubeJsCipherError.jsContextFailed("Empty result from __muzakRunJsc")
                    }
                    continuation.resume(returning: jsonString)
                } catch {
                    continuation.resume(throwing: error)
                }
            }
        }
    }

    private func initJsContextOnQueueIfNeeded() throws {
        if jsContext != nil {
            return
        }

        guard let libUrl = Self.bundledScriptUrl(named: "yt.solver.lib.min"),
              let coreUrl = Self.bundledScriptUrl(named: "yt.solver.core.min"),
              let libSource = try? String(contentsOf: libUrl, encoding: .utf8),
              let coreSource = try? String(contentsOf: coreUrl, encoding: .utf8) else {
            throw YouTubeJsCipherError.solverScriptsMissing
        }

        guard let vm = JSVirtualMachine(),
              let context = JSContext(virtualMachine: vm) else {
            throw YouTubeJsCipherError.jsContextFailed("Could not allocate JSContext")
        }

        context.exceptionHandler = { [weak self] _, exception in
            self?.lastJsException = exception?.toString() ?? "Unknown JS exception"
        }

        func evalOrThrow(_ script: String, label: String) throws {
            lastJsException = nil
            context.evaluateScript(script)
            if let exc = lastJsException {
                throw YouTubeJsCipherError.jsContextFailed("\(label): \(exc)")
            }
        }

        try evalOrThrow(
            """
            if (typeof structuredClone === 'undefined') {
              globalThis.structuredClone = function(x) { return JSON.parse(JSON.stringify(x)); };
            }
            """,
            label: "structuredClone polyfill"
        )

        try evalOrThrow(libSource, label: "yt.solver.lib.min.js")

        try evalOrThrow(
            """
            globalThis.require = function(name) {
              const result = (lib && lib.lib ? lib.lib : lib)[name];
              if (!result) throw new Error('Missing library: ' + name);
              return result;
            };
            """,
            label: "require shim"
        )

        try evalOrThrow(coreSource, label: "yt.solver.core.min.js")

        try evalOrThrow(
            """
            globalThis.__muzakRunJsc = function(jsonStr) {
              const fn = (typeof jsc === 'function') ? jsc : (jsc && jsc.default);
              if (typeof fn !== 'function') {
                throw new Error('jsc.default is not a function');
              }
              return JSON.stringify(fn(JSON.parse(jsonStr)));
            };
            """,
            label: "__muzakRunJsc bridge"
        )

        self.jsVM = vm
        self.jsContext = context
    }

    private static func bundledScriptUrl(named name: String) -> URL? {
        let bundles = [Bundle.main, Bundle(for: YouTubeJsCipherSolver.self)]
        for bundle in bundles {
            if let url = bundle.url(forResource: name, withExtension: "js", subdirectory: "ejs") {
                return url
            }
            if let url = bundle.url(forResource: name, withExtension: "js") {
                return url
            }
        }
        return nil
    }

    // MARK: - Stream Cache & Deduplication Helpers

    private func currentCacheGeneration() -> UInt64 {
        cacheLock.withLock { cacheGeneration }
    }

    private func touchStreamCacheKeyLocked(_ key: StreamCacheKey) {
        if let idx = streamCacheOrder.firstIndex(of: key) {
            streamCacheOrder.remove(at: idx)
        }
        streamCacheOrder.append(key)
    }

    private func storeCachedStream(
        _ stream: DecipheredPremiumStream,
        for key: StreamCacheKey,
        expectedGeneration: UInt64
    ) {
        cacheLock.withLock {
            guard cacheGeneration == expectedGeneration else { return }
            streamCache[key] = stream
            touchStreamCacheKeyLocked(key)
            while streamCacheOrder.count > Self.maxCachedStreams {
                let oldest = streamCacheOrder.removeFirst()
                streamCache.removeValue(forKey: oldest)
            }
        }
    }

    private func getOrCreateInFlightTask(
        for key: StreamCacheKey,
        create: (UUID, UInt64) -> Task<DecipheredPremiumStream, Error>
    ) -> Task<DecipheredPremiumStream, Error> {
        cacheLock.withLock {
            if let existing = inFlightResolutions[key] {
                return existing.task
            }
            let id = UUID()
            let generation = cacheGeneration
            let task = create(id, generation)
            inFlightResolutions[key] = InFlightEntry(id: id, task: task)
            return task
        }
    }

    private func clearInFlightTask(for key: StreamCacheKey, id: UUID) {
        cacheLock.withLock {
            if inFlightResolutions[key]?.id == id {
                inFlightResolutions.removeValue(forKey: key)
            }
        }
    }

    // MARK: - Lossless URL Query Parameter Helpers

    private static func extractQueryParameter(named name: String, from urlString: String) -> String? {
        guard let qIndex = urlString.firstIndex(of: "?") else {
            return nil
        }
        let afterQ = urlString.index(after: qIndex)
        let queryEnd = urlString[afterQ...].firstIndex(of: "#") ?? urlString.endIndex
        let query = urlString[afterQ..<queryEnd]

        for pair in query.split(separator: "&", omittingEmptySubsequences: true) {
            guard let eqIndex = pair.firstIndex(of: "=") else { continue }
            let key = String(pair[..<eqIndex])
            if key == name {
                let rawValue = String(pair[pair.index(after: eqIndex)...])
                return rawValue.removingPercentEncoding ?? rawValue
            }
        }
        return nil
    }

    private static func replacingOrAppendingQueryParam(
        in urlString: String,
        name: String,
        value: String,
        appendIfMissing: Bool
    ) -> String {
        let encodedValue = value.addingPercentEncoding(withAllowedCharacters: rfc3986Unreserved) ?? value

        let basePart: String
        let fragmentPart: String
        if let hashIdx = urlString.firstIndex(of: "#") {
            basePart = String(urlString[..<hashIdx])
            fragmentPart = String(urlString[hashIdx...])
        } else {
            basePart = urlString
            fragmentPart = ""
        }

        let escapedName = NSRegularExpression.escapedPattern(for: name)
        let pattern = "([?&])\(escapedName)=[^&]*"
        if let regex = try? NSRegularExpression(pattern: pattern) {
            let range = NSRange(basePart.startIndex..<basePart.endIndex, in: basePart)
            if regex.firstMatch(in: basePart, range: range) != nil {
                let templateName = NSRegularExpression.escapedTemplate(for: name)
                let templateValue = NSRegularExpression.escapedTemplate(for: encodedValue)
                let replaced = regex.stringByReplacingMatches(
                    in: basePart,
                    range: range,
                    withTemplate: "$1\(templateName)=\(templateValue)"
                )
                return replaced + fragmentPart
            }
        }

        guard appendIfMissing else {
            return urlString
        }
        let separator = basePart.contains("?") ? "&" : "?"
        return "\(basePart)\(separator)\(name)=\(encodedValue)\(fragmentPart)"
    }

    private static func sanitizeFilenameComponent(_ raw: String) -> String {
        let allowed = CharacterSet(charactersIn: "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789_-")
        return String(raw.unicodeScalars.map { allowed.contains($0) ? Character($0) : "_" })
    }
}
