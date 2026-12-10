import AppKit
import SwiftUI
import SwiftTerm

// Own login shells use the same authorized daemon transport as Catalyst.
@MainActor @Observable final class MacShellTabs {
    struct Tab: Identifiable {
        let id = UUID()
        let connection: DaemonConnection
        var folder: String
        var shell: ShellInfo?
        var reuseExcept: [String]?
    }
    var tabs: [Tab] = []
    var selected: UUID?
    @ObservationIgnored weak var terminal: TerminalView?
    var focused: Bool {
        guard let terminal else { return false }
        return terminal.window?.firstResponder === terminal
    }

    func open(connection: DaemonConnection, folder: String, force: Bool) {
        guard !connection.openingShell else { return }
        if !force, let tab = tabs.last(where: {
            $0.connection === connection && $0.folder == folder &&
            ($0.shell.map { connection.closedShells[$0.id] == nil } ?? true)
        }) {
            select(tab)
            terminal?.window?.makeFirstResponder(terminal)
            return
        }
        let excluded = Set(tabs.compactMap { $0.shell?.id })
        let reuseExcept = connection.reuseExclusions(forceNew: force, excluding: excluded)
        let tab = Tab(connection: connection, folder: folder, shell: nil, reuseExcept: reuseExcept)
        tabs.append(tab)
        select(tab)
    }

    func select(_ tab: Tab) {
        selected = tab.id
        if let shell = tab.shell { tab.connection.lastTerminalFolder = shell.cwd }
    }
}

struct MacShellSheet: View {
    let model: MacShellTabs
    let hide: () -> Void
    let newSession: () -> Void

    var body: some View {
        VStack(spacing: 0) {
            HStack {
                ForEach(model.tabs) { tab in
                    HStack(spacing: 4) {
                        Button((tab.folder as NSString).lastPathComponent) { model.select(tab) }
                            .buttonStyle(.bordered)
                            .tint(model.selected == tab.id ? .accentColor : .secondary)
                        Button {
                            model.tabs.removeAll { $0.id == tab.id }
                            if model.selected == tab.id { model.selected = model.tabs.last?.id }
                            if model.tabs.isEmpty { hide() }
                        } label: { Image(systemName: "xmark") }
                        .buttonStyle(.plain)
                        .help("Remove tab (leave shell running)")
                    }
                    .disabled(model.tabs.contains { $0.connection.openingShell })
                }
                Spacer()
                Button("New Terminal", systemImage: "plus") {
                    if let tab = model.tabs.first(where: { $0.id == model.selected }) {
                        model.open(connection: tab.connection, folder: tab.folder, force: true)
                    }
                }.keyboardShortcut("t").labelStyle(.iconOnly)
                Button("Hide Terminal", systemImage: "xmark", action: hide)
                    .keyboardShortcut("`", modifiers: .control).labelStyle(.iconOnly)
                Button("New Session", action: newSession).keyboardShortcut("n")
                    .opacity(0).frame(width: 0, height: 0).accessibilityHidden(true)
            }.padding(8)
            Divider()
            if let tab = model.tabs.first(where: { $0.id == model.selected }) {
                MacShellTab(model: model, tab: tab).id(tab.id)
            }
        }.frame(minWidth: 700, idealWidth: 860, minHeight: 400, idealHeight: 540)
    }
}

private struct MacShellTab: View {
    let model: MacShellTabs
    let tab: MacShellTabs.Tab
    var connection: DaemonConnection { tab.connection }

    var body: some View {
        Group {
            if let shell = tab.shell {
                if connection.closedShells[shell.id] != nil {
                    ContentUnavailableView {
                        Label("Terminal closed", systemImage: "terminal")
                    } actions: {
                        Button("New Terminal") { model.open(connection: connection, folder: tab.folder, force: true) }
                    }
                } else {
                    MacShellEmulator(connection: connection, shell: shell, model: model)
                }
            } else if let error = connection.shellError {
                ContentUnavailableView {
                    Label("Couldn't open terminal", systemImage: "terminal")
                } description: {
                    Text(error)
                } actions: {
                    Button("Try Again") { connection.openShell(cwd: tab.folder, reuseExcept: tab.reuseExcept) }
                }
            } else {
                ProgressView("Opening terminal…")
            }
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .task(id: connection.state) {
            if tab.shell == nil, connection.state == .connected, !connection.openingShell, connection.openedShell == nil {
                connection.openShell(cwd: tab.folder, reuseExcept: tab.reuseExcept)
            }
        }
        .onChange(of: connection.openedShell, initial: true) { _, shell in
            guard tab.shell == nil, let shell, let index = model.tabs.firstIndex(where: { $0.id == tab.id }) else { return }
            model.tabs[index].shell = shell
            model.tabs[index].folder = shell.cwd
            connection.lastTerminalFolder = shell.cwd
            connection.takeOpenedShell()
        }
    }
}

private struct MacShellEmulator: NSViewRepresentable {
    let connection: DaemonConnection
    let shell: ShellInfo
    let model: MacShellTabs

    func makeCoordinator() -> Coordinator { Coordinator(connection: connection, id: shell.id) }

    func makeNSView(context: Context) -> TerminalView {
        let view = FocusedShellView(frame: .zero, font: .monospacedSystemFont(ofSize: 13, weight: .regular))
        view.terminalDelegate = context.coordinator
        context.coordinator.attach(view)
        model.terminal = view
        return view
    }
    func updateNSView(_ view: TerminalView, context: Context) {}
    static func dismantleNSView(_ view: TerminalView, coordinator: Coordinator) {
        coordinator.connection.setShellSink(coordinator.id, nil)
    }

    @MainActor final class Coordinator: NSObject, TerminalViewDelegate {
        let connection: DaemonConnection
        let id: String
        private var full = false
        init(connection: DaemonConnection, id: String) {
            self.connection = connection
            self.id = id
        }
        func attach(_ view: TerminalView) {
            connection.setShellSink(id) { [weak self, weak view] data, whole in
                guard let self, let view else { return }
                if whole {
                    self.full = true
                    view.feed(byteArray: [0x1b, 0x63][...])
                }
                if self.full { view.feed(byteArray: ArraySlice(data)) }
            }
        }
        nonisolated func sizeChanged(source: TerminalView, newCols: Int, newRows: Int) {
            MainActor.assumeIsolated { connection.shellResize(id, cols: newCols, rows: newRows) }
        }
        nonisolated func send(source: TerminalView, data: ArraySlice<UInt8>) {
            let bytes = Data(data)
            MainActor.assumeIsolated { connection.shellInput(id, bytes) }
        }
        nonisolated func setTerminalTitle(source: TerminalView, title: String) {}
        nonisolated func hostCurrentDirectoryUpdate(source: TerminalView, directory: String?) {}
        nonisolated func scrolled(source: TerminalView, position: Double) {}
        nonisolated func bell(source: TerminalView) {}
        nonisolated func requestOpenLink(source: TerminalView, link: String, params: [String: String]) {}
        nonisolated func clipboardCopy(source: TerminalView, content: Data) {}
        nonisolated func clipboardRead(source: TerminalView) -> Data? { nil }
        nonisolated func iTermContent(source: TerminalView, content: ArraySlice<UInt8>) {}
        nonisolated func rangeChanged(source: TerminalView, startY: Int, endY: Int) {}
    }
}


private final class FocusedShellView: TerminalView {
    override func viewDidMoveToWindow() {
        super.viewDidMoveToWindow()
        DispatchQueue.main.async { [weak self] in
            guard let self else { return }
            window?.makeFirstResponder(self)
        }
    }
}
