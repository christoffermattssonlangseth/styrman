// The agent's terminal, live: the Mac sends what its terminal draws (colours, cursor,
// menus) and the app draws it with a real terminal emulator (SwiftTerm). What you
// type goes straight to the agent, and while it's open the agent's terminal takes
// this view's size. Sessions whose wrapper predates this send plain text instead
// (TerminalSheet shows that with the key pad).

import SwiftTerm
import SwiftUI
import UIKit

struct LiveTerminal: UIViewRepresentable {
    @Environment(DaemonConnection.self) private var connection
    let sessionId: String
    let fontSize: CGFloat

    func makeCoordinator() -> Coordinator {
        Coordinator(connection: connection, sessionId: sessionId)
    }

    func makeUIView(context: Context) -> TerminalView {
        let view = TerminalView(frame: .zero, font: Self.font(fontSize))
        view.terminalDelegate = context.coordinator
        view.nativeBackgroundColor = UIColor(red: 0.07, green: 0.07, blue: 0.08, alpha: 1)
        view.nativeForegroundColor = UIColor(white: 0.9, alpha: 1)
        view.optionAsMetaKey = true
        context.coordinator.attach(view)
        return view
    }

    func updateUIView(_ view: TerminalView, context: Context) {
        if view.font.pointSize != fontSize { view.font = Self.font(fontSize) }
    }

    static func dismantleUIView(_ view: TerminalView, coordinator: Coordinator) {
        coordinator.detach()
    }

    private static func font(_ size: CGFloat) -> UIFont {
        UIFont.monospacedSystemFont(ofSize: size, weight: .regular)
    }

    @MainActor final class Coordinator: NSObject, TerminalViewDelegate {
        let connection: DaemonConnection
        let sessionId: String
        private weak var view: TerminalView?
        /// A whole screen arrived since the view opened: changes can be drawn on it.
        private var hasFull = false
        private var size: (cols: Int, rows: Int)?

        init(connection: DaemonConnection, sessionId: String) {
            self.connection = connection
            self.sessionId = sessionId
        }

        func attach(_ view: TerminalView) {
            self.view = view
            connection.setTerminalSink(sessionId) { [weak self] data, full in
                self?.feed(data, full: full)
            }
        }

        /// Gives the terminal back to the Mac's window.
        func detach() {
            connection.setTerminalSink(sessionId, nil)
            connection.terminalResize(sessionId, cols: 0, rows: 0)
        }

        private func feed(_ data: Data, full: Bool) {
            guard let view else { return }
            if full {
                hasFull = true
                // A whole screen: start from a clean terminal (RIS), then draw it.
                view.feed(byteArray: [0x1B, 0x63][...])
            } else if !hasFull {
                return
            }
            view.feed(byteArray: ArraySlice(data))
        }

        // MARK: TerminalViewDelegate

        nonisolated func sizeChanged(source: TerminalView, newCols: Int, newRows: Int) {
            MainActor.assumeIsolated {
                guard newCols > 0, newRows > 0, size.map({ $0 != (newCols, newRows) }) ?? true else { return }
                size = (newCols, newRows)
                connection.terminalResize(sessionId, cols: newCols, rows: newRows)
            }
        }

        nonisolated func send(source: TerminalView, data: ArraySlice<UInt8>) {
            let bytes = Data(data)
            MainActor.assumeIsolated { connection.terminalInput(sessionId, bytes) }
        }

        nonisolated func setTerminalTitle(source: TerminalView, title: String) {}
        nonisolated func hostCurrentDirectoryUpdate(source: TerminalView, directory: String?) {}
        nonisolated func scrolled(source: TerminalView, position: Double) {}
        nonisolated func requestOpenLink(source: TerminalView, link: String, params: [String: String]) {}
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
