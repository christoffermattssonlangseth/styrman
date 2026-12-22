import SwiftUI

extension DaemonConnection {
    /// Why `session` can't take a goal from this device, or nil when it can. The one
    /// rule behind the detail menu, the Lead row's menu and swipe, and the sheet's Send.
    func goalBlocker(for session: SessionSummary?) -> String? {
        guard let session else { return "This session is no longer shared." }
        return GoalEligibility.blocker(
            isLead: session.role == "lead", finished: session.status == .done,
            acceptsPrompts: session.acceptsPrompts, teamModeKnown: teamModeKnown,
            teamMode: teamModeSupported, isOwner: isTeamOwner)
    }
}

/// "Give a goal…": a small sheet that sends the Lead session a goal. It sends the same
/// text as typing "Take this goal: …" into the session (see `GoalPrompt`).
struct GiveGoalForm: View {
    /// The Lead's name, if it has one; "Kapten" otherwise.
    let leadName: String?
    /// Read again on Send: the reason when the session can no longer take the goal.
    let blocker: () -> String?
    /// Sends the text. True when it was queued or sent, and the sheet then closes.
    let send: (String) -> Bool
    @Environment(\.dismiss) private var dismiss
    @State private var goal = ""
    @State private var budget = ""
    /// Why the last Send was refused. The draft stays as it is.
    @State private var refusal: String?

    private var budgetInput: GoalBudgetInput { GoalBudgetInput(field: budget) }
    private var budgetInvalid: Bool { budgetInput == .invalid }
    /// Nil while the goal is empty or the budget is typed but unusable.
    private var prompt: String? {
        budgetInvalid ? nil : GoalPrompt.text(goal: goal, budget: budgetInput)
    }

    var body: some View {
        NavigationStack {
            Form {
                Section {
                    TextField("What should \(leadName ?? "Kapten") get done?", text: $goal, axis: .vertical)
                        .lineLimit(4...12)
                        .accessibilityIdentifier("goal-text")
                } header: {
                    Text("Goal")
                }
                Section {
                    TextField("Optional", text: $budget)
                        #if os(iOS)
                        .keyboardType(.decimalPad)
                        #endif
                        .accessibilityIdentifier("goal-budget")
                } header: {
                    Text("Budget ($)")
                } footer: {
                    Text(budgetInvalid
                         ? "Enter a dollar amount above zero, like 5 or 12.50."
                         : "Leave empty for the default budget.")
                }
                if let refusal {
                    Section {
                        Text(refusal)
                            .foregroundStyle(.red)
                            .accessibilityIdentifier("goal-refusal")
                    }
                }
            }
            .navigationTitle("Give a goal")
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button("Cancel", role: .cancel) { dismiss() }
                        .keyboardShortcut(.cancelAction)
                }
                ToolbarItem(placement: .confirmationAction) {
                    Button("Send") {
                        if let reason = blocker() {
                            refusal = reason
                            return
                        }
                        guard let prompt, send(prompt) else { return }
                        dismiss()
                    }
                    .disabled(prompt == nil)
                }
            }
        }
    }
}

/// Presents `GiveGoalForm` for a Lead session and sends the goal to that session. The
/// session is looked up again on every use, so a change while the sheet is open counts.
struct GiveGoalSheet: ViewModifier {
    @Environment(Machines.self) private var machines
    @Binding var session: SessionSummary?

    func body(content: Content) -> some View {
        content.sheet(isPresented: Binding(get: { session != nil }, set: { if !$0 { session = nil } })) {
            if let id = session?.id {
                GiveGoalForm(leadName: session?.name, blocker: {
                    let c = machines.connection(for: id)
                    return c.goalBlocker(for: c.session(id))
                }) { text in
                    machines.connection(for: id).sendPrompt(session: id, text: text)
                }
            }
        }
    }
}

extension View {
    func giveGoal(_ session: Binding<SessionSummary?>) -> some View {
        modifier(GiveGoalSheet(session: session))
    }
}
