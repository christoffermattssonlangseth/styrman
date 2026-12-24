// The "This looks wrong" sheet, its menu button, and how conversation rows say they
// are in view.

import SwiftUI

/// The menu item.
struct LooksWrongButton: View {
    var body: some View {
        Button { LooksWrong.shared.report(afterMenu: true) } label: {
            Label("This looks wrong", systemImage: "exclamationmark.bubble")
        }
    }
}

/// Keeps `ScreenItems` to the conversation rows in view. It changes no state the
/// row is drawn from, so scrolling redraws nothing.
struct OnScreenItem: ViewModifier {
    let session: String
    let ids: [String]
    private final class Row {
        let token = UUID()
        var visible = false
    }
    @State private var row = Row()

    func body(content: Content) -> some View {
        content
            .onScrollVisibilityChange(threshold: 0.01) { visible in
                row.visible = visible
                update(ids)
            }
            .onChange(of: ids) { _, ids in update(ids) }
            .onDisappear {
                row.visible = false
                ScreenItems.shared.hide(row.token)
            }
    }

    private func update(_ ids: [String]) {
        if row.visible {
            ScreenItems.shared.show(row.token, session: session, ids: ids)
        } else {
            ScreenItems.shared.hide(row.token)
        }
    }
}

/// Says which window a conversation is in, so a report pictures and sends one window.
struct LooksWrongPlace: UIViewRepresentable {
    let conversation: UUID

    final class Probe: UIView {
        var conversation = UUID()
        override func didMoveToWindow() {
            super.didMoveToWindow()
            ScreenItems.shared.place(conversation, in: window)
        }
    }

    func makeUIView(context: Context) -> Probe {
        let probe = Probe()
        probe.conversation = conversation
        probe.isUserInteractionEnabled = false
        return probe
    }

    func updateUIView(_ probe: Probe, context: Context) {}
}

struct LooksWrongView: View {
    let capture: LooksWrongCapture
    let machines: Machines
    let close: () -> Void

    private enum Step: Equatable {
        case writing, sending
        case saved(String)
    }

    @State private var step = Step.writing
    @State private var note = ""
    @State private var beforeDictation = ""
    @State private var dictation = Dictation()
    @State private var earlier: [LooksWrongList.Entry] = []
    @State private var fixing: String?
    @State private var fixes: [String: LooksWrongFix] = [:]
    @State private var error: String?
    /// Off each time: a screenshot goes to the agent's provider only when asked.
    @State private var shareScreenshot = false

    private var connection: DaemonConnection { capture.connection }
    private var destination: String { connection.credentials?.host ?? "your Mac" }

    var body: some View {
        NavigationStack {
            Form {
                Section {
                    if let screenshot = capture.screenshot {
                        Image(uiImage: screenshot)
                            .resizable().scaledToFit()
                            .frame(maxWidth: .infinity, maxHeight: 220)
                            .accessibilityLabel("Screenshot")
                    }
                    if case .saved(let id) = step {
                        Label("Saved on your Mac", systemImage: "checkmark.circle")
                        fixControl(id, started: nil)
                    } else {
                        HStack(alignment: .top) {
                            TextField("What looks wrong? (optional)", text: $note, axis: .vertical)
                                .lineLimit(2...5)
                            Button {
                                if !dictation.isListening {
                                    beforeDictation = note.isEmpty || note.hasSuffix(" ") ? note : note + " "
                                }
                                Task { await dictation.toggle() }
                            } label: {
                                Image(systemName: dictation.isListening ? "stop.circle.fill" : "mic")
                            }
                            .buttonStyle(.borderless)
                            .accessibilityLabel(dictation.isListening ? "Stop dictation" : "Dictate")
                        }
                        Button(step == .sending ? "Sending…" : "Send to \(destination)") { send() }
                            .disabled(step == .sending)
                    }
                    if let error { Text(error).foregroundStyle(Theme.error).font(.footnote) }
                } footer: {
                    Text("The screenshot, the items on screen, the app's build and recent connection events are kept on \(destination). Fix it gives the helper the text; the screenshot only if you turn that on.")
                }
                Section {
                    Toggle("Let the helper see the screenshot", isOn: $shareScreenshot)
                } footer: {
                    Text("This sends the picture to the agent's provider.")
                }
                if !earlier.isEmpty {
                    Section("Earlier reports") {
                        ForEach(earlier) { entry in
                            VStack(alignment: .leading, spacing: 4) {
                                Text(entry.note.flatMap { $0.isEmpty ? nil : $0 } ?? "No words")
                                    .lineLimit(2)
                                if let ms = entry.createdMs {
                                    Text(Date(timeIntervalSince1970: Double(ms) / 1000), format: .dateTime.day().month().hour().minute())
                                        .font(.caption).foregroundStyle(.secondary)
                                }
                                fixControl(entry.id, started: entry.fixSession)
                            }
                        }
                    }
                }
            }
            .navigationTitle("This looks wrong")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button(step == .writing || step == .sending ? "Cancel" : "Done", action: close)
                }
            }
        }
        .task { earlier = (try? await connection.looksWrongReports()) ?? [] }
        .onChange(of: dictation.transcript) { _, transcript in
            if !transcript.isEmpty { note = beforeDictation + transcript }
        }
        .onDisappear { dictation.stop() }
    }

    @ViewBuilder
    private func fixControl(_ id: String, started: String?) -> some View {
        if let session = fixes[id]?.session ?? started {
            Button("Open the helper") {
                close()
                machines.requestedSession = session
            }
            .buttonStyle(.borderless)
        } else if fixes[id]?.queued == true {
            Text("The helper is queued: see Usage.").font(.footnote).foregroundStyle(.secondary)
        } else {
            Button(fixing == id ? "Starting a helper…" : "Fix it") { fix(id) }
                .buttonStyle(.borderless)
                .disabled(fixing != nil)
        }
    }

    private func send() {
        dictation.stop()
        step = .sending
        error = nil
        var report = capture.report
        report.note = note
        report.screenshot = capture.screenshot?.jpegData(compressionQuality: 0.7)?.base64EncodedString()
        Task {
            do {
                step = .saved(try await connection.saveLooksWrong(report))
            } catch {
                step = .writing
                self.error = error.localizedDescription
            }
        }
    }

    private func fix(_ id: String) {
        fixing = id
        error = nil
        Task {
            do {
                fixes[id] = try await connection.fixLooksWrong(id, shareScreenshot: shareScreenshot)
            } catch {
                self.error = error.localizedDescription
            }
            fixing = nil
        }
    }
}
