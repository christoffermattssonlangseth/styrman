import SwiftUI

/// "Give a goal…": a small sheet that sends the Lead session a goal. It sends the same
/// text as typing "Take this goal: …" into the session (see `GoalPrompt`).
struct GiveGoalForm: View {
    /// The Lead's name, if it has one; "Kapten" otherwise.
    let leadName: String?
    /// Sends the text. True when it was queued or sent, and the sheet then closes.
    let send: (String) -> Bool
    @Environment(\.dismiss) private var dismiss
    @State private var goal = ""
    @State private var budget = ""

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
            }
            .navigationTitle("Give a goal")
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button("Cancel", role: .cancel) { dismiss() }
                        .keyboardShortcut(.cancelAction)
                }
                ToolbarItem(placement: .confirmationAction) {
                    Button("Send") {
                        guard let prompt, send(prompt) else { return }
                        dismiss()
                    }
                    .disabled(prompt == nil)
                }
            }
        }
    }
}

/// Presents `GiveGoalForm` for a Lead session and sends the goal to that session. Used
/// where the session is a row's value (the Lead row), like `renameSession`.
struct GiveGoalSheet: ViewModifier {
    @Environment(Machines.self) private var machines
    @Binding var session: SessionSummary?

    func body(content: Content) -> some View {
        content.sheet(isPresented: Binding(get: { session != nil }, set: { if !$0 { session = nil } })) {
            if let s = session {
                GiveGoalForm(leadName: s.name) { text in
                    machines.connection(for: s.id).sendPrompt(session: s.id, text: text)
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
