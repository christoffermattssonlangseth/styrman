// Which root the app shows: the full app, or the safe screen (after two launches
// that didn't stay up, or from the "Approvals only" Home Screen action).

import Observation
import SwiftUI
import UIKit

@MainActor
@Observable
final class SafeMode {
    static let shortcutType = "approvals-only"
    /// Made on first use, which is when the first window decides what to show:
    /// before anything of the full app is built.
    static let shared = SafeMode()

    private(set) var active = false
    @ObservationIgnored private var launches = LaunchGuard()
    @ObservationIgnored private var timer: Task<Void, Never>?
    @ObservationIgnored private var background: (any NSObjectProtocol)?

    private init() {
        #if DEBUG
        // UI tests: as if this many launches had failed; or straight to the screen.
        let environment = ProcessInfo.processInfo.environment
        if let n = environment["STYR_LAUNCH_FAILURES"].flatMap(Int.init) {
            UserDefaults.standard.set(n, forKey: LaunchGuard.key)
        }
        if environment["STYR_SAFE"] == "1" {
            active = true
            return
        }
        #endif
        active = launches.begin()
        guard !active else { return }
        background = NotificationCenter.default.addObserver(
            forName: UIApplication.didEnterBackgroundNotification, object: nil, queue: .main
        ) { _ in
            MainActor.assumeIsolated { SafeMode.shared.launches.discard() }
        }
        watch()
    }

    /// Clear the count once the app has been up (and its main thread free) a while.
    private func watch() {
        timer?.cancel()
        timer = Task {
            do { try await Task.sleep(for: LaunchGuard.upTime) } catch { return }
            launches.stayedUp()
        }
    }

    /// The Home Screen action.
    func open() {
        timer?.cancel()
        launches.discard()
        active = true
    }

    /// "Try the full app". The count is left as it is until it stays up.
    func tryFullApp() {
        active = false
        watch()
    }
}

/// Only here to receive the Home Screen action (SwiftUI has no handler for it).
final class SafeSceneDelegate: NSObject, UIWindowSceneDelegate {
    func scene(_ scene: UIScene, willConnectTo session: UISceneSession,
               options connectionOptions: UIScene.ConnectionOptions) {
        if connectionOptions.shortcutItem?.type == SafeMode.shortcutType { SafeMode.shared.open() }
    }

    func windowScene(_ windowScene: UIWindowScene, performActionFor shortcutItem: UIApplicationShortcutItem,
                     completionHandler: @escaping (Bool) -> Void) {
        let ours = shortcutItem.type == SafeMode.shortcutType
        if ours { SafeMode.shared.open() }
        completionHandler(ours)
    }
}
