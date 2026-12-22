import Foundation

/// The budget typed into "Give a goal…": left empty, a positive amount in cents, or
/// something that is not a positive dollar amount with at most two decimals.
enum GoalBudgetInput: Equatable {
    /// Left empty: the daemon's default budget applies.
    case empty
    /// A positive amount, in cents.
    case cents(Int)
    /// Typed, but not usable ("0", "-3", "1,5", "5.555", …).
    case invalid

    /// `locale` decides which decimal separator the keyboard types ("," in Swedish). A dot
    /// is accepted too, whatever the locale.
    init(field: String, locale: Locale = .current) {
        let text = field.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !text.isEmpty else {
            self = .empty
            return
        }
        let localeSeparator = (locale.decimalSeparator ?? ".").first ?? "."
        let parts = text.split(maxSplits: 1, omittingEmptySubsequences: false) {
            $0 == "." || $0 == localeSeparator
        }
        let whole = parts[0]
        let fraction = parts.count > 1 ? parts[1] : ""
        guard !(whole.isEmpty && fraction.isEmpty), fraction.count <= 2,
              whole.count <= 7, whole.allSatisfy(Self.isDigit), fraction.allSatisfy(Self.isDigit)
        else {
            self = .invalid
            return
        }
        let dollars = whole.isEmpty ? 0 : (Int(whole) ?? 0)
        guard dollars <= 1_000_000 else {
            self = .invalid
            return
        }
        // ".5" is 50 cents: one fraction digit counts as tenths.
        let fractionCents = fraction.isEmpty ? 0 : (Int(fraction) ?? 0) * (fraction.count == 1 ? 10 : 1)
        let cents = dollars * 100 + fractionCents
        self = cents > 0 ? .cents(cents) : .invalid
    }

    private static func isDigit(_ c: Character) -> Bool { c >= "0" && c <= "9" }
}

/// The message that hands a goal to the Lead session. The daemon reads a message that
/// starts with "Take this goal:" as the owner's goal (crates/styrd/src/briefs.rs), and a
/// "$<n>" in it as the budget the owner named (docs/lead.md).
enum GoalPrompt {
    static let opener = "Take this goal:"

    /// The text to send, or nil when the goal is empty once trimmed. Surrounding
    /// whitespace goes; the goal's own newlines stay. A budget adds " Budget $<n>."
    static func text(goal: String, budget: GoalBudgetInput = .empty) -> String? {
        let goal = goal.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !goal.isEmpty else { return nil }
        var text = "\(opener) \(goal)"
        if case .cents(let cents) = budget {
            let dollars = cents / 100
            let rest = cents % 100
            let pad = rest < 10 ? "0" : ""
            let amount = rest == 0 ? "\(dollars)" : "\(dollars).\(pad)\(rest)"
            text += " Budget $\(amount)."
        }
        return text
    }
}

/// Whether a session can take a goal from this device: one rule for the detail menu,
/// the Lead row's menu and swipe, and the Send in the sheet.
enum GoalEligibility {
    /// Why the session can't take a goal from here, or nil when it can. Team mode
    /// needs the Team Owner: only the owner's goal becomes the Lead's brief
    /// (crates/styrd/src/briefs.rs). In Personal mode any paired device may give one.
    /// While the mode is not yet known (`teamModeKnown` false) only a known owner may
    /// give one: an unknown mode is not a confirmed Personal mode.
    static func blocker(isLead: Bool, finished: Bool, acceptsPrompts: Bool,
                        teamModeKnown: Bool, teamMode: Bool, isOwner: Bool) -> String? {
        guard isLead, !finished else { return "Goals go to a live Lead session." }
        guard acceptsPrompts else { return "This Lead doesn't take messages from here." }
        guard isOwner || teamModeKnown else { return "Checking…" }
        guard !teamMode || isOwner else { return "Only the team owner can give this Lead a goal." }
        return nil
    }
}

