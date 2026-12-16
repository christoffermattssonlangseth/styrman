import CryptoKit
import Foundation

/// A disposable, append-only log of WebSocket event frames. A window records
/// its live head and its older cursor independently. Older pages extend the
/// covered range without resetting the live resume cursor.
actor SessionEventCache {
    struct Key: Hashable, Sendable {
        let machine: String
        let session: String
    }

    struct History: Sendable {
        var events: [Event] = []
        var before: UInt64?
        var head: UInt64 = 0
    }

    private struct Batch {
        var bytes = Data()
        var lastSeq: UInt64
    }

    static let shared = SessionEventCache(
        root: URL.cachesDirectory.appending(path: "StyrmanSessionEvents-v1", directoryHint: .isDirectory)
    )

    private let root: URL
    private let totalLimit: Int
    private let sessionLimit: Int
    private let fm = FileManager.default
    private var reads: [Key: Set<UUID>] = [:]
    private var heads: [Key: UInt64] = [:]
    private var pending: [Key: Batch] = [:]
    private var pendingBytes = 0
    private var flushTask: Task<Void, Never>?

    init(root: URL, totalLimit: Int = 128 * 1024 * 1024, sessionLimit: Int = 32 * 1024 * 1024) {
        self.root = root
        self.totalLimit = totalLimit
        self.sessionLimit = sessionLimit
    }

    nonisolated static func needsReset(requested: UInt64, reported: UInt64) -> Bool {
        reported < requested
    }

    func load(_ key: Key) async -> History {
        flush(key)
        let file = url(key)
        guard fm.fileExists(atPath: file.path) else {
            heads.removeValue(forKey: key)
            return History()
        }
        let bytes: Data
        do {
            let size = try file.resourceValues(forKeys: [.fileSizeKey]).fileSize ?? 0
            guard size <= sessionLimit else { throw InvalidLog() }
            bytes = try Data(contentsOf: file)
        } catch {
            remove(key)
            return History()
        }
        let read = UUID()
        reads[key, default: []].insert(read)
        // A large cached conversation should not hold the cache actor while a
        // different session checks for its own log.
        let history = await Task.detached { try? Self.decode(bytes, sessionID: key.session) }.value
        guard reads[key]?.remove(read) != nil else { return History() }
        if reads[key]?.isEmpty == true { reads.removeValue(forKey: key) }
        guard let history else {
            remove(key)
            return History()
        }
        heads[key] = max(heads[key] ?? 0, history.head)
        try? fm.setAttributes([.modificationDate: Date()], ofItemAtPath: file.path)
        return history
    }

    private nonisolated static func decode(_ bytes: Data, sessionID: String) throws -> History {
        let decoder = JSONDecoder()
        var cursor = 0
        var events: [Event] = []
        var olderPages: [[Event]] = []
        var before: UInt64?
        var windowStart: UInt64?
        var windowHead: UInt64?
        var windowComplete = false
        var last: UInt64 = 0
        while cursor < bytes.count {
            guard bytes.count - cursor >= 4 else { throw InvalidLog() }
            let length = bytes[cursor..<(cursor + 4)].reduce(0) { ($0 << 8) | Int($1) }
            cursor += 4
            guard length > 0, length <= bytes.count - cursor else { throw InvalidLog() }
            let message = try decoder.decode(ServerMsg.self, from: bytes[cursor..<(cursor + length)])
            cursor += length
            let page: [Event]
            switch message {
            case .historyWindow(let session, let from, let head, let frames, let complete) where session == sessionID:
                guard !windowComplete, (windowHead == nil ? last == 0 : (windowHead == head && before == from)),
                      from > 0, from - 1 <= head else { throw InvalidLog() }
                windowHead = head
                windowStart = from
                before = from
                for event in frames {
                    guard event.session == sessionID, event.seq > last, event.seq <= head else { throw InvalidLog() }
                    if event.seq < from {
                        guard case .permissionRequested = event.kind else { throw InvalidLog() }
                    }
                    events.append(event)
                    last = event.seq
                }
                if complete {
                    last = head
                    windowComplete = true
                }
                continue
            case .historyPage(let session, let from, let next, let frames) where session == sessionID:
                guard windowComplete, from == before, next > 0, next < from else { throw InvalidLog() }
                var previous = next - 1
                for event in frames {
                    guard event.session == sessionID, event.seq > previous, event.seq < from else { throw InvalidLog() }
                    previous = event.seq
                }
                olderPages.append(frames)
                before = next
                continue
            case .events(let session, let frames) where session == sessionID: page = frames
            case .event(let event) where event.session == sessionID: page = [event]
            default: throw InvalidLog()
            }
            guard windowHead == nil || windowComplete else { throw InvalidLog() }
            for event in page where event.seq > last {
                guard event.session == sessionID, windowComplete || event.seq - last == 1 else { throw InvalidLog() }
                events.append(event)
                last = event.seq
            }
        }
        guard windowHead == nil || windowComplete else { throw InvalidLog() }
        if let before, let windowStart, !olderPages.isEmpty {
            var merged = Array(events.prefix { $0.seq < before })
            for page in olderPages.reversed() { merged.append(contentsOf: page) }
            merged.append(contentsOf: events.drop { $0.seq < windowStart })
            events = merged
        }
        return History(events: events, before: before.flatMap { $0 > 1 ? $0 : nil }, head: last)
    }

    func append(_ frame: Data, to key: Key, after: UInt64, through: UInt64) {
        guard through > after else { return }
        guard (pending[key]?.lastSeq ?? heads[key] ?? 0) == after else { return }
        if after == 0 { remove(key) }
        appendFrames([frame], to: key, after: after, through: through)
    }

    func storeWindow(_ frames: [Data], to key: Key, head: UInt64) {
        remove(key)
        if head > 0 { appendFrames(frames, to: key, after: 0, through: head) }
    }

    func appendHistoryPage(_ frame: Data, to key: Key, head: UInt64) {
        guard head > 0, (pending[key]?.lastSeq ?? heads[key]) == head else { return }
        appendFrames([frame], to: key, after: head, through: head)
    }

    private func appendFrames(_ frames: [Data], to key: Key, after: UInt64, through: UInt64) {
        let size = frames.reduce(0) { $0 + 4 + $1.count }
        guard size <= sessionLimit, frames.allSatisfy({ !$0.isEmpty && $0.count <= Int(UInt32.max) }) else {
            remove(key)
            return
        }
        var batch = pending.removeValue(forKey: key) ?? Batch(lastSeq: after)
        for frame in frames {
            let length = UInt32(frame.count).bigEndian
            withUnsafeBytes(of: length) { batch.bytes.append(contentsOf: $0) }
            batch.bytes.append(frame)
        }
        batch.lastSeq = through
        pending[key] = batch
        pendingBytes += size
        if pendingBytes >= 256 * 1024 {
            flushAll()
        } else if flushTask == nil {
            flushTask = Task { [weak self] in
                do { try await Task.sleep(for: .milliseconds(300)) } catch { return }
                await self?.flushAll()
            }
        }
    }

    func remove(_ key: Key) {
        reads.removeValue(forKey: key)
        if let batch = pending.removeValue(forKey: key) { pendingBytes -= batch.bytes.count }
        heads.removeValue(forKey: key)
        try? fm.removeItem(at: url(key))
    }

    func forget(machine: String) {
        reads = reads.filter { $0.key.machine != machine }
        for key in Array(pending.keys) where key.machine == machine {
            if let batch = pending.removeValue(forKey: key) { pendingBytes -= batch.bytes.count }
        }
        heads = heads.filter { $0.key.machine != machine }
        try? fm.removeItem(at: directory(machine))
    }

    /// Flush on backgrounding as well as after the short write delay.
    func flushAll() {
        flushTask?.cancel()
        flushTask = nil
        for key in Array(pending.keys) { flush(key) }
        evict()
    }

    private func flush(_ key: Key) {
        guard let batch = pending.removeValue(forKey: key) else { return }
        pendingBytes -= batch.bytes.count
        let file = url(key)
        do {
            if fm.fileExists(atPath: file.path) {
                let current = try file.resourceValues(forKeys: [.fileSizeKey]).fileSize ?? 0
                guard batch.bytes.count <= sessionLimit - current else { throw InvalidLog() }
                let handle = try FileHandle(forWritingTo: file)
                defer { try? handle.close() }
                try handle.seekToEnd()
                try handle.write(contentsOf: batch.bytes)
            } else {
                // A system purge or eviction can remove the base of a queued append.
                guard heads[key] == nil, batch.bytes.count <= sessionLimit else { throw InvalidLog() }
                try fm.createDirectory(at: directory(key.machine), withIntermediateDirectories: true)
                try batch.bytes.write(to: file, options: .atomic)
            }
            heads[key] = batch.lastSeq
        } catch {
            remove(key)
        }
    }

    private func evict() {
        let keys: Set<URLResourceKey> = [.isRegularFileKey, .fileSizeKey, .contentModificationDateKey]
        guard let files = fm.enumerator(at: root, includingPropertiesForKeys: Array(keys), options: [.skipsHiddenFiles]) else { return }
        let entries: [(url: URL, size: Int, date: Date)] = files.compactMap { item in
            guard let url = item as? URL, url.pathExtension == "events",
                  let info = try? url.resourceValues(forKeys: keys), info.isRegularFile == true else { return nil }
            return (url, info.fileSize ?? 0, info.contentModificationDate ?? .distantPast)
        }
        var size = entries.reduce(0) { $0 + $1.size }
        guard size > totalLimit else { return }
        var removed: Set<String> = []
        for entry in entries.sorted(by: { $0.date < $1.date }) where size > totalLimit {
            if (try? fm.removeItem(at: entry.url)) != nil {
                size -= entry.size
                removed.insert(entry.url.path)
            }
        }
        heads = heads.filter { !removed.contains(url($0.key).path) }
        reads = reads.filter { !removed.contains(url($0.key).path) }
    }

    private struct InvalidLog: Error {}

    private func directory(_ machine: String) -> URL {
        root.appending(path: Self.component(machine), directoryHint: .isDirectory)
    }

    private func url(_ key: Key) -> URL {
        directory(key.machine).appending(path: Self.component(key.session) + ".events")
    }

    private static func component(_ text: String) -> String {
        SHA256.hash(data: Data(text.utf8)).map { String(format: "%02x", $0) }.joined()
    }
}
