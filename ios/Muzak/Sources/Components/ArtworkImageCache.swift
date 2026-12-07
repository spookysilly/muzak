import CryptoKit
import Foundation
import ImageIO
import UIKit

final class ArtworkImageCache: @unchecked Sendable {
    static let shared = ArtworkImageCache()

    private static let memoryCostLimitBytes = 120 * 1024 * 1024
    private static let memoryCountLimit = 400
    private static let maxDiskBytes = 200 * 1024 * 1024
    private static let targetDiskBytes = 150 * 1024 * 1024
    private static let evictionWriteInterval = 25
    private static let pixelBuckets = [192, 480, 960]
    private static let hexDigits = Array("0123456789abcdef".utf8)

    private let memoryCache: NSCache<NSString, UIImage>
    private let session: URLSession
    private let diskDirectory: URL
    private let diskQueue = DispatchQueue(label: "open.muzak.artwork.disk", qos: .background)

    private let lock = NSLock()
    private var inFlightDownloads: [URL: Task<Data?, Never>] = [:]
    private var inFlightDecodes: [String: Task<UIImage?, Never>] = [:]
    private var diskWriteCount = 0

    private init() {
        let cache = NSCache<NSString, UIImage>()
        cache.totalCostLimit = Self.memoryCostLimitBytes
        cache.countLimit = Self.memoryCountLimit
        self.memoryCache = cache

        let config = URLSessionConfiguration.default
        config.waitsForConnectivity = false
        config.timeoutIntervalForRequest = 15
        config.httpMaximumConnectionsPerHost = 8
        config.urlCache = nil
        config.requestCachePolicy = .reloadIgnoringLocalCacheData
        self.session = URLSession(configuration: config)

        let cachesURL = FileManager.default.urls(for: .cachesDirectory, in: .userDomainMask).first
            ?? FileManager.default.temporaryDirectory
        let directory = cachesURL.appendingPathComponent("MuzakArtwork", isDirectory: true)
        self.diskDirectory = directory

        try? FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)

        diskQueue.async { [self] in
            self.evictDiskCacheIfNeeded()
        }
    }

    func cachedImage(for url: URL, targetPointSize: CGFloat? = nil) -> UIImage? {
        let requestedBucket = Self.bucketPixels(for: targetPointSize)
        if let exact = memoryCache.object(forKey: Self.memoryKey(for: url, bucketPx: requestedBucket) as NSString) {
            return exact
        }
        for bucket in Self.pixelBuckets where bucket > requestedBucket {
            if let larger = memoryCache.object(forKey: Self.memoryKey(for: url, bucketPx: bucket) as NSString) {
                return larger
            }
        }
        return nil
    }

    func loadImage(for url: URL, targetPointSize: CGFloat? = nil) async -> UIImage? {
        if let cached = cachedImage(for: url, targetPointSize: targetPointSize) {
            return cached
        }

        let bucketPx = Self.bucketPixels(for: targetPointSize)
        let cacheKey = Self.memoryKey(for: url, bucketPx: bucketPx)
        let task = decodeTask(for: url, bucketPx: bucketPx, cacheKey: cacheKey)
        return await task.value
    }

    private func decodeTask(for url: URL, bucketPx: Int, cacheKey: String) -> Task<UIImage?, Never> {
        lock.lock()
        defer { lock.unlock() }

        if let existing = inFlightDecodes[cacheKey] {
            return existing
        }

        let task = Task<UIImage?, Never>.detached(priority: .userInitiated) { [self] in
            defer { self.removeDecodeTask(forKey: cacheKey) }
            return await self.fetchAndDecode(url: url, bucketPx: bucketPx, cacheKey: cacheKey)
        }
        inFlightDecodes[cacheKey] = task
        return task
    }

    private func removeDecodeTask(forKey cacheKey: String) {
        lock.lock()
        inFlightDecodes.removeValue(forKey: cacheKey)
        lock.unlock()
    }

    private func downloadTask(for url: URL) -> Task<Data?, Never> {
        lock.lock()
        defer { lock.unlock() }

        if let existing = inFlightDownloads[url] {
            return existing
        }

        let task = Task<Data?, Never>.detached(priority: .userInitiated) { [self] in
            defer { self.removeDownloadTask(for: url) }
            do {
                let (data, response) = try await self.session.data(from: url)
                if let httpResponse = response as? HTTPURLResponse,
                   !(200...299).contains(httpResponse.statusCode) {
                    return nil
                }
                guard !data.isEmpty else { return nil }
                self.scheduleDiskWrite(data, for: url)
                return data
            } catch {
                return nil
            }
        }
        inFlightDownloads[url] = task
        return task
    }

    private func removeDownloadTask(for url: URL) {
        lock.lock()
        inFlightDownloads.removeValue(forKey: url)
        lock.unlock()
    }

    private func fetchAndDecode(url: URL, bucketPx: Int, cacheKey: String) async -> UIImage? {
        if let cached = memoryCache.object(forKey: cacheKey as NSString) {
            return cached
        }

        let imageData: Data?
        if let diskData = readFromDisk(for: url) {
            imageData = diskData
        } else {
            imageData = await downloadTask(for: url).value
        }

        guard let imageData else { return nil }
        guard let decoded = Self.decodeAndDownsample(data: imageData, maxPixelSize: bucketPx) else {
            return nil
        }

        let cost = Self.imageCost(decoded)
        memoryCache.setObject(decoded, forKey: cacheKey as NSString, cost: cost)
        return decoded
    }

    private func diskFileURL(for url: URL) -> URL {
        diskDirectory.appendingPathComponent(Self.diskFilename(for: url), isDirectory: false)
    }

    private func readFromDisk(for url: URL) -> Data? {
        let fileURL = diskFileURL(for: url)
        guard let data = try? Data(contentsOf: fileURL), !data.isEmpty else {
            return nil
        }
        diskQueue.async {
            try? FileManager.default.setAttributes(
                [.modificationDate: Date()],
                ofItemAtPath: fileURL.path
            )
        }
        return data
    }

    private func scheduleDiskWrite(_ data: Data, for url: URL) {
        let fileURL = diskFileURL(for: url)
        let shouldEvict = incrementDiskWriteCountAndCheckEviction()
        diskQueue.async { [self] in
            do {
                try FileManager.default.createDirectory(
                    at: self.diskDirectory,
                    withIntermediateDirectories: true
                )
                try data.write(to: fileURL, options: .atomic)
            } catch {
                return
            }
            if shouldEvict {
                self.evictDiskCacheIfNeeded()
            }
        }
    }

    private func incrementDiskWriteCountAndCheckEviction() -> Bool {
        lock.lock()
        defer { lock.unlock() }
        diskWriteCount += 1
        if diskWriteCount >= Self.evictionWriteInterval {
            diskWriteCount = 0
            return true
        }
        return false
    }

    private func evictDiskCacheIfNeeded() {
        let fileManager = FileManager.default
        let resourceKeys: Set<URLResourceKey> = [
            .isRegularFileKey,
            .fileSizeKey,
            .contentModificationDateKey,
        ]

        guard let urls = try? fileManager.contentsOfDirectory(
            at: diskDirectory,
            includingPropertiesForKeys: Array(resourceKeys),
            options: [.skipsHiddenFiles]
        ) else {
            return
        }

        struct DiskEntry {
            let url: URL
            let size: Int
            let modifiedAt: Date
        }

        var entries: [DiskEntry] = []
        entries.reserveCapacity(urls.count)
        var totalSize = 0

        for fileURL in urls {
            guard let values = try? fileURL.resourceValues(forKeys: resourceKeys),
                  values.isRegularFile == true else {
                continue
            }
            let size = values.fileSize ?? 0
            let modifiedAt = values.contentModificationDate ?? .distantPast
            totalSize += size
            entries.append(DiskEntry(url: fileURL, size: size, modifiedAt: modifiedAt))
        }

        guard totalSize > Self.maxDiskBytes else { return }

        entries.sort { $0.modifiedAt < $1.modifiedAt }

        for entry in entries {
            guard totalSize > Self.targetDiskBytes else { break }
            if (try? fileManager.removeItem(at: entry.url)) != nil {
                totalSize -= entry.size
            }
        }
    }

    private static func bucketPixels(for targetPointSize: CGFloat?) -> Int {
        guard let targetPointSize else { return 960 }
        if targetPointSize <= 64 {
            return 192
        }
        if targetPointSize <= 180 {
            return 480
        }
        return 960
    }

    private static func memoryKey(for url: URL, bucketPx: Int) -> String {
        "\(bucketPx)|\(url.absoluteString)"
    }

    private static func diskFilename(for url: URL) -> String {
        let digest = SHA256.hash(data: Data(url.absoluteString.utf8))
        var bytes: [UInt8] = []
        bytes.reserveCapacity(64)
        for byte in digest {
            bytes.append(hexDigits[Int(byte >> 4)])
            bytes.append(hexDigits[Int(byte & 0x0F)])
        }
        return String(decoding: bytes, as: UTF8.self)
    }

    private static func imageCost(_ image: UIImage) -> Int {
        if let cgImage = image.cgImage {
            return max(1, cgImage.bytesPerRow * cgImage.height)
        }
        return max(1, Int(image.size.width * image.size.height * image.scale * image.scale * 4))
    }

    private static func decodeAndDownsample(data: Data, maxPixelSize: Int) -> UIImage? {
        let sourceOptions: [CFString: Any] = [
            kCGImageSourceShouldCache: false,
        ]
        if let source = CGImageSourceCreateWithData(data as CFData, sourceOptions as CFDictionary) {
            let thumbnailOptions: [CFString: Any] = [
                kCGImageSourceCreateThumbnailFromImageAlways: true,
                kCGImageSourceCreateThumbnailWithTransform: true,
                kCGImageSourceShouldCacheImmediately: true,
                kCGImageSourceThumbnailMaxPixelSize: maxPixelSize,
            ]
            if let cgImage = CGImageSourceCreateThumbnailAtIndex(source, 0, thumbnailOptions as CFDictionary) {
                let image = UIImage(cgImage: cgImage)
                return image.preparingForDisplay() ?? image
            }
        }

        if let fallback = UIImage(data: data) {
            return fallback.preparingForDisplay() ?? fallback
        }
        return nil
    }
}
