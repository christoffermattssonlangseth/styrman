// Counts launches that didn't get as far as staying up, to open the safe screen
// after two in a row. Nothing here may depend on the rest of the app.

import Foundation

/// The counter. A launch is counted when it starts and cleared once the app has
/// been up for `upTime`; what is still counted at the next launch never got there.
struct LaunchGuard {
    static let key = "launchGuard.failedLaunches"
    static let limit = 2
    static let upTime: Duration = .seconds(5)

    let defaults: UserDefaults
    /// This launch added one to the count and hasn't been settled yet.
    private var counted = false

    init(defaults: UserDefaults = .standard) { self.defaults = defaults }

    private var failures: Int {
        get { defaults.integer(forKey: Self.key) }
        nonmutating set { defaults.set(newValue, forKey: Self.key) }
    }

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
