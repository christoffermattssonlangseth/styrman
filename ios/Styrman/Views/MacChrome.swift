import SwiftUI
import UIKit

/// Mac-native sheet sizing: form-sized with sensible fixed dimensions on Mac Catalyst,
/// with the demo banner on iPhone and iPad when a sheet covers the session list.
extension View {
    @ViewBuilder
    func macSheet(width: CGFloat = 540, height: CGFloat = 560) -> some View {
        #if targetEnvironment(macCatalyst)
        self
            .frame(minWidth: min(width, 420), idealWidth: width, minHeight: min(height, 360), idealHeight: height)
            .presentationSizing(.form)
        #else
        modifier(DemoBanner())
        #endif
    }

    /// Subtle pointer hover highlight on Mac Catalyst; no-op on iOS.
    @ViewBuilder
    func macHoverHighlight(cornerRadius: CGFloat = 8, active: Bool = false) -> some View {
        #if targetEnvironment(macCatalyst)
        modifier(MacHoverHighlightModifier(cornerRadius: cornerRadius, active: active))
        #else
        self
        #endif
    }
}

#if targetEnvironment(macCatalyst)
private struct MacHoverHighlightModifier: ViewModifier {
    let cornerRadius: CGFloat
    let active: Bool
    @State private var hovering = false

    func body(content: Content) -> some View {
        content
            .background {
                if hovering && !active {
                    RoundedRectangle(cornerRadius: cornerRadius, style: .continuous)
                        .fill(Theme.pressed ?? Theme.textPrimary.opacity(0.06))
                }
            }
            .onHover { hovering = $0 }
    }
}

/// Configures the Mac Catalyst window's unified titlebar/toolbar and syncs window title/subtitle.
struct MacWindowConfigurator: UIViewControllerRepresentable {
    let title: String
    let subtitle: String

    func makeUIViewController(context: Context) -> Controller {
        let controller = Controller()
        controller.apply(title: title, subtitle: subtitle)
        return controller
    }

    func updateUIViewController(_ controller: Controller, context: Context) {
        controller.apply(title: title, subtitle: subtitle)
    }

    final class Controller: UIViewController {
        private var pendingTitle = ""
        private var pendingSubtitle = ""

        func apply(title: String, subtitle: String) {
            pendingTitle = title
            pendingSubtitle = subtitle
            syncWindow()
        }

        override func viewDidAppear(_ animated: Bool) {
            super.viewDidAppear(animated)
            syncWindow()
        }

        override func viewDidLayoutSubviews() {
            super.viewDidLayoutSubviews()
            syncWindow()
        }

        private func syncWindow() {
            guard let scene = view.window?.windowScene else { return }
            if let titlebar = scene.titlebar {
                if titlebar.toolbarStyle != .unified {
                    titlebar.toolbarStyle = .unified
                }
                if titlebar.titleVisibility != .visible {
                    titlebar.titleVisibility = .visible
                }
            }
            if scene.title != pendingTitle {
                scene.title = pendingTitle
            }
            if scene.subtitle != pendingSubtitle {
                scene.subtitle = pendingSubtitle
            }
        }
    }
}

/// Native macOS actions invoked from Mac Catalyst context menus (Finder / Terminal).
@MainActor
enum MacDesktopActions {
    /// True when the folder exists on this Mac and can be opened locally.
    static func localFolderExists(_ path: String?) -> Bool {
        guard let path, !path.isEmpty else { return false }
        var isDir: ObjCBool = false
        return FileManager.default.fileExists(atPath: path, isDirectory: &isDir) && isDir.boolValue
    }

    /// Opens a local folder in Finder via AppKit's NSWorkspace (dynamic bridge).
    static func openInFinder(_ path: String) {
        guard localFolderExists(path) else { return }
        let url = URL(fileURLWithPath: path, isDirectory: true)
        if let workspaceClass = NSClassFromString("NSWorkspace") as? NSObject.Type,
           let workspace = workspaceClass.perform(NSSelectorFromString("sharedWorkspace"))?.takeUnretainedValue() as? NSObject {
            let sel = NSSelectorFromString("activateFileViewerSelectingURLs:")
            if workspace.responds(to: sel) {
                workspace.perform(sel, with: [url])
                return
            }
        }
        UIApplication.shared.open(url)
    }

    /// Opens a local folder in Terminal.app via AppKit's NSWorkspace (dynamic bridge).
    static func openInTerminal(_ path: String) {
        guard localFolderExists(path) else { return }
        if let workspaceClass = NSClassFromString("NSWorkspace") as? NSObject.Type,
           let workspace = workspaceClass.perform(NSSelectorFromString("sharedWorkspace"))?.takeUnretainedValue() as? NSObject {
            let sel = NSSelectorFromString("openFile:withApplication:")
            if workspace.responds(to: sel) {
                workspace.perform(sel, with: path, with: "Terminal")
                return
            }
        }
        UIApplication.shared.open(URL(fileURLWithPath: path, isDirectory: true))
    }
}
#endif

// Install on a presentation root, not as an overlay over the composer's controls.
struct WaitingPresentation: ViewModifier {
    /// Optional: a presentation that lost its environment shows no bar instead of crashing.
    @Environment(Machines.self) private var machines: Machines?
    @Environment(\.textSizing) private var textSizing
    var sessionId: String? = nil
    var presented = false
    var onDismiss: (() -> Void)? = nil
    @State private var review: WaitingRequest?
    @State private var showInbox = false
    @State private var inboxPath: [String] = []

    func body(content: Content) -> some View {
        content
            .safeAreaInset(edge: .bottom, spacing: 0) {
                if let machines { bar(machines) }
            }
            .sheet(item: $review, onDismiss: onDismiss) { item in
                NavigationStack {
                    SessionDetailView(sessionId: item.session.id)
                        .environment(item.connection)
                        .toolbar {
                            ToolbarItem(placement: .cancellationAction) {
                                Button("Close") { review = nil }
                            }
                        }
                }
                .carrying(machines)
                .carryingTextSize(textSizing)
            }
            .sheet(isPresented: $showInbox, onDismiss: onDismiss) {
                NavigationStack(path: $inboxPath) {
                    InboxView(open: { inboxPath.append($0) })
                    .navigationDestination(for: String.self) { id in
                        SessionDetailView(sessionId: id)
                            .environment(machines?.connection(for: id))
                    }
                    .toolbar {
                        ToolbarItem(placement: .cancellationAction) {
                            Button("Close") { showInbox = false }
                        }
                    }
                }
                .carrying(machines)
                .carryingTextSize(textSizing)
            }
    }

    private func bar(_ machines: Machines) -> some View {
        WaitingBar(showingSession: sessionId, review: { item in
            review = item
        }, open: { item in
            if presented {
                review = item
            } else {
                machines.request(item.session.id, on: item.connection)
            }
        }, inbox: { inboxPath = []; showInbox = true })
    }
}

extension View {
    func waitingPresentation(sessionId: String? = nil, presented: Bool = false, onDismiss: (() -> Void)? = nil) -> some View {
        modifier(WaitingPresentation(sessionId: sessionId, presented: presented, onDismiss: onDismiss))
    }
}
