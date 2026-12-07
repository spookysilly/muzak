import Foundation

final class MuzakDiskCache: @unchecked Sendable {
    static let shared = MuzakDiskCache()

    private let directory: URL
    private let writeQueue = DispatchQueue(label: "open.muzak.disk-cache", qos: .utility)
    private let ioLock = NSLock()
    private var providerGenerations: [MusicProvider: UInt64] = [:]

    private init() {
        let cachesDir = FileManager.default.urls(for: .cachesDirectory, in: .userDomainMask).first
            ?? FileManager.default.temporaryDirectory
        self.directory = cachesDir.appendingPathComponent("MuzakCache", isDirectory: true)
    }

    // MARK: - Synchronous Reads

    func loadHome(provider: MusicProvider) -> [HomeShelf]? {
        load([HomeShelf].self, from: fileURL(prefix: "home", provider: provider))
    }

    func loadLibrary(provider: MusicProvider) -> LibraryResponse? {
        load(LibraryResponse.self, from: fileURL(prefix: "library", provider: provider))
    }

    func loadHistory(provider: MusicProvider) -> [HistorySection]? {
        load([HistorySection].self, from: fileURL(prefix: "history", provider: provider))
    }

    // MARK: - Async Background Writes

    func saveHome(_ shelves: [HomeShelf], provider: MusicProvider) {
        save(shelves, to: fileURL(prefix: "home", provider: provider), provider: provider)
    }

    func saveLibrary(_ library: LibraryResponse, provider: MusicProvider) {
        save(library, to: fileURL(prefix: "library", provider: provider), provider: provider)
    }

    func saveHistory(_ sections: [HistorySection], provider: MusicProvider) {
        save(sections, to: fileURL(prefix: "history", provider: provider), provider: provider)
    }

    // MARK: - Clear

    func clear(provider: MusicProvider) {
        let urls = [
            fileURL(prefix: "home", provider: provider),
            fileURL(prefix: "library", provider: provider),
            fileURL(prefix: "history", provider: provider),
        ]
        ioLock.lock()
        providerGenerations[provider] = (providerGenerations[provider] ?? 0) &+ 1
        for url in urls {
            try? FileManager.default.removeItem(at: url)
        }
        ioLock.unlock()
    }

    // MARK: - Helpers

    private func fileURL(prefix: String, provider: MusicProvider) -> URL {
        directory.appendingPathComponent("\(prefix)-\(provider.rawValue).json", isDirectory: false)
    }

    private func load<T: Decodable>(_ type: T.Type, from url: URL) -> T? {
        guard let data = try? Data(contentsOf: url) else {
            return nil
        }
        return try? JSONDecoder().decode(type, from: data)
    }

    private func save<T: Encodable & Sendable>(_ value: T, to url: URL, provider: MusicProvider) {
        let expectedGeneration: UInt64 = ioLock.withLock {
            providerGenerations[provider] ?? 0
        }
        writeQueue.async { [self] in
            guard let data = try? JSONEncoder().encode(value) else { return }
            ioLock.lock()
            defer { ioLock.unlock() }
            guard (providerGenerations[provider] ?? 0) == expectedGeneration else { return }
            try? FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
            try? data.write(to: url, options: .atomic)
        }
    }
}
