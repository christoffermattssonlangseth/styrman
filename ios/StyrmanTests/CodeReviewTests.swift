import Foundation
import Testing
@testable import Styrman

@Suite struct CodeReviewTests {
    let added = ReviewLine(kind: .added, text: "    let retries = 5", new: 12)
    let removed = ReviewLine(kind: .removed, text: "    let retries = 3", old: 12)
    let context = ReviewLine(kind: .context, text: "fn upload() {", old: 10, new: 10)

    @Test func requestChangesMessage() {
        var review = ReviewDraft()
        review.note = "Looks close. "
        review.set("Why 5?", path: "src/upload.rs", lines: [added])
        review.set("Rename this", path: "src/lib.rs", lines: [context])
        #expect(ReviewMessage.compose(review) == """
        **Code review: changes requested** · 2 comments on 2 files

        Please address each comment below, then tell me briefly what you changed. \
        Line numbers are the new file's; "removed" lines use the old file's numbers.

        Overall: Looks close.

        **1. `src/upload.rs` line 12**
        ```diff
        +let retries = 5
        ```
        Why 5?

        **2. `src/lib.rs` line 10**
        ```diff
         fn upload() {
        ```
        Rename this
        """)
    }

    @Test func questionsAskForAnswersNotChanges() {
        var review = ReviewDraft(kind: .questions)
        review.set("why?", path: "a.swift", lines: [removed])
        let msg = ReviewMessage.compose(review)
        #expect(msg.hasPrefix("**Code review: questions** · 1 comment on 1 file\n\n"))
        #expect(msg.contains("Don't change any code yet."))
        #expect(msg.contains("**1. `a.swift` removed line 12**\n```diff\n-let retries = 3\n```\nwhy?"))
        #expect(!msg.contains("Overall:"))
        #expect(ReviewMessage.isReview(msg))
        #expect(!ReviewMessage.isReview("Code review: please"))
    }

    @Test func rangesUseTheNewSideAndFallBackToTheOld() {
        let range = ReviewComment(path: "x", lines: [context, removed, added,
                                                     ReviewLine(kind: .added, text: "", new: 13)], text: "")
        #expect(range.lineRef == "lines 10–13")
        let gone = ReviewComment(path: "x", lines: [removed, ReviewLine(kind: .removed, text: "", old: 13)], text: "")
        #expect(gone.lineRef == "removed lines 12–13")
        // An agent's edit (no git hunks) has no numbers.
        let unnumbered = ReviewComment(path: "x", lines: [ReviewLine(kind: .added, text: "y")], text: "")
        #expect(unnumbered.lineRef == nil && unnumbered.place == "`x`")
    }

    @Test func commentsGoInFileThenLineOrder() {
        var review = ReviewDraft()
        review.set("b late", path: "b", lines: [added])
        review.set("a", path: "a", lines: [context])
        review.set("b early", path: "b", lines: [context])
        #expect(ReviewMessage.sorted(review.comments).map(\.text) == ["b early", "b late", "a"])
    }

    @Test func sharedIndentationIsDropped() {
        var review = ReviewDraft()
        review.set("x", path: "f", lines: [
            ReviewLine(kind: .context, text: "    if a {", new: 1),
            ReviewLine(kind: .added, text: "        b()", new: 2),
            ReviewLine(kind: .added, text: "", new: 3),
        ])
        #expect(ReviewMessage.compose(review).contains("```diff\n if a {\n+    b()\n+\n```"))
    }

    @Test func longQuotesAreCut() {
        let long = ReviewLine(kind: .added, text: String(repeating: "x", count: 300), new: 1)
        let many = (1...15).map { (n: Int) in ReviewLine(kind: .added, text: "l\(n)", new: n) }
        var review = ReviewDraft()
        review.set("long", path: "f", lines: [long])
        review.set("many", path: "g", lines: many)
        let msg = ReviewMessage.compose(review)
        #expect(msg.contains("+" + String(repeating: "x", count: 200) + "…\n"))
        #expect(msg.contains("+l12\n … (3 more lines)\n```"))
        #expect(!msg.contains("+l13"))
    }

    @Test func editAndDelete() {
        var review = ReviewDraft()
        review.set("first", path: "f", lines: [added])
        let id = review.comments[0].id
        review.set("  changed\n", path: "f", lines: [added], existing: id)
        #expect(review.comments.map(\.text) == ["changed"])
        #expect(review.comments(on: "f", at: added).count == 1)
        #expect(review.comments(on: "f", at: removed).isEmpty)
        review.set("", path: "f", lines: [added], existing: id)
        #expect(review.comments.isEmpty)
        review.set("   ", path: "f", lines: [added])
        #expect(review.comments.isEmpty)
    }

    @Test func draftsSurviveARestartPerSession() throws {
        let defaults = try #require(UserDefaults(suiteName: "CodeReviewTests.\(UUID().uuidString)"))
        var review = ReviewDraft(note: "overall", kind: .questions)
        review.set("why?", path: "f", lines: [added])
        review.save(session: "s1", defaults: defaults)
        #expect(ReviewDraft.load(session: "s1", defaults: defaults) == review)
        #expect(ReviewDraft.load(session: "s2", defaults: defaults).isEmpty)
        // Sent (cleared): nothing left behind.
        ReviewDraft().save(session: "s1", defaults: defaults)
        #expect(defaults.data(forKey: ReviewDraft.key("s1")) == nil)
    }
}
