import AppKit
import Foundation
import SwiftUI

/// Sidebar selection in the native macOS app.
enum MacSelection: Hashable {
    case inbox
    case command
    case pipeline
    case nights
    case session(String)

    var sessionId: String? {
        if case .session(let id) = self { return id }
        return nil
    }
}

/// Shared UI state for the native macOS window and menu bar commands.
@MainActor
@Observable
final class MacAppState {
    var selection: MacSelection?
    var nightPath = NavigationPath()
    /// Family navigation stack (lead → helper) so clicking a helper chip pushes it
    /// and clicking the lead / already-open session cuts back via `HelperNavigation.go`.
    var familyPath: [String] = []
    var showInspector = false
    var showNewSession = false
    var showUsage = false
    var showChanges = false
    var showBrief = false
    var renaming: SessionSummary?
    var ending: SessionSummary?
    var columnVisibility: NavigationSplitViewVisibility = .all

    func selectNightRuns() {
        nightPath = NavigationPath()
        selection = .nights
    }

    func openInFamily(_ id: String) {
        let base = familyPath.isEmpty ? (selection?.sessionId.map { [$0] } ?? []) : familyPath
        familyPath = HelperNavigation.go(to: id, in: base)
        selection = .session(familyPath.last ?? id)
    }
}

extension EnvironmentValues {
    @Entry var openInFamily: ((String) -> Void)? = nil
}

/// Platform-neutral & macOS desktop helpers for the native Mac views.
@MainActor
enum MacHelpers {
    static func displayTitle(_ tool: ToolInfo, cwd: String?) -> String {
        if tool.kind == .execute,
           let cmd = ["command", "CommandLine", "Command"].compactMap({ tool.input[$0]?.string }).first,
           !cmd.isEmpty {
            return cmd
        }
        let raw = tool.title.trimmingCharacters(in: .whitespacesAndNewlines)
        if !raw.isEmpty {
            if let cwd, !cwd.isEmpty {
                let prefix = cwd.hasSuffix("/") ? cwd : cwd + "/"
                return raw.replacingOccurrences(of: prefix, with: "")
            }
            return raw
        }
        return tool.name
    }

    static func splitOptionLabel(_ label: String) -> (head: String, detail: String?) {
        guard let idx = label.firstIndex(of: "("), label.hasSuffix(")") else {
            return (label, nil)
        }
        let head = label[..<idx].trimmingCharacters(in: .whitespaces)
        let inner = label[label.index(after: idx)..<label.index(before: label.endIndex)]
            .trimmingCharacters(in: .whitespaces)
        return (head.isEmpty ? label : head, inner.isEmpty ? nil : inner)
    }

    static func relativeAge(_ date: Date, now: Date = .now) -> String {
        let secs = max(0, Int(now.timeIntervalSince(date)))
        if secs < 60 { return "now" }
        let mins = secs / 60
        if mins < 60 { return "\(mins)m" }
        let hours = mins / 60
        if hours < 24 { return "\(hours)h" }
        return "\(hours / 24)d"
    }

    /// Lead of `id`'s work, then its helpers oldest-first.
    static func family(of id: String, in sessions: [SessionSummary]) -> [String] {
        var lead = id
        var seen: Set<String> = [id]
        while true {
            let current = lead
            guard let up = sessions.first(where: { $0.id == current })?.helperOf,
                  seen.insert(up).inserted else { break }
            lead = up
        }
        let helpers = sessions.filter { $0.helperOf == lead }.sorted { $0.createdMs < $1.createdMs }
        return [lead] + helpers.map(\.id)
    }

    static func otherAgents(for summary: SessionSummary) -> [AgentKind] {
        let candidates: [AgentKind] = [.claude, .codex, .antigravity]
        return candidates.filter { $0 != summary.agent }
    }

    static func secondOpinionPrompt(_ agent: AgentKind) -> String {
        "Ask \(agent.displayName) for a second opinion on our current approach and report back what it thinks."
    }

    static func reviewPrompt(session: String) -> String {
        "Run `styr review \(session)` to review the changes using Styrman's review tiers, then tell me the findings, escalation reasons, cost and removals."
    }

    static func localFolderExists(_ path: String?) -> Bool {
        guard let path, !path.isEmpty else { return false }
        var isDir: ObjCBool = false
        return FileManager.default.fileExists(atPath: path, isDirectory: &isDir) && isDir.boolValue
    }

    static func openInFinder(_ path: String) {
        guard localFolderExists(path) else { return }
        NSWorkspace.shared.activateFileViewerSelecting([URL(fileURLWithPath: path, isDirectory: true)])
    }

    static func openInTerminal(_ path: String) {
        guard localFolderExists(path) else { return }
        let url = URL(fileURLWithPath: path, isDirectory: true)
        if let appURL = NSWorkspace.shared.urlForApplication(withBundleIdentifier: "com.apple.Terminal") {
            let config = NSWorkspace.OpenConfiguration()
            NSWorkspace.shared.open([url], withApplicationAt: appURL, configuration: config)
        } else {
            NSWorkspace.shared.open(url)
        }
    }

    static func statusDotColor(_ status: SessionStatus, helperAsking: Bool = false) -> Color {
        if helperAsking || status == .needsApproval { return Theme.attention }
        switch status {
        case .error: return Theme.error
        case .working: return Theme.live
        case .needsApproval: return Theme.attention
        case .waiting, .done, .unknown: return .secondary.opacity(0.45)
        }
    }

    static func statusShortText(_ session: SessionSummary, helperAsking: Bool = false) -> String {
        if Theme.selected.isCode { return Theme.label(for: helperAsking ? .needsApproval : session.status) }
        if helperAsking || session.status == .needsApproval { return "Needs approval" }
        switch session.status {
        case .working:
            if let act = session.activity, !act.isEmpty { return act }
            return "Working"
        case .error: return "Error"
        case .waiting: return "Answered"
        case .done: return "Done"
        case .needsApproval: return "Needs approval"
        case .unknown: return "—"
        }
    }
}

extension View {
    /// Room for a sheet shared with iOS (the Mac Catalyst app sizes these the same way).
    func macSheet(width: CGFloat = 540, height: CGFloat = 560) -> some View {
        frame(minWidth: min(width, 420), idealWidth: width, minHeight: min(height, 360), idealHeight: height)
    }
}
