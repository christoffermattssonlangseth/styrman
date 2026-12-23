// Counts launches that didn't get as far as staying up, to open the safe screen
// after two in a row. Nothing here may depend on the rest of the app.

import Foundation

/// The counter. A launch is counted when it starts and cleared once the app has
/// been up for `upTime`; what is still counted at the next launch never got there.
struct LaunchGuard {
    static let limit = 2
    static let upTime: Duration = .seconds(5)

    /// A file written whole, so the count is there even if the app dies right after
    /// (user defaults are saved some time later, or never if it crashes first).
    let file: URL
    /// This launch added one to the count and hasn't been settled yet.
    private var counted = false

    static var standardFile: URL {
        URL.applicationSupportDirectory.appending(path: "launch-guard")
    }

    init(file: URL = Self.standardFile) { self.file = file }

    private var failures: Int {
        get { (try? String(contentsOf: file, encoding: .utf8)).flatMap(Int.init) ?? 0 }
        nonmutating set {
            try? FileManager.default.createDirectory(at: file.deletingLastPathComponent(),
                                                     withIntermediateDirectories: true)
            try? Data(String(newValue).utf8).write(to: file, options: .atomic)
        }
    }

    /// As if this many launches had failed (UI tests).
    func seed(_ count: Int) { failures = count }

    /// A launch starts: true if it should open the safe screen instead. The safe
    /// screen itself isn't counted, so it stays until the full app has stayed up.
    mutating func begin() -> Bool {
        if failures >= Self.limit { return true }
        failures += 1
        counted = true
        return false
    }

    /// The full app has stayed up.
    mutating func stayedUp() {
        failures = 0
        counted = false
    }

    /// This launch says nothing about the full app: it was left before `upTime`
    /// (not a crash), or it was opened straight into the safe screen.
    mutating func discard() {
        guard counted else { return }
        failures = max(0, failures - 1)
        counted = false
    }
}
