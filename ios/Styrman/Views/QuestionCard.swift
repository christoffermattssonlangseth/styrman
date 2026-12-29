// Claude's multiple-choice question (its AskUserQuestion tool), answered from the
// phone: the questions and their options, as Claude shows them in the terminal.
// The answer goes back as `answer:{question: label}`; styrd hands it to Claude as
// the tool's `answers`.

import SwiftUI

/// Shared by the chat and terminal approval cards on iOS, Catalyst and macOS.
struct CommandComparisonLine: View {
    let item: PermissionItem

    /// Keep a separate count visible even when the first token alone
    /// fills the two lines available above a pinned card's buttons.
    static func preview(_ tokens: [String]) -> (text: String, more: Int) {
        let visible = tokens.prefix(3)
        let text = visible.joined(separator: " ")
            .replacingOccurrences(of: "\n", with: #"\n"#)
            .replacingOccurrences(of: "\t", with: #"\t"#)
        return (text, tokens.count - visible.count)
    }

    @ViewBuilder var body: some View {
        if item.isOpen, item.tool.kind == .execute, let diff = item.commandComparison {
            VStack(alignment: .leading, spacing: 2) {
                if diff.folderChanged || diff.flagsRemoved {
                    Text([diff.folderChanged ? "Different working folder" : nil,
                          diff.flagsRemoved ? "Flag removed" : nil].compactMap { $0 }.joined(separator: " · "))
                        .foregroundStyle(Theme.attention)
                        .fontWeight(.semibold)
                        .lineLimit(2)
                } else if diff.tokens.isEmpty {
                    Text("Same as before")
                }
                if !diff.tokens.isEmpty {
                    let preview = Self.preview(diff.tokens)
                    let changes = Text(verbatim: preview.text)
                        .font(.system(.footnote, design: .monospaced).weight(.semibold))
                        .foregroundColor(Theme.attention)
                    HStack(alignment: .lastTextBaseline, spacing: 4) {
                        Text("Like one you allowed before, except: \(changes)")
                            .lineLimit(2)
                        if preview.more > 0 {
                            Text("and \(preview.more) more")
                                .lineLimit(1)
                                .layoutPriority(1)
                                .foregroundStyle(Theme.attention)
                        }
                    }
                    .textSelection(.enabled)
                }
            }
            .font(.footnote)
            .foregroundStyle(Theme.textSecondary)
        }
    }
}

struct AgentQuestion: Hashable {
    struct Option: Hashable {
        let label: String
        let description: String?
    }
    let question: String
    let header: String?
    let multiSelect: Bool
    let options: [Option]

    /// The questions in an AskUserQuestion call's input.
    static func all(in input: JSONValue) -> [AgentQuestion] {
        guard case .array(let qs)? = input["questions"] else { return [] }
        return qs.compactMap { q in
            guard let text = q["question"]?.string, !text.isEmpty else { return nil }
            var options: [Option] = []
            if case .array(let os)? = q["options"] {
                options = os.compactMap { o in
                    o["label"]?.string.map { Option(label: $0, description: o["description"]?.string) }
                }
            }
            let multi: Bool = if case .bool(let b)? = q["multiSelect"] { b } else { false }
            return AgentQuestion(question: text, header: q["header"]?.string, multiSelect: multi, options: options)
        }
    }

    /// The option the phone sends: `answer:` and a JSON object, question → answer
    /// (several picks joined with ", ", as Claude's own dialog does).
    static func option(_ answers: [String: String]) -> String? {
        guard !answers.isEmpty,
              let data = try? JSONSerialization.data(withJSONObject: answers, options: [.sortedKeys]),
              let json = String(data: data, encoding: .utf8) else { return nil }
        return "answer:" + json
    }

    /// The one open card a typed message answers: exactly one open question in the
    /// conversation, and it asks one thing. Several questions (or several cards)
    /// leave the message to queue; the bubble says why.
    static func freeTextTarget(in permissions: [PermissionItem]) -> PermissionItem? {
        let open = permissions.filter { $0.isQuestion && $0.isOpen }
        guard open.count == 1, let card = open.first,
              all(in: card.tool.input).count == 1 else { return nil }
        return card
    }

    /// The card's free-text ("Other") answer: the same `answer:` option the card's
    /// own text field sends.
    static func freeTextOption(_ card: PermissionItem, text: String) -> String? {
        let typed = text.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !typed.isEmpty, let question = all(in: card.tool.input).first else { return nil }
        return option([question.question: typed])
    }

    /// The questions answered only by picking offered options (`picked`: option
    /// indices per question; `typed`: the "Something else" text per question).
    /// Only those can be kept "Always for this repo": what was typed is never
    /// kept, even when it reads like an option.
    static func pickedOnly(_ questions: [AgentQuestion], picked: [Int: Set<Int>], typed: [Int: String]) -> [String] {
        questions.enumerated().compactMap { i, q in
            let chosen = picked[i, default: []].filter { q.options.indices.contains($0) }
            let text = (typed[i] ?? "").trimmingCharacters(in: .whitespacesAndNewlines)
            return !chosen.isEmpty && text.isEmpty ? q.question : nil
        }
    }

    /// The answers in a sent option, for showing what was picked.
    static func answers(in option: String) -> [String: String]? {
        guard option.hasPrefix("answer:"),
              let data = option.dropFirst("answer:".count).data(using: .utf8),
              let obj = try? JSONSerialization.jsonObject(with: data) as? [String: Any] else { return nil }
        return obj.compactMapValues { $0 as? String }
    }
}

extension PermissionItem {
    var isQuestion: Bool { tool.name == "AskUserQuestion" && options.contains { $0.id == "answer" } }
}

struct QuestionCard: View {
    @Environment(\.terminalLook) private var terminal
    @Environment(\.terminalFont) private var terminalFont
    @Environment(DaemonConnection.self) private var connection
    let item: PermissionItem
    let sessionId: String
    var pinned = false
    /// The Inbox's saved views move on once the answer has gone out.
    var onAnswered: (() -> Void)? = nil

    /// Picked option indexes, per question.
    @State private var picked: [Int: Set<Int>] = [:]
    /// "Other" answers typed in, per question.
    @State private var other: [Int: String] = [:]
    @State private var sending = false
    /// Why the last answer was refused, shown on the card instead of nothing.
    @State private var failure: String?
    /// "Always for this repo": the Mac keeps the picked answer for the next ask.
    @State private var always = false

    private var questions: [AgentQuestion] { AgentQuestion.all(in: item.tool.input) }

    /// Connected is enough: after a reconnect the timeline is not live again until
    /// the session is re-subscribed, which left the card disabled ("Checking…") with
    /// no way to answer. The Mac checks the request is still open and says why if not.
    private var canAnswer: Bool { connection.state == .connected }

    /// One question with one choice goes as soon as it's tapped, as in the terminal.
    private var oneTap: Bool { questions.count == 1 && !questions[0].multiSelect }

    /// The Mac can keep this card's answer (not for questions about pushing,
    /// deleting or installing, and not on a Mac that doesn't keep answers).
    private var alwaysOffer: AlwaysOffer? {
        guard let offer = connection.alwaysOffer(for: item.request), offer.answer else { return nil }
        return offer
    }

    var body: some View {
        card.reportsShown(item.isOpen ? item.request : nil, session: sessionId, on: connection)
            // Again once the Mac says it keeps answers (a card shown while reconnecting).
            .task(id: item.isOpen && connection.savedAnswersSupported ? item.request : nil) {
                if item.isOpen { connection.requestAlwaysOffer(session: sessionId, request: item.request) }
            }
    }

    @ViewBuilder
    private var card: some View {
        let code = Theme.selected.isCode
        let title = terminal ? "? Question" : item.isOpen ? "Claude asks" : "Question"
        let radius: CGFloat = code ? 6 : terminal ? 0 : 16
        return VStack(alignment: .leading, spacing: 12) {
            HStack(spacing: 6) {
                if !terminal {
                    Image(systemName: "questionmark.bubble.fill").font(.caption).foregroundStyle(Theme.attention)
                }
                if !code {
                    Text(title)
                        .font(terminal ? terminalFont.weight(.semibold) : .subheadline.weight(.semibold))
                        .foregroundStyle(item.isOpen ? Theme.textPrimary : Theme.textSecondary)
                }
                Spacer()
                if pinned && item.isOpen {
                    Text("or answer in the terminal").font(.caption2).foregroundStyle(.tertiary)
                }
            }
            if item.isOpen {
                // As tall as it needs; pinned above the message box, it scrolls past 420.
                ViewThatFits(in: .vertical) {
                    allQuestions
                    ScrollView { allQuestions }.frame(maxHeight: 420)
                }
                .frame(maxHeight: pinned ? 420 : nil)
                if canAnswer, let alwaysOffer { alwaysRow(alwaysOffer) }
                if let failure {
                    Text(failure).font(.footnote).foregroundStyle(Theme.attention)
                }
                if !canAnswer {
                    Text("Reconnect to answer from this phone.")
                        .font(.footnote).foregroundStyle(.secondary)
                } else if !oneTap {
                    Button(action: send) {
                        HStack {
                            if sending { ProgressView().controlSize(.small) }
                            Text("Send answers").font(.callout.weight(.semibold))
                        }
                        .frame(maxWidth: .infinity).padding(.vertical, 10)
                    }
                    .buttonStyle(.borderedProminent).buttonBorderShape(.capsule)
                    .disabled(sending || answers.count < questions.count)
                }
            } else {
                answered
            }
        }
        .padding(terminal && !code ? 0 : 14)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(item.isOpen && !terminal ? Theme.cardFill(tint: Theme.attention) : Color.clear, in: RoundedRectangle(cornerRadius: radius, style: .continuous))
        .overlay(RoundedRectangle(cornerRadius: radius, style: .continuous).strokeBorder(terminal || code ? Color.clear : Theme.cardBorder))
        .overlay(alignment: .leading) {
            // A look with tokens tints the whole card instead.
            if item.isOpen && !terminal && Theme.tokens == nil {
                UnevenRoundedRectangle(topLeadingRadius: radius, bottomLeadingRadius: radius, style: .continuous)
                    .fill(Theme.attention).frame(width: 3)
            }
        }
        .clipShape(RoundedRectangle(cornerRadius: radius, style: .continuous))
        .codeOutline(title: title)
        #if !os(macOS)
        .sensoryFeedback(.impact(weight: .medium), trigger: sending) { _, new in new }
        #endif
    }

    private var allQuestions: some View {
        VStack(alignment: .leading, spacing: 16) {
            ForEach(Array(questions.enumerated()), id: \.offset) { i, q in question(i, q) }
        }
    }

    private func question(_ i: Int, _ q: AgentQuestion) -> some View {
        VStack(alignment: .leading, spacing: 8) {
            if let h = q.header, !h.isEmpty {
                Text(h.uppercased()).font(.caption2.weight(.semibold)).foregroundStyle(.secondary)
            }
            Text((terminal ? "? " : "") + q.question).font(terminal ? terminalFont : .callout).foregroundStyle(Theme.textPrimary).textSelection(.enabled)
            if q.multiSelect { Text("Pick any").font(.caption).foregroundStyle(.secondary) }
            ForEach(Array(q.options.enumerated()), id: \.offset) { j, o in
                let on = picked[i, default: []].contains(j)
                Button {
                    toggle(i, j, multi: q.multiSelect)
                } label: {
                    HStack(alignment: .top, spacing: 10) {
                        if terminal {
                            Text(on ? "[x]" : "[\(j + 1)]").font(terminalFont)
                                .foregroundStyle(on ? Theme.textPrimary : Theme.textSecondary)
                        } else {
                            Image(systemName: q.multiSelect ? (on ? "checkmark.square.fill" : "square")
                                                            : (on ? "largecircle.fill.circle" : "circle"))
                                .font(.callout).foregroundStyle(on ? Theme.accent : .secondary)
                                .frame(width: 20)
                        }
                        VStack(alignment: .leading, spacing: 2) {
                            Text(o.label).font(terminal ? terminalFont : .callout.weight(.semibold)).foregroundStyle(Theme.textPrimary)
                            if let d = o.description, !d.isEmpty {
                                Text(d).font(terminal ? terminalFont : .footnote).foregroundStyle(Theme.textSecondary)
                            }
                        }
                        Spacer(minLength: 0)
                        if sending && on && oneTap { ProgressView().controlSize(.small) }
                    }
                    .multilineTextAlignment(.leading)
                    .padding(.horizontal, terminal ? 0 : 12).padding(.vertical, terminal ? 3 : 10)
                    .background(terminal ? Color.clear : (on ? Theme.accent.opacity(0.12) : Theme.bubble),
                                in: RoundedRectangle(cornerRadius: terminal ? 0 : 12, style: .continuous))
                }
                .buttonStyle(.plain)
                .disabled(!canAnswer || sending)
            }
            TextField("Something else…", text: Binding(get: { other[i] ?? "" }, set: { other[i] = $0 }), axis: .vertical)
                .font(terminal ? terminalFont : .callout)
                .padding(.horizontal, terminal ? 0 : 12).padding(.vertical, terminal ? 3 : 10)
                .background(terminal ? Color.clear : Theme.bubble, in: RoundedRectangle(cornerRadius: terminal ? 0 : 12, style: .continuous))
                .disabled(!canAnswer || sending)
                .submitLabel(.send)
                .onSubmit { if oneTap, !(other[i] ?? "").isEmpty { send() } }
        }
    }

    /// "Always for this repo", next to the answer: on before the pick, the Mac
    /// answers the same question in this repo from then on.
    private func alwaysRow(_ offer: AlwaysOffer) -> some View {
        Button {
            always.toggle()
        } label: {
            HStack(alignment: .firstTextBaseline, spacing: 8) {
                if terminal {
                    Text(always ? "[x]" : "[ ]").font(terminalFont)
                } else {
                    Image(systemName: always ? "checkmark.square.fill" : "square")
                        .font(.callout).foregroundStyle(always ? Theme.accent : .secondary)
                }
                VStack(alignment: .leading, spacing: 2) {
                    Text("Always for this repo")
                        .font(terminal ? terminalFont : .footnote.weight(.medium))
                        .foregroundStyle(Theme.textPrimary)
                    if always {
                        Text("Styrman gives this answer when a new session in \(offer.repoName ?? "this repo") asks the same question. Not for an answer you type.")
                            .font(terminal ? terminalFont : .caption)
                            .foregroundStyle(Theme.textSecondary)
                            .fixedSize(horizontal: false, vertical: true)
                    }
                }
                Spacer(minLength: 0)
            }
            .multilineTextAlignment(.leading)
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .disabled(sending)
        .accessibilityAddTraits(always ? .isSelected : [])
    }

    /// What "Always for this repo" keeps: the questions answered by picking.
    private var pickedOnly: [String] {
        AgentQuestion.pickedOnly(questions, picked: picked, typed: other)
    }

    private func toggle(_ i: Int, _ j: Int, multi: Bool) {
        if multi {
            picked[i, default: []].formSymmetricDifference([j])
        } else {
            picked[i] = [j]
            other[i] = nil
            if oneTap { send() }
        }
    }

    /// Question → answer, for the questions answered so far.
    private var answers: [String: String] {
        var out: [String: String] = [:]
        for (i, q) in questions.enumerated() {
            var parts = picked[i, default: []].sorted().compactMap { q.options.indices.contains($0) ? q.options[$0].label : nil }
            let typed = (other[i] ?? "").trimmingCharacters(in: .whitespacesAndNewlines)
            if !typed.isEmpty { parts = q.multiSelect ? parts + [typed] : [typed] }
            if !parts.isEmpty { out[q.question] = parts.joined(separator: ", ") }
        }
        return out
    }

    private func send() {
        guard let option = AgentQuestion.option(answers), !sending else { return }
        failure = nil
        // Kept by the Mac only once it has accepted this answer, in the same command.
        let keep = always && alwaysOffer != nil && !pickedOnly.isEmpty ? pickedOnly : nil
        if connection.resolvePermission(session: sessionId, request: item.request, option: option,
                                        alwaysPicked: keep,
                                        failed: {
                                            sending = false
                                            failure = "Your answer wasn't accepted. Try again, or answer in the terminal."
                                        }) {
            sending = true
            onAnswered?()
            Task {
                try? await Task.sleep(for: .seconds(10))
                let open = connection.timeline(for: sessionId).openPermissions.contains { $0.request == item.request }
                if open { sending = false }
            }
        }
    }

    /// The Mac answered from a saved answer: say so, with Undo (forgets it; the
    /// agent already has this answer).
    @ViewBuilder private var savedAnswerRow: some View {
        if connection.undoneSavedAnswers.contains(item.request) {
            Text("Forgotten: you'll be asked next time. Tell the agent if this answer was wrong.")
                .font(.caption).foregroundStyle(.secondary)
                .fixedSize(horizontal: false, vertical: true)
        } else {
            HStack(spacing: 8) {
                Text("Answered from your earlier choice").font(.caption).foregroundStyle(.secondary)
                if connection.savedAnswersSupported {
                    Button("Undo") { connection.undoSavedAnswer(session: sessionId, request: item.request) }
                        .font(.caption.weight(.semibold))
                        .buttonStyle(.borderless)
                        .disabled(connection.state != .connected)
                        .accessibilityHint("Forgets the saved answer. The agent keeps this one.")
                }
            }
        }
    }

    @ViewBuilder private var answered: some View {
        if case .selected(let option, _)? = item.resolution?.outcome,
           let given = AgentQuestion.answers(in: option), !given.isEmpty {
            VStack(alignment: .leading, spacing: 6) {
                ForEach(questions.filter { given[$0.question] != nil }, id: \.self) { q in
                    VStack(alignment: .leading, spacing: 2) {
                        Text(q.question).font(.footnote).foregroundStyle(.secondary).lineLimit(2)
                        Label(given[q.question] ?? "", systemImage: "checkmark")
                            .font(.callout.weight(.medium)).foregroundStyle(Theme.textPrimary)
                    }
                }
                if item.decision?.isSavedAnswer == true {
                    savedAnswerRow
                } else {
                    Text("Answered on the phone").font(.caption).foregroundStyle(.tertiary)
                }
            }
        } else {
            VStack(alignment: .leading, spacing: 4) {
                if let q = questions.first { Text(q.question).font(.footnote).foregroundStyle(.secondary).lineLimit(3) }
                if let text = item.resolutionText {
                    Text(text == "Not answered from the phone in time" ? "Not answered on the phone in time: Claude asks in the terminal" : text)
                        .font(.footnote).foregroundStyle(.secondary)
                }
            }
        }
    }
}
