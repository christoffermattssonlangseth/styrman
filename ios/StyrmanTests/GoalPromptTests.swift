import Foundation
import Testing
@testable import Styrman

@Suite("GoalPrompt")
struct GoalPromptTests {
    @Test func plainGoalIsTheOpenerPlusGoal() {
        #expect(GoalPrompt.text(goal: "Ship the sync fix") == "Take this goal: Ship the sync fix")
        #expect(GoalPrompt.text(goal: "Ship it", budget: .empty) == "Take this goal: Ship it")
    }

    @Test func budgetIsAppendedInDollars() {
        #expect(GoalPrompt.text(goal: "Ship it", budget: .cents(500)) == "Take this goal: Ship it Budget $5.")
        #expect(GoalPrompt.text(goal: "Ship it", budget: .cents(1250)) == "Take this goal: Ship it Budget $12.50.")
        #expect(GoalPrompt.text(goal: "Ship it", budget: .cents(1205)) == "Take this goal: Ship it Budget $12.05.")
        #expect(GoalPrompt.text(goal: "Ship it", budget: .cents(5)) == "Take this goal: Ship it Budget $0.05.")
    }

    @Test func trimsWhitespaceAndKeepsNewlines() {
        let text = GoalPrompt.text(goal: "  \n Fix the login\n\n- add tests too  \n", budget: .cents(2000))
        #expect(text == "Take this goal: Fix the login\n\n- add tests too Budget $20.")
    }

    @Test func emptyGoalHasNoPrompt() {
        #expect(GoalPrompt.text(goal: "") == nil)
        #expect(GoalPrompt.text(goal: " \n\t ", budget: .cents(500)) == nil)
    }

    @Test func invalidBudgetIsNotWrittenIntoThePrompt() {
        #expect(GoalPrompt.text(goal: "Ship it", budget: .invalid) == "Take this goal: Ship it")
    }

    @Test func budgetFieldParsing() {
        #expect(GoalBudgetInput(field: "") == .empty)
        #expect(GoalBudgetInput(field: "   ") == .empty)
        #expect(GoalBudgetInput(field: "5") == .cents(500))
        #expect(GoalBudgetInput(field: " 12.5 ") == .cents(1250))
        #expect(GoalBudgetInput(field: "12.50") == .cents(1250))
        #expect(GoalBudgetInput(field: "0.05") == .cents(5))
        #expect(GoalBudgetInput(field: "5.") == .cents(500))
        #expect(GoalBudgetInput(field: ".5") == .cents(50))
    }

    @Test func unusableBudgetFieldsAreInvalid() {
        for field in ["0", "0.00", "-3", "1,5", "5.555", "abc", ".", "1e3", "1000001", "12345678"] {
            #expect(GoalBudgetInput(field: field) == .invalid, "\(field)")
        }
    }
}
