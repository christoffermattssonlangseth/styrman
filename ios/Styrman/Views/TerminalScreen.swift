// Your own terminal: a login shell on one of your machines, opened from the app.
// Not an agent session (it isn't shared and isn't in the session list); the Mac
// draws it with the same frames as an agent's live terminal, and the app draws
// them with SwiftTerm. A row of keys the phone's keyboard lacks sits under it.

import SwiftTerm
import SwiftUI
import UIKit

/// Where a new terminal opens.
enum TerminalPlace: Equatable {
    /// In a session's folder ("Open terminal here").
    case session(id: String, folder: String?)
    /// In the machine's home folder.
    case home
    case folder(String, reuseExcept: [String]? = nil)
    /// One already open.
    case open(ShellInfo)
}

/// A key the phone's keyboard doesn't have (or hides).
enum TerminalKey: String, CaseIterable, Identifiable {
    case esc, tab, ctrl, left, up, down, right, pipe, tilde, slash

    var id: String { rawValue }

    var label: String {
        switch self {
        case .esc: "esc"
        case .tab: "tab"
        case .ctrl: "ctrl"
        case .left: "←"
        case .up: "↑"
        case .down: "↓"
        case .right: "→"
        case .pipe: "|"
        case .tilde: "~"
        case .slash: "/"
        }
    }

    var accessibilityName: String {
        switch self {
        case .esc: "Escape"
        case .tab: "Tab"
        case .ctrl: "Control"
        case .left: "Left arrow"
        case .up: "Up arrow"
        case .down: "Down arrow"
        case .right: "Right arrow"
        case .pipe: "Pipe"
        case .tilde: "Tilde"
        case .slash: "Slash"
        }
    }

    /// The bytes it sends. Arrows follow the terminal's cursor-key mode (vim, less);
    /// with Control held, a character key sends its control code.
    func bytes(applicationCursor: Bool, control: Bool) -> [UInt8] {
        let csi: [UInt8] = applicationCursor ? [0x1B, 0x4F] : [0x1B, 0x5B]
        switch self {
        case .esc: return [0x1B]
        case .tab: return [0x09]
        case .ctrl: return []
        case .up: return csi + [0x41]
        case .down: return csi + [0x42]
        case .right: return csi + [0x43]
        case .left: return csi + [0x44]
        case .pipe: return control ? [0x1C] : Array("|".utf8)
        case .tilde: return control ? [0x1E] : Array("~".utf8)
        case .slash: return control ? [0x1F] : Array("/".utf8)
        }
    }
}

/// Lets the key row and the toolbar reach the terminal view.
@MainActor @Observable final class TerminalHandle {
    @ObservationIgnored weak var view: TerminalView?
    /// Control is held for the next key (from the row or the keyboard).
    var control = false {
        didSet { view?.controlModifier = control }
    }

    func press(_ key: TerminalKey) {
        guard let view else { return }
        if key == .ctrl {
            control.toggle()
            return
        }
        let bytes = key.bytes(applicationCursor: view.getTerminal().applicationCursor, control: control)
        if control { control = false }
        view.send(data: bytes[...])
    }

    func paste() { view?.paste(nil) }

    /// The selection if there is one, else the whole screen.
    func copy() {
        guard let view else { return }
        if let text = view.getSelection(), !text.isEmpty {
            UIPasteboard.general.string = text
            return
        }
        let t = view.getTerminal()
        let text = t.getText(start: Position(col: 0, row: 0), end: Position(col: t.cols, row: t.rows - 1))
        UIPasteboard.general.string = text.trimmingCharacters(in: .whitespacesAndNewlines)
    }

    func focus() { _ = view?.becomeFirstResponder() }
}

/// SwiftTerm's view, with Copy filled in (its own is empty on iOS) and without its
/// own key bar (`TerminalKeyRow` stands in, on the phone and the Mac alike).
final class OwnTerminalView: TerminalView {
    var autofocus = false
    override func didMoveToWindow() {
        super.didMoveToWindow()
        if autofocus, window != nil {
            DispatchQueue.main.async { [weak self] in _ = self?.becomeFirstResponder() }
        }
    }

    override func copy(_ sender: Any?) {
        if let text = getSelection(), !text.isEmpty { UIPasteboard.general.string = text }
        selectNone()
    }
}

/// The terminal itself: frames from the machine in, keystrokes and size out.
struct OwnTerminal: UIViewRepresentable {
    let connection: DaemonConnection
    let shellId: String
    let handle: TerminalHandle
    let fontSize: CGFloat
    /// Snapshots: draw this ANSI text instead of listening to the machine.
    var fixtureScreen: String?
    @Environment(\.colorScheme) private var colorScheme

    func makeCoordinator() -> Coordinator {
        Coordinator(connection: connection, shellId: shellId, handle: handle, live: fixtureScreen == nil)
    }

    func makeUIView(context: Context) -> OwnTerminalView {
        let view = OwnTerminalView(frame: .zero, font: Self.font(fontSize))
        #if targetEnvironment(macCatalyst)
        view.autofocus = fixtureScreen == nil
        #endif
        view.inputAccessoryView = nil
        view.terminalDelegate = context.coordinator
        view.optionAsMetaKey = true
        view.accessibilityLabel = "Terminal"
        Self.paint(view, colorScheme)
        handle.view = view
        if let fixtureScreen {
            view.feed(text: fixtureScreen)
        } else {
            context.coordinator.attach(view)
        }
        return view
    }

    func updateUIView(_ view: OwnTerminalView, context: Context) {
        if view.font.pointSize != fontSize { view.font = Self.font(fontSize) }
        Self.paint(view, colorScheme)
    }

    static func dismantleUIView(_ view: OwnTerminalView, coordinator: Coordinator) {
        coordinator.detach()
    }

    private static func font(_ size: CGFloat) -> UIFont {
        UIFont.monospacedSystemFont(ofSize: size, weight: .regular)
    }

    /// The app's canvas and ink, light or dark.
    private static func paint(_ view: TerminalView, _ scheme: ColorScheme) {
        let traits = UITraitCollection(userInterfaceStyle: scheme == .dark ? .dark : .light)
        let back = UIColor(Theme.canvas).resolvedColor(with: traits)
        let ink = UIColor(Theme.textPrimary).resolvedColor(with: traits)
        guard view.nativeBackgroundColor != back || view.nativeForegroundColor != ink else { return }
        view.nativeBackgroundColor = back
        view.nativeForegroundColor = ink
        view.caretColor = ink
        view.backgroundColor = back
    }

    @MainActor final class Coordinator: NSObject, TerminalViewDelegate {
        let connection: DaemonConnection
        let shellId: String
        let handle: TerminalHandle
        let live: Bool
        private weak var view: TerminalView?
        /// A whole screen arrived: changes can be drawn on it.
        private var hasFull = false
        private var size: (cols: Int, rows: Int)?
        private var controlReset: NSObjectProtocol?

        init(connection: DaemonConnection, shellId: String, handle: TerminalHandle, live: Bool) {
            self.connection = connection
            self.shellId = shellId
            self.handle = handle
            self.live = live
        }

        func attach(_ view: TerminalView) {
            self.view = view
            connection.setShellSink(shellId) { [weak self] data, full in
                self?.feed(data, full: full)
            }
            // Control from the keyboard's next key resets it; the row shows that.
            controlReset = NotificationCenter.default.addObserver(
                forName: .terminalViewControlModifierReset, object: view, queue: .main
            ) { [weak self] _ in
                MainActor.assumeIsolated { self?.handle.control = false }
            }
        }

        func detach() {
            if live { connection.setShellSink(shellId, nil) }
            if let controlReset { NotificationCenter.default.removeObserver(controlReset) }
        }

        private func feed(_ data: Data, full: Bool) {
            guard let view else { return }
            if full {
                hasFull = true
                view.feed(byteArray: [0x1B, 0x63][...]) // RIS: start from a clean screen
            } else if !hasFull {
                return
            }
            view.feed(byteArray: ArraySlice(data))
        }

        // MARK: TerminalViewDelegate

        nonisolated func sizeChanged(source: TerminalView, newCols: Int, newRows: Int) {
            MainActor.assumeIsolated {
                guard live, newCols > 0, newRows > 0, size.map({ $0 != (newCols, newRows) }) ?? true else { return }
                size = (newCols, newRows)
                connection.shellResize(shellId, cols: newCols, rows: newRows)
            }
        }

        nonisolated func send(source: TerminalView, data: ArraySlice<UInt8>) {
            let bytes = Data(data)
            MainActor.assumeIsolated {
                guard live else { return }
                connection.shellInput(shellId, bytes)
            }
        }

        nonisolated func setTerminalTitle(source: TerminalView, title: String) {}
        nonisolated func hostCurrentDirectoryUpdate(source: TerminalView, directory: String?) {}
        nonisolated func scrolled(source: TerminalView, position: Double) {}
        nonisolated func requestOpenLink(source: TerminalView, link: String, params: [String: String]) {
            if let url = URL(string: link), ["http", "https"].contains(url.scheme) {
                MainActor.assumeIsolated { UIApplication.shared.open(url) }
            }
        }
        nonisolated func bell(source: TerminalView) {}
        nonisolated func clipboardRead(source: TerminalView) -> Data? { nil }
        nonisolated func iTermContent(source: TerminalView, content: ArraySlice<UInt8>) {}
        nonisolated func clipboardCopy(source: TerminalView, content: Data) {
            if let text = String(data: content, encoding: .utf8) {
                MainActor.assumeIsolated { UIPasteboard.general.string = text }
            }
        }
        nonisolated func rangeChanged(source: TerminalView, startY: Int, endY: Int) {}
    }
}

/// esc, tab, ctrl, the arrows, |, ~ and /, plus paste: under the terminal.
struct TerminalKeyRow: View {
    let handle: TerminalHandle

    var body: some View {
        ScrollView(.horizontal, showsIndicators: false) {
            HStack(spacing: Theme.Spacing.xs) {
                ForEach(TerminalKey.allCases) { key in
                    Button { handle.press(key) } label: {
                        Text(key.label)
                            .font(.system(.subheadline, design: .monospaced).weight(.medium))
                            .frame(minWidth: 34, minHeight: 34)
                            .padding(.horizontal, 4)
                            .foregroundStyle(key == .ctrl && handle.control ? Theme.onSolid : Theme.textPrimary)
                            .background(key == .ctrl && handle.control ? Theme.solid : Theme.bubble,
                                        in: RoundedRectangle(cornerRadius: 7, style: .continuous))
                    }
                    .buttonStyle(.plain)
                    .accessibilityLabel(key.accessibilityName)
                    .accessibilityAddTraits(key == .ctrl && handle.control ? .isSelected : [])
                }
                Button { handle.paste() } label: {
                    Image(systemName: "doc.on.clipboard")
                        .font(.subheadline.weight(.medium))
                        .frame(minWidth: 34, minHeight: 34)
                        .padding(.horizontal, 4)
                        .foregroundStyle(Theme.textPrimary)
                        .background(Theme.bubble, in: RoundedRectangle(cornerRadius: 7, style: .continuous))
                }
                .buttonStyle(.plain)
                .accessibilityLabel("Paste")
            }
            .padding(.horizontal, Theme.Spacing.sm)
            .padding(.vertical, 6)
        }
        .background(Theme.surface)
        .overlay(alignment: .top) { Rectangle().fill(Theme.hairline).frame(height: 0.5) }
    }
}

/// A terminal of your own, full screen: opening, open, or closed.
struct TerminalScreen: View {
    @Environment(DaemonConnection.self) private var connection
    @Environment(\.dismiss) private var dismiss
    let place: TerminalPlace
    /// Snapshots: show this screen for this terminal without a machine.
    var fixture: (shell: ShellInfo, screen: String)?

    var embedded = false
    /// Typed into the new shell once it opens (a bracketed paste: never run
    /// until the user presses Return).
    var initialInput: String? = nil
    var onOpened: ((ShellInfo) -> Void)? = nil
    var focusGeneration = 0
    #if targetEnvironment(macCatalyst)
    var terminalModel: ShortcutTerminals? = nil
    #endif

    @State private var shell: ShellInfo?
    @State private var handle = TerminalHandle()
    @State private var confirmClose = false
    @ScaledMetric(relativeTo: .body) private var fontSize: CGFloat = Self.baseFontSize

    private static var baseFontSize: CGFloat {
        #if targetEnvironment(macCatalyst)
        13
        #else
        12
        #endif
    }

    var body: some View {
        VStack(spacing: 0) {
            content
        }
        .background(Theme.canvas)
        .navigationTitle(title)
        .navigationBarTitleDisplayMode(.inline)
        .toolbar { if !embedded { toolbar } }
        .confirmationDialog("Close this terminal?", isPresented: $confirmClose, titleVisibility: .visible) {
            Button("Close terminal", role: .destructive) {
                if let shell { connection.closeShell(shell.id) }
                dismiss()
            }
        } message: {
            Text("Its shell and anything running in it stop.")
        }
        .onAppear(perform: start)
        .onChange(of: connection.state) { _, state in
            if state == .connected, embedded, shell == nil { start() }
        }
        .onChange(of: connection.openedShell, initial: embedded) { _, opened in
            if shell == nil, let opened {
                shell = opened
                onOpened?(opened)
                connection.takeOpenedShell()
                typeInitialInput(into: opened.id)
            }
        }
    }

    @ViewBuilder private var content: some View {
        if let fixture {
            terminal(fixture.shell, screen: fixture.screen)
        } else if let shell {
            if let code = connection.closedShells[shell.id] {
                closed(code)
            } else {
                terminal(shell, screen: nil)
            }
        } else if let error = connection.shellError {
            ContentUnavailableView {
                Label("Couldn't open a terminal", systemImage: "terminal")
            } description: {
                Text(error)
            } actions: {
                Button("Try again", action: start)
            }
        } else {
            ProgressView("Opening a terminal on \(connection.host)…")
                .frame(maxWidth: .infinity, maxHeight: .infinity)
        }
    }

    private func terminal(_ shell: ShellInfo, screen: String?) -> some View {
        VStack(spacing: 0) {
            OwnTerminal(connection: connection, shellId: shell.id, handle: handle,
                        fontSize: fontSize, fixtureScreen: screen)
                .padding(.horizontal, 4)
                .onChange(of: focusGeneration) { _, _ in handle.focus() }
                .onAppear {
                    #if DEBUG
                    // Screenshots (simulator): STYR_NO_KEYBOARD=1 leaves the keyboard down.
                    if ProcessInfo.processInfo.environment["STYR_NO_KEYBOARD"] == "1" { return }
                    #endif
                    if screen == nil {
                        Task { @MainActor in
                            await Task.yield()
                            handle.focus()
                            #if targetEnvironment(macCatalyst)
                            terminalModel?.selectedView = handle.view
                            #endif
                        }
                    }
                }
            if !embedded { TerminalKeyRow(handle: handle) }
        }
    }

    private func closed(_ code: Int?) -> some View {
        ContentUnavailableView {
            Label("Terminal closed", systemImage: "terminal")
        } description: {
            Text(code.map { $0 == 0 ? "The shell exited." : "The shell exited with status \($0)." }
                 ?? "The shell was closed.")
        } actions: {
            Button("Open a new one") {
                let cwd = shell?.cwd
                shell = nil
                connection.openShell(cwd: cwd)
            }
        }
    }

    @ToolbarContentBuilder private var toolbar: some ToolbarContent {
        ToolbarItem(placement: .cancellationAction) {
            Button("Done") { dismiss() }
                .help("Leave it running; reopen it from Terminals")
        }
        ToolbarItemGroup(placement: .primaryAction) {
            Button { handle.copy() } label: { Label("Copy", systemImage: "doc.on.doc") }
                .help("Copy the selection, or the whole screen")
                .disabled(shell == nil && fixture == nil)
            Button(role: .destructive) { confirmClose = true } label: {
                Label("Close terminal", systemImage: "xmark.circle")
            }
            .help("Close this terminal")
            .disabled(fixture == nil && (shell == nil || connection.closedShells[shell?.id ?? ""] != nil))
        }
    }

    private var title: String {
        guard let info = fixture?.shell ?? shell else { return "Terminal" }
        let folder = (info.cwd as NSString).lastPathComponent
        return "\(info.name) — \(folder.isEmpty ? info.cwd : folder)"
    }

    private func typeInitialInput(into id: String) {
        guard let text = initialInput?.trimmingCharacters(in: .whitespacesAndNewlines), !text.isEmpty else { return }
        // Bracketed paste: the shell puts it on the command line without running it.
        let paste = "\u{1b}[200~" + text + "\u{1b}[201~"
        Task { @MainActor in
            try? await Task.sleep(for: .milliseconds(600)) // let the prompt draw first
            connection.shellInput(id, Data(paste.utf8))
        }
    }

    private func start() {
        guard fixture == nil, shell == nil else { return }
        if embedded, case .folder = place, connection.openedShell != nil { return }
        if embedded, connection.state != .connected { return }
        switch place {
        case .open(let info): shell = info; onOpened?(info)
        case .session(let id, _): connection.openShell(session: id)
        case .home: connection.openShell(cwd: "~")
        case .folder(let path, let reuseExcept): connection.openShell(cwd: path, reuseExcept: reuseExcept)
        }
    }
}

/// "Terminal" on the phone's ⋯ and in the Mac's sidebar: your machines, a new
/// terminal on each, and the ones still open.
struct TerminalsSheet: View {
    @Environment(Machines.self) private var machines
    @Environment(\.dismiss) private var dismiss
    @State private var showing: Showing?

    private struct Showing: Identifiable, Hashable {
        let id = UUID()
        let connection: DaemonConnection
        let place: TerminalPlace
        static func == (a: Showing, b: Showing) -> Bool { a.id == b.id }
        func hash(into h: inout Hasher) { h.combine(id) }
    }

    var body: some View {
        NavigationStack {
            List {
                ForEach(machines.all, id: \.credentials?.deviceId) { machine in
                    Section(machine.host.isEmpty ? "This machine" : machine.host) {
                        if machine.state != .connected {
                            Label("Not connected", systemImage: "wifi.slash")
                                .foregroundStyle(Theme.textSecondary)
                        } else if !machine.shellSupported {
                            Label("Only the owner can open a terminal here", systemImage: "lock")
                                .foregroundStyle(Theme.textSecondary)
                        } else {
                            Button {
                                showing = Showing(connection: machine, place: .home)
                            } label: {
                                Label("New terminal", systemImage: "plus.rectangle.on.rectangle")
                            }
                            ForEach(machine.shells) { shell in
                                Button {
                                    showing = Showing(connection: machine, place: .open(shell))
                                } label: {
                                    Label {
                                        Text("\(shell.name) — \((shell.cwd as NSString).lastPathComponent)")
                                        Text(shell.cwd).font(.caption).foregroundStyle(Theme.textSecondary)
                                    } icon: {
                                        Image(systemName: "terminal")
                                    }
                                }
                                .swipeActions {
                                    Button("Close", role: .destructive) { machine.closeShell(shell.id) }.tint(.red)
                                }
                                .contextMenu {
                                    Button("Close terminal", systemImage: "xmark.circle", role: .destructive) {
                                        machine.closeShell(shell.id)
                                    }
                                }
                            }
                        }
                    }
                }
            }
            .navigationTitle("Terminals")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) { Button("Done") { dismiss() } }
            }
            .navigationDestination(item: $showing) { s in
                TerminalScreen(place: s.place)
                    .environment(s.connection)
                    .navigationBarBackButtonHidden(false)
            }
        }
    }
}

#if targetEnvironment(macCatalyst)
/// A group of personal terminal tabs, independent of the agent editor tabs.
@MainActor @Observable final class ShortcutTerminals {
    struct Tab: Identifiable {
        let id = UUID()
        let connection: DaemonConnection
        var place: TerminalPlace
        var folder: String
        var shell: ShellInfo? {
            if case .open(let info) = place { return info }
            return nil
        }
    }
    var tabs: [Tab] = []
    var selected: UUID?
    var focusGeneration = 0
    var focused: Bool {
        guard let view = selectedView else { return false }
        return view.isFirstResponder
    }
    @ObservationIgnored weak var selectedView: TerminalView?

    func open(on connection: DaemonConnection, folder: String, forceNew: Bool) {
        guard !connection.openingShell else { return }
        if !forceNew, let existing = tabs.last(where: {
            $0.connection === connection && $0.folder == folder &&
            ($0.shell.map { connection.closedShells[$0.id] == nil } ?? true)
        }) {
            select(existing)
        } else {
            let excluded = Set(tabs.compactMap { $0.shell?.id })
            let reuseExcept = connection.reuseExclusions(forceNew: forceNew, excluding: excluded)
            let tab = Tab(connection: connection, place: .folder(folder, reuseExcept: reuseExcept), folder: folder)
            tabs.append(tab)
            select(tab)
        }
        focusGeneration += 1
    }

    func select(_ tab: Tab) {
        selected = tab.id
        if let shell = tab.shell { tab.connection.lastTerminalFolder = shell.cwd }
    }

    func opened(_ shell: ShellInfo, tab id: UUID) {
        guard let index = tabs.firstIndex(where: { $0.id == id }) else { return }
        tabs[index].place = .open(shell)
        tabs[index].folder = shell.cwd
        tabs[index].connection.lastTerminalFolder = shell.cwd
    }
}

struct ShortcutTerminalTabs: View {
    let model: ShortcutTerminals
    let hide: () -> Void

    var body: some View {
        VStack(spacing: 0) {
            HStack(spacing: 8) {
                ForEach(model.tabs) { tab in
                    HStack(spacing: 4) {
                        Button {
                            model.select(tab)
                            model.focusGeneration += 1
                        } label: {
                            Text((tab.folder as NSString).lastPathComponent)
                                .fontWeight(model.selected == tab.id ? .semibold : .regular)
                        }
                        Button {
                            model.tabs.removeAll { $0.id == tab.id }
                            if model.selected == tab.id {
                                model.selected = model.tabs.last?.id
                            }
                            if model.tabs.isEmpty { hide() }
                        } label: { Image(systemName: "xmark") }
                        .help("Remove tab (leave shell running)")
                        .disabled(tab.connection.openingShell)
                    }.buttonStyle(.plain)
                    .disabled(model.tabs.contains { $0.connection.openingShell })
                }
                Spacer()
                Button("New terminal", systemImage: "plus") {
                    if let tab = model.tabs.first(where: { $0.id == model.selected }) {
                        model.open(on: tab.connection, folder: tab.folder, forceNew: true)
                    }
                }.labelStyle(.iconOnly)
                Button("Hide terminal", systemImage: "xmark", action: hide).labelStyle(.iconOnly)
            }.padding(6)
            Divider()
            if let tab = model.tabs.first(where: { $0.id == model.selected }) {
                TerminalScreen(place: tab.place, embedded: true,
                               onOpened: { model.opened($0, tab: tab.id) },
                               focusGeneration: model.focusGeneration,
                               terminalModel: model)
                    .environment(tab.connection)
                    .id(tab.id)
            }
        }
    }
}
#endif
