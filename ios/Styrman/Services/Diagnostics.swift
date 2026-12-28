// Crash, hang and memory reports from iOS (MetricKit), kept until the Mac has them.
//
// iOS hands the app its diagnostics on the next launch: why it crashed, where it
// hung, and how often it was closed for using too much memory. Those reports stay
// on the phone otherwise (a closed app often leaves no crash log at all), so they
// go to the paired Mac (`POST /v1/diagnostics`), where `styr diagnostics` shows
// them. Only the reports themselves: no conversation content is in them.

import Foundation
import MetricKit

final class Diagnostics: NSObject, MXMetricManagerSubscriber, @unchecked Sendable {
    static let shared = Diagnostics()

    /// Start listening (once, at launch).
    func start() {
        MXMetricManager.shared.add(self)
    }

    nonisolated static var folder: URL? {
        FileManager.default.urls(for: .applicationSupportDirectory, in: .userDomainMask).first?
            .appending(path: "diagnostics")
    }

    func didReceive(_ payloads: [MXDiagnosticPayload]) {
        for p in payloads { Self.keep(p.jsonRepresentation(), kind: "diagnostic") }
    }

    func didReceive(_ payloads: [MXMetricPayload]) {
        // Daily metrics: only worth sending when the app was closed abnormally.
        for p in payloads where Self.hadAbnormalExits(p) {
            Self.keep(p.jsonRepresentation(), kind: "metrics")
        }
    }

    private static func hadAbnormalExits(_ p: MXMetricPayload) -> Bool {
        guard let exits = p.applicationExitMetrics else { return false }
        let fg = exits.foregroundExitData, bg = exits.backgroundExitData
        return fg.cumulativeMemoryResourceLimitExitCount + fg.cumulativeAbnormalExitCount
            + fg.cumulativeAppWatchdogExitCount + fg.cumulativeBadAccessExitCount
            + fg.cumulativeIllegalInstructionExitCount + bg.cumulativeMemoryResourceLimitExitCount > 0
    }

    private static func keep(_ json: Data, kind: String) {
        guard let dir = folder else { return }
        try? FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        let name = "\(kind)-\(Int(Date().timeIntervalSince1970))-\(UUID().uuidString.prefix(6)).json"
        try? json.write(to: dir.appending(path: name), options: .atomic)
    }

    /// Reports not yet on the Mac, oldest first (at most a few dozen are kept).
    nonisolated static func waiting() -> [URL] {
        guard let dir = folder,
              let files = try? FileManager.default.contentsOfDirectory(at: dir, includingPropertiesForKeys: nil)
        else { return [] }
        let sorted = files.filter { $0.pathExtension == "json" }.sorted { $0.lastPathComponent < $1.lastPathComponent }
        // Never pile up: drop the oldest beyond 30.
        for old in sorted.dropLast(30) { try? FileManager.default.removeItem(at: old) }
        return Array(sorted.suffix(30))
    }
}

#if DEBUG
/// The crash rehearsal's hang check (`ios/scripts/crash-rehearsal.sh`), debug builds
/// only and only when asked: `STYR_HANG_WATCH=<seconds>` (2 in the rehearsal). A
/// background thread checks that the main thread still answers. One that doesn't
/// answer for that long ends the app on purpose, so the crash report holds the
/// main thread's stack where it hung, and the rehearsal refuses the install.
enum HangWatch {
    /// Launch takes longer in the simulator; hangs count from this many seconds on.
    static let grace: TimeInterval = 10

    static func startIfAsked(_ environment: [String: String] = ProcessInfo.processInfo.environment) {
        guard let limit = environment["STYR_HANG_WATCH"].flatMap(TimeInterval.init), limit > 0 else { return }
        let thread = Thread { watch(limit: limit) }
        thread.name = "styrman.hang-watch"
        thread.qualityOfService = .userInteractive
        thread.start()
    }

    /// When the main thread last answered (seconds since boot), written on main.
    nonisolated(unsafe) private static var lastBeat: TimeInterval = 0
    private static let lock = NSLock()

    private static func now() -> TimeInterval { ProcessInfo.processInfo.systemUptime }

    /// The UI test's flag file (`STYR_HANG_QUIET`): while it exists, the test is
    /// reading the accessibility tree, which XCTest does on the app's main thread.
    /// A stall then is the test's, not the app's, and isn't counted. Taps are never
    /// flagged, so a hang the app causes while being tapped still ends the run.
    static func quietFlagPath(_ environment: [String: String] = ProcessInfo.processInfo.environment) -> String? {
        environment["STYR_HANG_QUIET"].flatMap { $0.isEmpty ? nil : $0 }
    }

    static func quietFlagExists(at path: String?) -> Bool {
        guard let path else { return false }
        return FileManager.default.fileExists(atPath: path)
    }

    /// Whether a silence of `silent` seconds is a hang the watch ends the app for.
    static func isHang(silent: TimeInterval, limit: TimeInterval, quiet: Bool) -> Bool {
        !quiet && silent > limit
    }

    private static func watch(limit: TimeInterval) {
        Thread.sleep(forTimeInterval: grace)
        lock.withLock { lastBeat = now() }
        let quietPath = quietFlagPath()
        while true {
            DispatchQueue.main.async { lock.withLock { lastBeat = now() } }
            Thread.sleep(forTimeInterval: 0.25)
            let silent = now() - lock.withLock { lastBeat }
            if quietFlagExists(at: quietPath) {
                // The test is reading the tree: don't let its silence age into a hang.
                lock.withLock { lastBeat = now() }
                continue
            }
            if isHang(silent: silent, limit: limit, quiet: false) {
                let line = String(format: "HANG main thread silent for %.1f s (limit %.1f s)\n", silent, limit)
                FileHandle.standardError.write(Data(line.utf8))
                if let dir = FileManager.default.urls(for: .cachesDirectory, in: .userDomainMask).first {
                    try? Data(line.utf8).write(to: dir.appending(path: "styrman-hang.txt"))
                }
                fatalError("Hang over \(limit) s (crash rehearsal): see the main thread's stack")
            }
        }
    }
}
#endif
