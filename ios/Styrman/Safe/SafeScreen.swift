// The safe screen: open requests, sessions, last reply and a message box, in plain
// system views. It must not use the app's heavy views, rich text or caches.

import SwiftUI

struct SafeScreen: View {
    @State private var model: SafeModel
    let onTryFullApp: () -> Void
    @Environment(\.scenePhase) private var scenePhase

    init(backend: SafeBackend = .forLaunch, onTryFullApp: @escaping () -> Void) {
        _model = State(initialValue: SafeModel(backend: backend))
        self.onTryFullApp = onTryFullApp
    }

    var body: some View {
        NavigationStack {
            List {
                if model.machines.isEmpty {
                    Text("No paired Mac. Try the full app to pair one.")
                }
                ForEach(model.machines) { machine in
                    if let problem = machine.problem {
                        Section { Text(problem).foregroundStyle(.red) }
                    }
                    ForEach(machine.sessions) { session in
                        ForEach(session.requests) { request in
                            SafeRequestSection(model: model, credentials: machine.credentials,
                                               session: session, request: request)
                        }
                    }
                    Section(model.machines.count > 1 ? "Sessions on \(machine.credentials.host)" : "Sessions") {
                        if !machine.loaded {
                            Text("Loading…").foregroundStyle(.secondary)
                        } else if machine.sessions.isEmpty && machine.problem == nil {
                            Text("No shared sessions.").foregroundStyle(.secondary)
                        }
                        ForEach(machine.sessions) { session in
                            // By value: the screen stays open if the row goes for a moment.
                            NavigationLink(value: SafeTarget(credentials: machine.credentials, session: session)) {
                                VStack(alignment: .leading) {
                                    Text(session.title).lineLimit(2)
                                    Text(session.statusText).font(.caption).foregroundStyle(.secondary)
                                }
                            }
                            .accessibilityIdentifier("safe-session")
                        }
                    }
                }
            }
            .navigationTitle("Safe mode")
            .navigationDestination(for: SafeTarget.self) { target in
                SafeSessionView(model: model, credentials: target.credentials,
                                session: model.session(target.session.id, on: target.credentials) ?? target.session)
            }
            .refreshable { await model.refresh() }
            .safeAreaInset(edge: .bottom) {
                Button("Try the full app", action: onTryFullApp)
                    .buttonStyle(.bordered)
                    .accessibilityIdentifier("safe-try-full")
                    .padding(8)
                    .frame(maxWidth: .infinity)
                    .background(.bar)
            }
        }
        .task(id: scenePhase == .background) {
            guard scenePhase != .background else { return }
            while !Task.isCancelled {
                await model.refresh()
                try? await Task.sleep(for: .seconds(4))
            }
        }
    }
}

private struct SafeTarget: Hashable {
    let credentials: Credentials
    let session: SafeSnapshot.Session

    static func == (a: Self, b: Self) -> Bool {
        a.credentials.deviceId == b.credentials.deviceId && a.session.id == b.session.id
    }

    func hash(into hasher: inout Hasher) {
        hasher.combine(credentials.deviceId)
        hasher.combine(session.id)
    }
}

private struct SafeRequestSection: View {
    let model: SafeModel
    let credentials: Credentials
    let session: SafeSnapshot.Session
    let request: SafeSnapshot.Request

    private var answers: SafeAnswers {
        get { model.answers[request.id] ?? SafeAnswers() }
        nonmutating set { model.answers[request.id] = newValue }
    }

    var body: some View {
        Section("Needs you: \(session.title)") {
            if let questions = request.questions, !questions.isEmpty {
                ForEach(Array(questions.enumerated()), id: \.offset) { i, question in
                    Text(verbatim: question.question)
                    ForEach(Array(question.options.enumerated()), id: \.offset) { j, choice in
                        Button {
                            answers.toggle(i, j, multi: question.multiSelect == true)
                        } label: {
                            HStack {
                                VStack(alignment: .leading) {
                                    Text(verbatim: choice.label)
                                    if let about = choice.description {
                                        Text(verbatim: about).font(.caption).foregroundStyle(.secondary)
                                    }
                                }
                                Spacer()
                                if answers.picked[i]?.contains(j) == true { Image(systemName: "checkmark") }
                            }
                        }
                    }
                    TextField("Your own answer", text: Binding(
                        get: { answers.typed[i] ?? "" },
                        set: { answers.typed[i] = $0 }), axis: .vertical)
                }
                Button("Send answer") {
                    if let option = answers.option(for: questions) { send(option) }
                }
                .disabled(answers.option(for: questions) == nil || busy)
                .accessibilityIdentifier("safe-answer")
            } else {
                Text(verbatim: request.text).font(.body.monospaced()).textSelection(.enabled)
                if let detail = request.detail {
                    DisclosureGroup("Details") {
                        Text(verbatim: detail).font(.caption.monospaced()).textSelection(.enabled)
                    }
                }
                if request.truncated == true {
                    Text("Too long to show here, so it can only be denied. Allow it on the Mac.")
                        .font(.caption)
                }
                if request.offered.isEmpty {
                    Text("Answer this one on the Mac.").foregroundStyle(.secondary)
                }
                ForEach(request.offered) { option in
                    Button(option.label, role: option.allows ? nil : .destructive) { send(option.id) }
                        .disabled(busy)
                        .accessibilityIdentifier(option.allows ? "safe-allow" : "safe-deny")
                }
            }
            if let failure = model.failures[request.id] {
                Text(failure).font(.caption).foregroundStyle(.red)
            }
        }
        // Each button its own tap target, not the whole row.
        .buttonStyle(.borderless)
    }

    private var busy: Bool { model.sending.contains(request.id) }

    private func send(_ option: String) {
        Task {
            await model.answer(credentials, session: session.id, request: request.id, option: option)
        }
    }
}

private struct SafeSessionView: View {
    let model: SafeModel
    let credentials: Credentials
    let session: SafeSnapshot.Session
    @State private var reply: String?
    @State private var problem: String?
    @State private var loading = true
    @State private var sending = false
    @State private var result: String?

    private var draft: String { model.drafts[session.id] ?? "" }

    var body: some View {
        List {
            Section { Text(session.statusText) }
            Section("Last reply") {
                if loading {
                    Text("Loading…").foregroundStyle(.secondary)
                } else if let problem {
                    Text(problem).foregroundStyle(.red)
                } else {
                    // `verbatim`: no Markdown, whatever the reply holds.
                    Text(verbatim: reply ?? "No reply yet.").textSelection(.enabled)
                }
            }
            Section("Message") {
                if session.acceptsPrompts {
                    TextField("Message", text: Binding(
                        get: { draft },
                        set: { model.drafts[session.id] = $0 }), axis: .vertical)
                        .accessibilityIdentifier("safe-message")
                    Button("Send") { Task { await send() } }
                        .disabled(sending || draft.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
                        .accessibilityIdentifier("safe-send")
                } else {
                    Text("This session can't take messages from the phone.").foregroundStyle(.secondary)
                }
                if let result { Text(result).font(.caption) }
            }
        }
        .navigationTitle(session.title)
        .navigationBarTitleDisplayMode(.inline)
        .task { await load() }
        .refreshable { await load() }
    }

    private func load() async {
        do {
            reply = try await model.backend.lastReply(credentials, session.id)
            problem = nil
        } catch {
            problem = error.localizedDescription
        }
        loading = false
    }

    private func send() async {
        sending = true
        defer { sending = false }
        result = nil
        do {
            try await model.backend.prompt(credentials, session.id, draft)
            model.drafts[session.id] = nil
            result = "Sent ✓"
        } catch {
            // The text stays in the box to try again.
            result = "Not sent: \(error.localizedDescription)"
        }
    }
}

extension SafeBackend {
    static var forLaunch: SafeBackend {
        #if DEBUG
        // UI tests (simulator): sample data, no Mac.
        if ProcessInfo.processInfo.environment["STYR_SAFE_SAMPLE"] == "1" { return .sample() }
        #endif
        return .live
    }

    #if DEBUG
    static func sample() -> SafeBackend {
        final class Answered: @unchecked Sendable { var done = false }
        let answered = Answered()
        return SafeBackend(
            machines: {
                [Credentials(wsURL: URL(string: "ws://sample.invalid/v1/ws")!, token: "", deviceId: "sample", host: "Sample Mac")]
            },
            snapshot: { _ in
                let requests = answered.done ? [] : [SafeSnapshot.Request(
                    id: "r1", text: "cargo test", detail: nil, truncated: nil,
                    options: [.init(id: "allow", kind: "allow_once", label: "Allow once"),
                              .init(id: "deny", kind: "reject_once", label: "Deny")],
                    questions: nil)]
                return SafeSnapshot(sessions: [.init(
                    id: "s1", agent: "Claude", repo: "sample-repo", name: nil,
                    status: answered.done ? "working" : "needs_approval",
                    acceptsPrompts: true, requests: requests)])
            },
            lastReply: { _, _ in "The **plain** last reply." },
            answer: { _, _, _, _ in answered.done = true },
            prompt: { _, _, _ in })
    }
    #endif
}
