import Testing
@testable import Styrman

@Suite struct NextStepsTests {
    @Test func splitsTrailingDashBullets() {
        let input = """
        I updated the parser and all tests pass.

        Next:
        - Have Codex review the change
        - Ship it
        - Keep the old endpoint and retry
        """
        let result = NextSteps.split(input)
        #expect(result.body == "I updated the parser and all tests pass.")
        #expect(result.steps == [
            "Have Codex review the change",
            "Ship it",
            "Keep the old endpoint and retry",
        ])
    }

    @Test func supportsBoldHeadingCaseInsensitiveAndBulletVariants() {
        let star = "Done.\n\n**next:**\n* Run the full suite\n* Commit it\n"
        let r1 = NextSteps.split(star)
        #expect(r1.body == "Done.")
        #expect(r1.steps == ["Run the full suite", "Commit it"])

        let numbered = "Ready.\n\n### **NEXT**:\n1. Deploy to staging\n2. Roll back\n"
        let r2 = NextSteps.split(numbered)
        #expect(r2.body == "Ready.")
        #expect(r2.steps == ["Deploy to staging", "Roll back"])
    }

    @Test func ignoresMidAnswerNextBlockFollowedByMoreText() {
        let input = """
        First pass complete.

        Next:
        - Check edge cases
        - Add tests

        Actually, I already checked those and everything passes.
        """
        let result = NextSteps.split(input)
        #expect(result.body == input)
        #expect(result.steps.isEmpty)
    }

    @Test func rejectsMoreThanThreeItemsOrOverlongItem() {
        let four = """
        Summary.

        Next:
        - One
        - Two
        - Three
        - Four
        """
        #expect(NextSteps.split(four).steps.isEmpty)

        let longItem = String(repeating: "a", count: NextSteps.maxItemLength + 1)
        let overlong = "Summary.\n\nNext:\n- \(longItem)"
        #expect(NextSteps.split(overlong).steps.isEmpty)
    }

    @Test func returnsOriginalTextWhenNoNextBlock() {
        let plain = "All 137 tests pass.\n- No regressions\n- Clean diff"
        let result = NextSteps.split(plain)
        #expect(result.body == plain)
        #expect(result.steps.isEmpty)
    }
}
