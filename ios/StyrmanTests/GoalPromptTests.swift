import Foundation
import Testing
@testable import Styrman

/// Fixed, so the budget tests don't depend on the Mac's region (a Swedish one types ",").
private let en = Locale(identifier: "en_US")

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
        #expect(GoalBudgetInput(field: "", locale: en) == .empty)
        #expect(GoalBudgetInput(field: "   ", locale: en) == .empty)
        #expect(GoalBudgetInput(field: "5", locale: en) == .cents(500))
        #expect(GoalBudgetInput(field: " 12.5 ", locale: en) == .cents(1250))
        #expect(GoalBudgetInput(field: "12.50", locale: en) == .cents(1250))
        #expect(GoalBudgetInput(field: "0.05", locale: en) == .cents(5))
        #expect(GoalBudgetInput(field: "5.", locale: en) == .cents(500))
        #expect(GoalBudgetInput(field: ".5", locale: en) == .cents(50))
    }

    @Test func unusableBudgetFieldsAreInvalid() {
        for field in ["0", "0.00", "-3", "1,5", "5.555", "abc", ".", "1e3", "1000001", "12345678"] {
            #expect(GoalBudgetInput(field: field, locale: en) == .invalid, "\(field)")
        }
    }

    @Test func swedishKeyboardCommaIsTheDecimalSeparator() {
        let sv = Locale(identifier: "sv_SE")
        #expect(GoalBudgetInput(field: "12,50", locale: sv) == .cents(1250))
        #expect(GoalBudgetInput(field: "12,5", locale: sv) == .cents(1250))
        #expect(GoalPrompt.text(goal: "Ship it", budget: GoalBudgetInput(field: "12,50", locale: sv))
                == "Take this goal: Ship it Budget $12.50.")
        // A dot still works in Swedish, and a comma is not a separator in English.
        #expect(GoalBudgetInput(field: "12.50", locale: sv) == .cents(1250))
        #expect(GoalBudgetInput(field: "12,50", locale: Locale(identifier: "en_US")) == .invalid)
        #expect(GoalBudgetInput(field: "1,000", locale: sv) == .invalid)
    }

    @Test func goalEligibilityOneRule() {
        func blocked(lead: Bool = true, done: Bool = false, prompts: Bool = true,
                     known: Bool = true, team: Bool = false, owner: Bool = false) -> String? {
            GoalEligibility.blocker(isLead: lead, finished: done, acceptsPrompts: prompts,
                                    teamModeKnown: known, teamMode: team, isOwner: owner)
        }
        #expect(blocked() == nil)
        // Personal mode: any paired device may give a goal.
        #expect(blocked(team: false, owner: false) == nil)
        // Team mode: only the Team Owner.
        #expect(blocked(team: true, owner: true) == nil)
        #expect(blocked(team: true, owner: false) == "Only the team owner can give this Lead a goal.")
        #expect(blocked(lead: false) != nil)
        #expect(blocked(done: true) != nil)
        #expect(blocked(prompts: false) == "This Lead doesn't take messages from here.")
    }

    @Test func unknownTeamModeIsNotConfirmedPersonal() {
        func blocked(known: Bool, team: Bool = false, owner: Bool = false) -> String? {
            GoalEligibility.blocker(isLead: true, finished: false, acceptsPrompts: true,
                                    teamModeKnown: known, teamMode: team, isOwner: owner)
        }
        // Before the daemon answers, the entry stays off and Send says "Checking…".
        #expect(blocked(known: false) == "Checking…")
        #expect(blocked(known: false, team: false) == "Checking…")
        // A known owner may give a goal even before the answer is in.
        #expect(blocked(known: false, team: true, owner: true) == nil)
        // Once the daemon says Personal, or Team with an owner, it opens.
        #expect(blocked(known: true, team: false) == nil)
        #expect(blocked(known: true, team: true, owner: true) == nil)
        #expect(blocked(known: true, team: true, owner: false) == "Only the team owner can give this Lead a goal.")
    }
}
