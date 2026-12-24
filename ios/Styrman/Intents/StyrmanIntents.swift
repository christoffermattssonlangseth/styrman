// "Hey Siri, ask Styrman": three shortcuts, also offered to the Action button.
// They answer by voice without opening the app; approvals stay in the app.

import AppIntents

struct WhatsGoingOnIntent: AppIntent {
    static let title: LocalizedStringResource = "What's going on"
    static let description = IntentDescription("What needs you, what is moving and what is ready.")

    func perform() async throws -> some IntentResult & ProvidesDialog {
        let answer = await SiriStatus.answer(\.text)
        return .result(dialog: "\(answer)")
    }
}

struct WhatNeedsMeIntent: AppIntent {
    static let title: LocalizedStringResource = "What needs me"
    static let description = IntentDescription("Reads the request that has waited longest.")

    func perform() async throws -> some IntentResult & ProvidesDialog {
        let answer = await SiriStatus.answer { SiriAnswer.needs($0) }
        return .result(dialog: "\(answer)")
    }
}

struct TellLeadIntent: AppIntent {
    static let title: LocalizedStringResource = "Tell the Lead"
    static let description = IntentDescription("Dictate a message and send it to your Lead.")
    /// It can set agents working, so like replying from a notification it needs
    /// the phone unlocked.
    static let authenticationPolicy: IntentAuthenticationPolicy = .requiresAuthentication

    @Parameter(title: "Message", requestValueDialog: "What should I tell the Lead?")
    var message: String

    func perform() async throws -> some IntentResult & ProvidesDialog {
        let answer = await SiriStatus.tellLead(message)
        return .result(dialog: "\(answer)")
    }
}

struct StyrmanShortcuts: AppShortcutsProvider {
    static var appShortcuts: [AppShortcut] {
        AppShortcut(
            intent: WhatsGoingOnIntent(),
            phrases: [
                "Ask \(.applicationName) what's going on",
                "What's going on in \(.applicationName)",
                "Ask \(.applicationName)",
            ],
            shortTitle: "What's going on",
            systemImageName: "waveform"
        )
        AppShortcut(
            intent: TellLeadIntent(),
            phrases: [
                "Tell the Lead in \(.applicationName)",
                "Tell the \(.applicationName) Lead",
            ],
            shortTitle: "Tell the Lead",
            systemImageName: "paperplane"
        )
        AppShortcut(
            intent: WhatNeedsMeIntent(),
            phrases: [
                "What needs me in \(.applicationName)",
                "Ask \(.applicationName) what needs me",
            ],
            shortTitle: "What needs me",
            systemImageName: "exclamationmark.bubble"
        )
    }
}
