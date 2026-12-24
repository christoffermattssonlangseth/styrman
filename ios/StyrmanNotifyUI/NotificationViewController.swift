import LocalAuthentication
import SwiftUI
import UserNotificationsUI

@MainActor
final class NotificationViewController: UIViewController, UNNotificationContentExtension {
    private let state = NotificationViewState()
    private var load: Task<Void, Never>?
    private var identifier: String?
    private var credentials: Credentials?

    override func viewDidLoad() {
        super.viewDidLoad()
        let child = UIHostingController(rootView: NotificationCardView(state: state))
        addChild(child)
        child.view.translatesAutoresizingMaskIntoConstraints = false
        view.addSubview(child.view)
        NSLayoutConstraint.activate([
            child.view.leadingAnchor.constraint(equalTo: view.leadingAnchor),
            child.view.trailingAnchor.constraint(equalTo: view.trailingAnchor),
            child.view.topAnchor.constraint(equalTo: view.topAnchor),
            child.view.bottomAnchor.constraint(equalTo: view.bottomAnchor),
        ])
        child.didMove(toParent: self)
        preferredContentSize = CGSize(width: 0, height: 330)
        state.openSession = { [weak self] in
            self?.extensionContext?.performNotificationDefaultAction()
        }
        state.didEdit = { [weak self] in self?.updateActions() }
        state.pickImmediately = { [weak self] choice in
            Task { await self?.answerOverflowChoice(choice) }
        }
    }

    func didReceive(_ notification: UNNotification) {
        load?.cancel()
        identifier = notification.request.identifier
        credentials = nil
        let card = NotificationCard(notification)
        state.reset(card)
        updateActions()
        guard let session = card.session, let identifier else { return }
        load = Task {
            defer {
                if self.identifier == identifier, !Task.isCancelled {
                    state.loading = false
                    updateActions()
                }
            }
            guard let creds = await CredentialStore.machine(for: session, named: card.machine, timeout: 2),
                  !Task.isCancelled, self.identifier == identifier else { return }
            credentials = creds
            if let request = card.request, card.kind == .approval || card.kind == .question {
                if let details = try? await QuickAnswer.details(creds, session: session, request: request, timeout: 3),
                   !Task.isCancelled, self.identifier == identifier {
                    state.card?.apply(details)
                }
            } else if card.kind == .turn {
                if let brief = try? await QuickAnswer.brief(creds, session: session, expanded: true, turn: card.turn, timeout: 3),
                   !Task.isCancelled, self.identifier == identifier {
                    state.card?.apply(brief)
                }
            }
        }
    }

    private func updateActions() {
        guard let card = state.card else { return }
        let actions: [NotificationCard.Action] = switch state.result {
        case .idle: card.actions(question: state.question, ready: state.answers.count == card.questions.count)
        case .sending: []
        default: [NotificationCard.open]
        }
        extensionContext?.notificationActions = actions.map(\.systemAction)
    }

    nonisolated func didReceive(
        _ response: UNNotificationResponse,
        completionHandler completion: @escaping @Sendable (UNNotificationContentExtensionResponseOption) -> Void
    ) {
        let action = response.actionIdentifier
        let notification = response.notification.request.identifier
        let text = (response as? UNTextInputNotificationResponse)?.userText ?? ""
        Task { @MainActor in
            completion(await self.handle(action: action, notification: notification, text: text))
        }
    }

    private func handle(action: String, notification: String, text: String) async -> UNNotificationContentExtensionResponseOption {
        if action == NotificationCard.open.id || action == UNNotificationDefaultActionIdentifier {
            return .dismissAndForwardAction
        }
        guard notification == identifier, let card = state.card,
              state.result == .idle else { return .doNotDismiss }
        let typed = text.trimmingCharacters(in: .whitespacesAndNewlines)
        switch action {
        case "REPLY":
            if !typed.isEmpty { await send(.reply(typed)) }
        case "ALLOW":
            if let option = card.allow { await send(.answer(option, .allowed)) }
        case "ALWAYS":
            if let option = card.always { await send(.answer(option, .allowed)) }
        case "DENY":
            if let option = card.deny { await send(.answer(option, .denied)) }
        case "DENY_REASON":
            if let option = card.deny, !typed.isEmpty { await send(.denyWithReply(option, typed)) }
        case "QUESTION_TEXT":
            if !typed.isEmpty, card.questions.indices.contains(state.question) {
                if card.oneTapQuestion {
                    await sendQuestion([card.questions[0].question: typed])
                } else {
                    state.setOther(typed)
                }
            }
        case "QUESTION_SEND":
            if state.answers.count == card.questions.count { await sendQuestion(state.answers) }
        case let id where id.hasPrefix("QUESTION_"):
            if let index = Int(id.dropFirst("QUESTION_".count)), let question = card.questions.first,
               question.options.indices.contains(index), card.oneTapQuestion {
                await sendQuestion([question.question: question.options[index].label])
            }
        case let id where id.hasPrefix("STEP_"):
            if let index = Int(id.dropFirst("STEP_".count)), card.steps.indices.contains(index) {
                await send(.step(card.steps[index]))
            }
        default:
            return .dismissAndForwardAction
        }
        return .doNotDismiss
    }

    private func answerOverflowChoice(_ choice: Int) async {
        guard let card = state.card, card.oneTapQuestion, let question = card.questions.first,
              question.options.indices.contains(choice), state.result == .idle, let identifier else { return }
        let context = LAContext()
        guard (try? await context.evaluatePolicy(.deviceOwnerAuthentication, localizedReason: "Answer the agent")) == true,
              self.identifier == identifier else { return }
        await sendQuestion([question.question: question.options[choice].label])
    }

    private func sendQuestion(_ answers: [String: String]) async {
        if let option = NotificationCard.answerOption(answers) { await send(.answer(option, .sent)) }
    }

    private enum Submission {
        case reply(String)
        /// A next-step button: carries its turn so a stale one is refused.
        case step(String)
        case answer(String, NotificationActionResult)
        case denyWithReply(String, String)
    }

    private func send(_ submission: Submission) async {
        guard let identifier, let card = state.card, let session = card.session, state.result == .idle else { return }
        state.result = .sending
        updateActions()
        let result: NotificationActionResult
        do {
            var target = credentials
            if target == nil {
                target = await CredentialStore.machine(for: session, named: card.machine, timeout: 2)
            }
            guard let target else { throw URLError(.cannotConnectToHost) }
            guard self.identifier == identifier else { return }
            switch submission {
            case .reply(let text):
                try await QuickAnswer.reply(target, session: session, text: text)
                result = .sent
            case .step(let text):
                try await QuickAnswer.reply(target, session: session, text: text, turn: card.turn)
                result = .sent
            case .answer(let option, let success):
                guard let request = card.request else { throw URLError(.badURL) }
                let confirmed = try await QuickAnswer.answer(target, session: session, request: request, option: option)
                result = confirmed ? success : .answerUnconfirmed
            case .denyWithReply(let option, let reason):
                guard let request = card.request else { throw URLError(.badURL) }
                let confirmed = try await QuickAnswer.answer(target, session: session, request: request, option: option)
                do {
                    try await QuickAnswer.reply(target, session: session, text: reason)
                    result = confirmed ? .denied : .answerUnconfirmed
                } catch {
                    result = confirmed ? .deniedWithoutReply : .sentWithoutReply
                }
            }
        } catch {
            result = .failure(error)
        }
        if self.identifier == identifier {
            state.result = result
            updateActions()
        }
    }
}

@MainActor @Observable
private final class NotificationViewState {
    var card: NotificationCard?
    var result: NotificationActionResult = .idle
    var loading = false
    var question = 0
    var picked: [Int: Set<Int>] = [:]
    var other: [Int: String] = [:]
    var didEdit: (() -> Void)?
    var openSession: (() -> Void)?
    var pickImmediately: ((Int) -> Void)?

    func reset(_ card: NotificationCard) {
        self.card = card
        result = .idle
        loading = card.session != nil
        question = 0
        picked = [:]
        other = [:]
    }

    var answers: [String: String] {
        guard let card else { return [:] }
        var result: [String: String] = [:]
        for (index, question) in card.questions.enumerated() {
            var values = (picked[index] ?? []).sorted().map { question.options[$0].label }
            if let text = other[index] { values.append(text) }
            if !values.isEmpty { result[question.question] = values.joined(separator: ", ") }
        }
        return result
    }

    func select(_ index: Int) {
        guard let card, card.questions.indices.contains(question) else { return }
        if card.oneTapQuestion {
            pickImmediately?(index)
        } else {
            if card.questions[question].multiSelect == true {
                picked[question, default: []].formSymmetricDifference([index])
            } else {
                picked[question] = [index]
                other[question] = nil
            }
            didEdit?()
        }
    }

    func setOther(_ text: String) {
        if card?.questions[question].multiSelect != true { picked[question] = [] }
        other[question] = text
        didEdit?()
    }

    func go(_ direction: Int) {
        question += direction
        didEdit?()
    }
}

private struct NotificationCardView: View {
    let state: NotificationViewState

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            if let card = state.card {
                header(card)
                Divider().overlay(Theme.hairline)
                ScrollView {
                    VStack(alignment: .leading, spacing: 12) {
                        if card.kind == .approval {
                            Text(card.text).font(Theme.mono)
                                .frame(maxWidth: .infinity, alignment: .leading)
                                .padding(12)
                                .background(Theme.codeFill, in: RoundedRectangle(cornerRadius: 10))
                        } else if card.kind == .question && state.result == .idle,
                                  card.questions.indices.contains(state.question) {
                            question(card)
                        } else {
                            NotificationMarkdown(text: card.text)
                        }
                        if state.loading {
                            ProgressView("Loading from the Mac…").font(.footnote)
                        } else if card.incomplete {
                            Button("Open to read the rest") { state.openSession?() }
                            .font(.footnote)
                        }
                    }
                    .frame(maxWidth: .infinity, alignment: .leading)
                }
                if let message = state.result.message {
                    Text(message).font(.footnote.weight(.semibold))
                        .accessibilityAddTraits(.updatesFrequently)
                        .padding(9).frame(maxWidth: .infinity, alignment: .leading)
                        .background(Theme.bubble, in: RoundedRectangle(cornerRadius: 8))
                }
            }
        }
        .padding(16)
        .foregroundStyle(Theme.textPrimary)
        .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
        .background(Theme.canvas)
    }

    private func header(_ card: NotificationCard) -> some View {
        let name = card.agent.lowercased()
        let kind: AgentKind = name == "agy" ? .antigravity : AgentKind(rawValue: name) ?? .unknown
        return VStack(alignment: .leading, spacing: 4) {
            (Text(card.repo) + Text(" · ") + Text(card.agent).foregroundColor(Theme.color(for: kind)))
                .font(.headline)
                .lineLimit(2)
            HStack {
                Text(card.status).foregroundStyle(card.kind == .approval || card.kind == .question ? Theme.attention : Theme.textSecondary)
                Spacer()
                Text(card.date, style: .time).foregroundStyle(Theme.textSecondary)
            }
            .font(.caption.weight(.medium))
        }
        .accessibilityElement(children: .combine)
    }

    private func question(_ card: NotificationCard) -> some View {
        let question = card.questions[state.question]
        return VStack(alignment: .leading, spacing: 8) {
            if let header = question.header { Text(header).font(.caption.weight(.semibold)).foregroundStyle(Theme.textSecondary) }
            Text(question.question).font(.system(.body, design: .serif))
            if question.multiSelect == true { Text("Pick any").font(.caption).foregroundStyle(Theme.textSecondary) }
            ForEach(Array(question.options.enumerated()), id: \.offset) { index, choice in
                if !card.oneTapQuestion || index >= 3 {
                    Button { state.select(index) } label: {
                        Label(choice.label, systemImage: state.picked[state.question]?.contains(index) == true
                              ? "checkmark.circle.fill" : "circle")
                            .frame(maxWidth: .infinity, alignment: .leading)
                    }
                    .buttonStyle(.bordered)
                }
            }
            if let other = state.other[state.question] {
                Label(other, systemImage: "text.bubble").font(.footnote)
            }
            if card.questions.count > 1 {
                HStack {
                    Button("Previous") { state.go(-1) }.disabled(state.question == 0)
                    Spacer()
                    Text("\(state.question + 1) of \(card.questions.count)").font(.caption)
                    Spacer()
                    Button("Next") { state.go(1) }.disabled(state.question + 1 == card.questions.count)
                }
                .buttonStyle(.bordered)
            }
        }
    }
}

private struct NotificationMarkdown: View {
    let text: String

    private var blocks: [String] {
        text.components(separatedBy: "```")
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            ForEach(Array(blocks.enumerated()), id: \.offset) { index, block in
                if index.isMultiple(of: 2) {
                    let prose = ReplyMarkdown.readable(block).trimmingCharacters(in: .newlines)
                    if !prose.isEmpty {
                        Text((try? AttributedString(markdown: prose,
                                                     options: .init(interpretedSyntax: .inlineOnlyPreservingWhitespace)))
                             ?? AttributedString(prose))
                            .font(.system(.body, design: .serif))
                    }
                } else {
                    let body = block.split(separator: "\n", maxSplits: 1, omittingEmptySubsequences: false)
                    Text(body.count > 1 ? String(body[1]).trimmingCharacters(in: .newlines) : block)
                        .font(Theme.mono)
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .padding(10)
                        .background(Theme.codeFill, in: RoundedRectangle(cornerRadius: 8))
                }
            }
        }
    }
}
