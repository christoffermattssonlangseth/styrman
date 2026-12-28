// Approvals that learn: the offer under an approval ("Always allow it here?")
// and the list of always-allow rules in the Rules sheet.

import SwiftUI

/// "You've allowed `cargo test` 6 times in styrman. Always allow it here?"
struct AllowSuggestionCard: View {
    let connection: DaemonConnection
    let pending: PendingAllowSuggestion
    /// The Mac's name, when there are several.
    var machine: String? = nil
    var inboxCard = false

    var body: some View {
        let title = machine.map { "Always allow? · \($0)" } ?? "Always allow?"
        let inlineTitle = inboxCard && Theme.selected.isCode
        return VStack(alignment: .leading, spacing: Theme.Spacing.sm) {
            HStack(spacing: 6) {
                Image(systemName: "checkmark.shield")
                    .font(.caption.weight(.medium))
                    .foregroundStyle(Theme.textSecondary)
                if !inlineTitle {
                    Text(title)
                        .font(.subheadline.weight(.semibold))
                        .foregroundStyle(Theme.textPrimary)
                }
            }
            Text(LocalizedStringKey(pending.suggestion.question))
                .font(.callout)
                .foregroundStyle(Theme.textPrimary)
                .fixedSize(horizontal: false, vertical: true)
            HStack(spacing: Theme.Spacing.sm) {
                Button("Always allow") {
                    withAnimation(Theme.Motion.snappy) { connection.acceptAllowSuggestion(pending) }
                }
                .buttonStyle(StyrmanPrimaryButtonStyle())
                .disabled(connection.state != .connected)
                Button("Not now") {
                    withAnimation(Theme.Motion.snappy) { connection.snoozeAllowSuggestion(pending) }
                }
                .buttonStyle(StyrmanSecondaryButtonStyle())
            }
            Text("Styrman answers these \u{201C}allow once\u{201D} for you and notes it in the session. Remove it any time in Rules.")
                .font(.caption)
                .foregroundStyle(Theme.textSecondary)
                .fixedSize(horizontal: false, vertical: true)
        }
        .padding(Theme.Spacing.md)
        .frame(maxWidth: .infinity, alignment: .leading)
        .styrmanCard(codeTitle: inboxCard ? title : nil)
        .accessibilityElement(children: .contain)
    }
}

/// The always-allow rules of one Mac, for the Rules sheet (personal mode).
struct AllowRulesSection: View {
    let connection: DaemonConnection

    private var enabled: Binding<Bool> {
        Binding(get: { connection.learnApprovals }, set: { connection.setLearnApprovals($0) })
    }

    var body: some View {
        Section {
            if !connection.allowRulesSupported {
                Text("Update Styrman on \(connection.host.isEmpty ? "this Mac" : connection.host) to use always-allow rules.")
                    .font(.callout)
                    .foregroundStyle(Theme.textSecondary)
            } else {
                Toggle("Answer by my rules", isOn: enabled)
                    .disabled(connection.state != .connected)
                if connection.allowRules.isEmpty {
                    Text(connection.allowRulesLoaded ? "No rules yet." : "Loading…")
                        .font(.callout)
                        .foregroundStyle(Theme.textSecondary)
                }
                ForEach(connection.allowRules) { rule in
                    VStack(alignment: .leading, spacing: 2) {
                        VStack(alignment: .leading, spacing: 2) {
                            Text(LocalizedStringKey(rule.label))
                                .font(.callout)
                                .foregroundStyle(connection.learnApprovals ? Theme.textPrimary : Theme.textSecondary)
                            Text("in \(rule.repoName)")
                                .font(.caption)
                                .foregroundStyle(Theme.textSecondary)
                        }
                        .accessibilityElement(children: .combine)
                        if rule.supportsWorktrees {
                            Toggle("Also in this repo's worktrees", isOn: Binding(
                                get: { rule.worktrees },
                                set: { connection.setAllowRuleWorktrees(rule, on: $0) }
                            ))
                            .disabled(connection.state != .connected)
                        }
                    }
                    .swipeActions {
                        Button("Remove", role: .destructive) { connection.deleteAllowRule(rule) }.tint(.red)
                    }
                    .contextMenu {
                        Button("Remove", systemImage: "trash", role: .destructive) { connection.deleteAllowRule(rule) }
                    }
                }
                .onDelete { offsets in
                    for rule in offsets.map({ connection.allowRules[$0] }) { connection.deleteAllowRule(rule) }
                }
            }
        } header: {
            Text("Always allow")
        } footer: {
            Text("After you've allowed the same kind of request in a repo \(AllowRules.suggestAfter) times and never denied it, Styrman offers to always allow it there. Requests a rule covers are answered \u{201C}allow once\u{201D} and noted in the session. Never deletes, chained commands, or risky ones like rm or git push.")
        }
        .onAppear { connection.getAllowRules() }
    }
}

/// "Don't ask me this again": the answers kept with "Always for this repo" on a
/// question, for the Rules sheet. Swipe to forget one.
struct SavedAnswersSection: View {
    let connection: DaemonConnection

    var body: some View {
        Section {
            if !connection.savedAnswersSupported {
                Text("Saved answers are kept by the owner of \(connection.host.isEmpty ? "this Mac" : connection.host). If that's you, update Styrman there.")
                    .font(.callout)
                    .foregroundStyle(Theme.textSecondary)
            } else {
                if connection.savedAnswers.isEmpty {
                    Text(connection.savedAnswersLoaded ? "No saved answers yet." : "Loading…")
                        .font(.callout)
                        .foregroundStyle(Theme.textSecondary)
                }
                ForEach(connection.savedAnswers) { answer in
                    VStack(alignment: .leading, spacing: 2) {
                        Text(answer.question)
                            .font(.callout)
                            .foregroundStyle(Theme.textPrimary)
                            .lineLimit(3)
                        Text("\(answer.answer) · in \(answer.repoName)")
                            .font(.caption)
                            .foregroundStyle(Theme.textSecondary)
                    }
                    .accessibilityElement(children: .combine)
                    .swipeActions {
                        Button("Forget", role: .destructive) { connection.forgetSavedAnswer(answer) }.tint(.red)
                    }
                    .contextMenu {
                        Button("Forget", systemImage: "trash", role: .destructive) { connection.forgetSavedAnswer(answer) }
                    }
                }
                .onDelete { offsets in
                    for answer in offsets.map({ connection.savedAnswers[$0] }) { connection.forgetSavedAnswer(answer) }
                }
                if connection.savedAnswersNext != nil {
                    Button("Show more") { connection.getMoreSavedAnswers() }
                        .disabled(connection.state != .connected)
                }
            }
        } header: {
            Text("Saved answers")
        } footer: {
            Text("Turn on \u{201C}Always for this repo\u{201D} when you answer a question, and Styrman gives the same answer when a new session in that repo asks it again, with a line in the session and an Undo. Never for yes/no confirmations, for questions about pushing, deleting, installing or sending, for typed answers, or when the options have changed.")
        }
        .onAppear { connection.getSavedAnswers() }
    }
}
