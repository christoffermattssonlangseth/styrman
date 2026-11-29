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
