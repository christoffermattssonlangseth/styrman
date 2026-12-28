// The watch's screens: what needs you, an approval (Allow / Deny, also by voice),
// a session (its short reply, a dictated message), and the one setting.

import SwiftUI

extension WatchItem {
    /// The agents' colours from the phone's dark theme (`Theme.Palette`).
    var agentColor: Color {
        let hex: UInt32 = switch agent.lowercased() {
        case "claude": 0xF0936B
        case "agy", "antigravity": 0x7AA7FF
        case "codex": 0x4CC79A
        default: 0xA6A9B0
        }
        return Color(red: Double((hex >> 16) & 0xFF) / 255, green: Double((hex >> 8) & 0xFF) / 255,
                     blue: Double(hex & 0xFF) / 255)
    }

    /// What is read aloud when it opens (with the setting on).
    var spoken: String {
        let what = String((text ?? line).prefix(300))
        switch kind {
        case .approval: return "\(agent) in \(repo) asks to run: \(what)"
        case .question: return "\(agent) in \(repo) asks: \(what)"
        case .yourTurn, .error: return ""
        }
    }
}

/// A session a dictated message can go to.
struct PromptTarget: Hashable, Identifiable {
    let machine: String
    let session: String
    let title: String
    let item: WatchItem
    var id: String { "\(machine)/\(session)" }

    init(_ item: WatchItem) {
        machine = item.machine
        session = item.session
        title = item.title
        self.item = item
    }
}

struct Dictation: Identifiable {
    let id = UUID()
    let text: String
}

/// The watch's own text input: dictation (or Scribble / keyboard, as the watch offers).
struct DictateButton: View {
    let title: String
    let onText: (String) -> Void

    var body: some View {
        TextFieldLink(prompt: Text(title)) {
            Label(title, systemImage: "mic.fill")
        } onSubmit: { said in
            let said = said.trimmingCharacters(in: .whitespacesAndNewlines)
            if !said.isEmpty { onText(said) }
        }
    }
}

struct ItemHeader: View {
    let item: WatchItem

    var body: some View {
        VStack(alignment: .leading, spacing: 2) {
            HStack(spacing: 4) {
                Circle().fill(item.agentColor).frame(width: 8, height: 8)
                Text("\(item.agent) · \(item.repo)").font(.caption2).foregroundStyle(.secondary).lineLimit(1)
            }
            Text(item.title).font(.headline).lineLimit(2)
        }
        .accessibilityElement(children: .combine)
    }
}

struct OutcomeText: View {
    let outcome: WatchReply.Outcome

    var body: some View {
        Text(outcome.summary)
            .font(.footnote.weight(.semibold))
            .foregroundStyle(good ? Color.green : Color.orange)
    }

    /// Done as asked; anything unsure or refused is in orange.
    private var good: Bool {
        switch outcome {
        case .answered, .sent, .listed, .reply, .closed: true
        case .unconfirmed, .unknown, .failed: false
        }
    }
}

// MARK: - What needs you

struct NeedsYouList: View {
    private let store = WatchStore.shared
    @State private var dictated: Dictation?

    private var targets: [PromptTarget] {
        var seen = Set<String>()
        return (store.payload?.items ?? []).filter(\.acceptsPrompts).map(PromptTarget.init)
            .filter { seen.insert($0.id).inserted }
    }

    var body: some View {
        NavigationStack {
            content
                .navigationTitle("Styrman")
                .navigationDestination(for: WatchItem.self) { item in
                    switch item.kind {
                    case .approval, .question: ApprovalView(item: item)
                    case .yourTurn, .error: SessionView(item: item)
                    }
                }
                .toolbar {
                    ToolbarItem(placement: .topBarLeading) {
                        NavigationLink { WatchSettingsView() } label: {
                            Image(systemName: "gearshape").accessibilityLabel("Settings")
                        }
                    }
                    ToolbarItem(placement: .topBarTrailing) {
                        DictateButton(title: "Message") { dictated = Dictation(text: $0) }
                            .labelStyle(.iconOnly)
                            .disabled(targets.isEmpty)
                    }
                }
        }
        .sheet(item: $dictated) { ConfirmPrompt(text: $0.text, targets: targets) }
        .sheet(item: Binding(get: { store.notificationAnswer }, set: { store.notificationAnswer = $0 })) {
            NotificationAnswerView(answer: $0)
        }
        .task { await store.refresh() }
    }

    @ViewBuilder private var content: some View {
        if let payload = store.payload, !payload.items.isEmpty {
            List {
                if let note = note(payload) {
                    Text(note).font(.caption2).foregroundStyle(.secondary).listRowBackground(Color.clear)
                }
                ForEach(payload.items) { item in
                    NavigationLink(value: item) { Row(item: item) }
                }
                if payload.more > 0 {
                    Text("\(payload.more) more on your iPhone").font(.caption2).foregroundStyle(.secondary)
                }
            }
            .refreshable { await store.refresh() }
        } else if store.payload == nil && store.loading {
            ProgressView()
        } else {
            ScrollView {
                VStack(spacing: 6) {
                    Image(systemName: "checkmark.circle").font(.title2).foregroundStyle(.green)
                    Text(emptyTitle).font(.headline).multilineTextAlignment(.center)
                    if let detail = store.payload.flatMap({ note($0) }) ?? (store.payload == nil ? store.problem : nil) {
                        Text(detail).font(.caption2).foregroundStyle(.secondary).multilineTextAlignment(.center)
                    }
                    Button("Check again") { Task { await store.refresh() } }.disabled(store.loading)
                }
            }
        }
    }

    private var emptyTitle: String {
        guard let payload = store.payload else { return "Open Styrman on your iPhone" }
        return payload.unpaired ? "Pair your iPhone with a Mac first" : "Nothing needs you"
    }

    /// Why the list might be old or short.
    private func note(_ payload: WatchPayload) -> String? {
        var parts: [String] = []
        if !store.fresh || store.problem != nil {
            let at = Date(timeIntervalSince1970: Double(payload.atMs) / 1000).formatted(date: .omitted, time: .shortened)
            parts.append(store.loading ? "Updating · list from \(at)" : "iPhone not reachable · list from \(at)")
        }
        if !payload.unreachable.isEmpty {
            parts.append("Can't reach \(payload.unreachable.joined(separator: ", "))")
        }
        return parts.isEmpty ? nil : parts.joined(separator: "\n")
    }

    private struct Row: View {
        let item: WatchItem

        var body: some View {
            HStack(alignment: .top, spacing: 6) {
                Circle().fill(item.agentColor).frame(width: 8, height: 8).padding(.top, 5)
                VStack(alignment: .leading, spacing: 1) {
                    Text(item.title).font(.headline).lineLimit(1)
                    Text(item.line).font(.footnote).foregroundStyle(.secondary).lineLimit(2)
                }
            }
            .accessibilityElement(children: .combine)
            .accessibilityLabel("\(item.agent), \(item.title): \(item.line)")
        }
    }
}

// MARK: - An approval

struct ApprovalView: View {
    let item: WatchItem
    private let store = WatchStore.shared
    @State private var sending = false
    @State private var outcome: WatchReply.Outcome?
    /// A spoken decision, waiting for a tap.
    @State private var heard: Bool?
    @State private var note: String?

    private var settled: Bool { outcome?.settled == true }

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 8) {
                ItemHeader(item: item)
                Text(item.text ?? item.line)
                    .font(item.kind == .approval ? .system(.footnote, design: .monospaced) : .footnote)
                if let outcome { OutcomeText(outcome: outcome) }
                if let note { Text(note).font(.caption2).foregroundStyle(.secondary) }
                if item.kind == .question {
                    Text("Answer this on your iPhone.").font(.footnote).foregroundStyle(.secondary)
                } else if !settled {
                    buttons
                }
            }
        }
        .disabled(sending)
        .overlay { if sending { ProgressView() } }
        .onAppear { WatchSpeech.shared.say(item.spoken) }
        .onDisappear { WatchSpeech.shared.stop() }
    }

    @ViewBuilder private var buttons: some View {
        if let heard {
            Text(heard ? "Allow this?" : "Deny this?").font(.headline)
            Button(role: heard ? nil : .destructive) { send(heard) } label: {
                Label(heard ? (item.allow?.label ?? "Allow") : "Deny", systemImage: heard ? "checkmark" : "xmark")
            }
            .tint(heard ? .green : .red)
            Button("Cancel") { self.heard = nil }
        } else {
            if let allow = item.allow {
                Button { send(true) } label: { Label(allow.label, systemImage: "checkmark") }.tint(.green)
            } else {
                Text("Too long to allow from the watch. Allow it on your iPhone.")
                    .font(.caption2).foregroundStyle(.secondary)
            }
            if item.deny != nil {
                Button(role: .destructive) { send(false) } label: { Label("Deny", systemImage: "xmark") }
            }
            DictateButton(title: "Say allow or deny") { said in
                switch WatchVoice.decision(from: said) {
                case true? where item.allow == nil: note = "Heard “allow”, but this can only be denied here."
                case false? where item.deny == nil: note = "Heard “deny”, but this one can't be denied here."
                case let decision?: note = nil; heard = decision
                case nil: note = "Heard “\(said)”. Say “allow” or “deny”."
                }
            }
        }
    }

    private func send(_ allow: Bool) {
        guard let request = item.request, let option = (allow ? item.allow : item.deny)?.id else { return }
        sending = true
        note = nil
        Task {
            let reply = await store.ask(.answer(machine: item.machine, session: item.session, request: request,
                                                option: option, allow: allow))
            sending = false
            heard = nil
            outcome = reply.outcome
        }
    }
}

// MARK: - A session

struct SessionView: View {
    let item: WatchItem
    private let store = WatchStore.shared
    @State private var reply: String?
    @State private var loaded = false
    @State private var problem: String?
    @State private var dictated: Dictation?

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 8) {
                ItemHeader(item: item)
                Text(item.line).font(.caption).foregroundStyle(.secondary)
                if !loaded {
                    ProgressView()
                } else if let problem {
                    Text(problem).font(.caption2).foregroundStyle(.orange)
                } else {
                    Text(reply ?? "No reply to show.").font(.footnote)
                }
                if item.acceptsPrompts {
                    DictateButton(title: "Message") { dictated = Dictation(text: $0) }
                } else {
                    Text("Messages from your phone don't reach this session.")
                        .font(.caption2).foregroundStyle(.secondary)
                }
            }
        }
        .sheet(item: $dictated) { ConfirmPrompt(text: $0.text, targets: [PromptTarget(item)]) }
        .task {
            let answer = await store.ask(.lastReply(machine: item.machine, session: item.session))
            switch answer.outcome {
            case .reply(let text):
                reply = text
                WatchSpeech.shared.say(text ?? "")
            case .failed(let message): problem = message
            default: break
            }
            loaded = true
        }
        .onDisappear { WatchSpeech.shared.stop() }
    }
}

// MARK: - Confirming a dictated message

struct ConfirmPrompt: View {
    let text: String
    let targets: [PromptTarget]
    private let store = WatchStore.shared
    @Environment(\.dismiss) private var dismiss
    @State private var sending = false
    @State private var outcome: WatchReply.Outcome?

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 8) {
                Text("“\(text)”").font(.body)
                if let outcome { OutcomeText(outcome: outcome) }
                if outcome?.settled == true {
                    Button("Done") { dismiss() }
                } else if targets.count == 1, let target = targets.first {
                    Button { send(target) } label: { Label("Send to \(target.title)", systemImage: "paperplane") }
                    Button("Cancel", role: .cancel) { dismiss() }
                } else {
                    Text("Send to:").font(.caption).foregroundStyle(.secondary)
                    ForEach(targets) { target in
                        Button { send(target) } label: {
                            HStack(spacing: 6) {
                                Circle().fill(target.item.agentColor).frame(width: 8, height: 8)
                                Text(target.title).lineLimit(1)
                            }
                        }
                    }
                    Button("Cancel", role: .cancel) { dismiss() }
                }
            }
        }
        .disabled(sending)
        .overlay { if sending { ProgressView() } }
    }

    private func send(_ target: PromptTarget) {
        sending = true
        Task {
            let reply = await store.ask(.prompt(machine: target.machine, session: target.session, text: text))
            sending = false
            outcome = reply.outcome
        }
    }
}

// MARK: - Allow / Deny from a notification

struct NotificationAnswerView: View {
    let answer: WatchStore.NotificationAnswer
    private let store = WatchStore.shared
    @Environment(\.dismiss) private var dismiss
    @State private var outcome: WatchReply.Outcome?

    var body: some View {
        ScrollView {
            VStack(spacing: 8) {
                Text(answer.title).font(.headline).multilineTextAlignment(.center)
                if let outcome {
                    OutcomeText(outcome: outcome).multilineTextAlignment(.center)
                    Button("Done") { dismiss() }
                } else {
                    ProgressView()
                    Text(answer.allow ? "Allowing…" : "Denying…").font(.footnote)
                }
            }
        }
        .task {
            let reply = await store.ask(.answer(machine: answer.machine, session: answer.session, request: answer.request,
                                                option: answer.option, allow: answer.allow))
            outcome = reply.outcome
        }
    }
}

// MARK: - Settings

struct WatchSettingsView: View {
    @AppStorage(WatchSettings.speakKey) private var speakAloud = false

    var body: some View {
        List {
            Toggle("Read aloud", isOn: $speakAloud)
            Text("Reads an approval, a question or the agent's short reply aloud when you open it.")
                .font(.caption2).foregroundStyle(.secondary)
        }
        .navigationTitle("Settings")
    }
}
