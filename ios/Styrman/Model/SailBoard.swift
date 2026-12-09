import Foundation

/// A person's best run of the sailing game on a team-mode workspace's board.
struct SailEntry: Codable, Hashable, Identifiable, Sendable {
    let rank: Int
    /// The person's id.
    let person: String
    let name: String
    let miles: Double
    let coins: Int
    let atMs: Int64
    /// The phone's own person.
    var me: Bool = false

    var id: String { person }

    enum CodingKeys: String, CodingKey {
        case rank, person, name, miles, coins, atMs = "at_ms", me
    }

    init(rank: Int, person: String, name: String, miles: Double, coins: Int = 0, atMs: Int64 = 0, me: Bool = false) {
        self.rank = rank; self.person = person; self.name = name
        self.miles = miles; self.coins = coins; self.atMs = atMs; self.me = me
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        rank = try c.decode(Int.self, forKey: .rank)
        person = try c.decode(String.self, forKey: .person)
        name = try c.decode(String.self, forKey: .name)
        miles = try c.decode(Double.self, forKey: .miles)
        coins = try c.decodeIfPresent(Int.self, forKey: .coins) ?? 0
        atMs = try c.decodeIfPresent(Int64.self, forKey: .atMs) ?? 0
        me = try c.decodeIfPresent(Bool.self, forKey: .me) ?? false
    }
}

/// The sailing game's board for a session's workspace. `workspace` nil: no board
/// (no team mode, no workspace, or one you can't see), and runs stay on the phone.
struct SailBoard: Hashable, Sendable {
    let session: String
    let workspace: String?
    let entries: [SailEntry]
    /// Your place, also below the top ten.
    let place: Int?

    var exists: Bool { workspace != nil }

    /// The top few for the ready card.
    func top(_ n: Int = 5) -> [SailEntry] { Array(entries.prefix(n)) }

    /// "2nd of 4 in Harbour", for the aground card.
    var placeLine: String? {
        guard let place, let workspace else { return nil }
        return "\(Self.ordinal(place)) in \(workspace)"
    }

    static func ordinal(_ n: Int) -> String {
        let tens = n % 100, ones = n % 10
        let suffix = (11...13).contains(tens) ? "th" : ones == 1 ? "st" : ones == 2 ? "nd" : ones == 3 ? "rd" : "th"
        return "\(n)\(suffix)"
    }
}
