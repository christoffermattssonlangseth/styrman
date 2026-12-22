// Wire types for tasks for people (see docs/card-deck.md, "Tasks for people"):
// the queue (`GET /v1/tasks`), one task's items and answers, and the answer
// values per type. Decoding is tolerant: a type, item, field or route this app
// doesn't know decodes to `.unknown`, so a newer Mac's task still lists (and
// says "open it on the Mac or update the app") instead of breaking the list.

import Foundation

/// What a task asks for. `.unknown` keeps a newer Mac's types listable.
enum TaskKind: Hashable, Sendable {
    case swipe, pick, compare, form, approve
    case unknown(String)

    init(raw: String) {
        switch raw {
        case "swipe": self = .swipe
        case "pick": self = .pick
        case "compare": self = .compare
        case "form": self = .form
        case "approve": self = .approve
        default: self = .unknown(raw)
        }
    }

    var raw: String {
        switch self {
        case .swipe: "swipe"
        case .pick: "pick"
        case .compare: "compare"
        case .form: "form"
        case .approve: "approve"
        case .unknown(let s): s
        }
    }

    var displayName: String {
        switch self {
        case .swipe: "Swipe"
        case .pick: "Pick"
        case .compare: "Compare"
        case .form: "Form"
        case .approve: "Approve"
        case .unknown: "Task"
        }
    }

    var symbol: String {
        switch self {
        case .swipe: "square.stack.3d.up.fill"
        case .pick: "checklist"
        case .compare: "rectangle.split.2x1"
        case .form: "list.bullet.rectangle"
        case .approve: "checkmark.seal"
        case .unknown: "questionmark.square.dashed"
        }
    }

    var isKnown: Bool {
        if case .unknown = self { return false }
        return true
    }
}

extension TaskKind: Codable {
    init(from decoder: Decoder) throws {
        self.init(raw: try decoder.singleValueContainer().decode(String.self))
    }

    func encode(to encoder: Encoder) throws {
        var c = encoder.singleValueContainer()
        try c.encode(raw)
    }
}

/// Who a task is for: `{"kind":"me"}`, `{"kind":"person","id":…}`, `{"kind":"team","id":…}`.
enum TaskRoute: Hashable, Sendable {
    case me
    case person(String)
    case team(String)
    case unknown(String)

    var isTeam: Bool {
        if case .team = self { return true }
        return false
    }
}

extension TaskRoute: Codable {
    private enum CodingKeys: String, CodingKey { case kind, id }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        let kind = (try? c.decode(String.self, forKey: .kind)) ?? ""
        let id = (try? c.decodeIfPresent(String.self, forKey: .id)) ?? nil
        switch (kind, id) {
        case ("me", _): self = .me
        case ("person", let id?): self = .person(id)
        case ("team", let id?): self = .team(id)
        default: self = .unknown(kind)
        }
    }

    func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        switch self {
        case .me: try c.encode("me", forKey: .kind)
        case .person(let id): try c.encode("person", forKey: .kind); try c.encode(id, forKey: .id)
        case .team(let id): try c.encode("team", forKey: .kind); try c.encode(id, forKey: .id)
        case .unknown(let kind): try c.encode(kind, forKey: .kind)
        }
    }
}

/// Plain JSON for tasks: no key conversion, because answer values and form field
/// ids are the poster's own keys and must pass through untouched.
enum TasksJSON {
    static var decoder: JSONDecoder { JSONDecoder() }
    static var encoder: JSONEncoder {
        let e = JSONEncoder()
        e.outputFormatting = [.sortedKeys]
        return e
    }
}

/// An `InboxClaim` as it appears inside a task summary (snake_case keys, decoded
/// without a key strategy).
private struct TaskWireClaim: Decodable {
    struct Note: Decodable {
        let id: String
        let authorId: String
        let authorName: String
        let text: String
        let createdMs: Int64
        enum CodingKeys: String, CodingKey {
            case id, text
            case authorId = "author_id", authorName = "author_name", createdMs = "created_ms"
        }
    }

    let itemKind: ClaimKind
    let itemId: String
    let claimedBy: String
    let claimedByName: String
    let claimedMs: Int64
    let handedBy: String?
    let handedByName: String?
    let notes: [Note]?
    private let coverage: Coverage?

    private struct Coverage: Decodable, Sendable {
        let claimerId: String
        let coverId: String
        let coverName: String
        let expiresMs: Int64

        enum CodingKeys: String, CodingKey {
            case claimerId = "claimer_id", coverId = "cover_id", coverName = "cover_name", expiresMs = "expires_ms"
        }

        var claimCoverage: ClaimCoverage {
            ClaimCoverage(claimerId: claimerId, coverId: coverId, coverName: coverName, expiresMs: expiresMs)
        }
    }

    enum CodingKeys: String, CodingKey {
        case notes, coverage
        case itemKind = "item_kind", itemId = "item_id", claimedBy = "claimed_by"
        case claimedByName = "claimed_by_name", claimedMs = "claimed_ms"
        case handedBy = "handed_by", handedByName = "handed_by_name"
    }

    var claim: InboxClaim {
        InboxClaim(
            itemKind: itemKind, itemId: itemId, claimedBy: claimedBy, claimedByName: claimedByName,
            claimedMs: claimedMs, handedBy: handedBy, handedByName: handedByName,
            notes: (notes ?? []).map {
                ClaimNote(id: $0.id, authorId: $0.authorId, authorName: $0.authorName, text: $0.text, createdMs: $0.createdMs)
            },
            coverage: coverage?.claimCoverage
        )
    }
}

/// One task in the queue (`TaskSummary` in styr-core).
struct TaskSummary: Decodable, Sendable, Identifiable, Equatable {
    let id: String
    var title: String
    var source: String
    var kind: TaskKind
    var route: TaskRoute
    var dueMs: Int64?
    var createdMs: Int64
    var state: DeckState
    var answered: Int
    var total: Int
    var claim: InboxClaim?
    var labels: DeckLabels?
    /// The daemon's word on the folder ("disk not connected?"), when it has one.
    var notice: String?
    /// Whether this viewer can share it by browser link; nil from older daemons.
    var shareable: Bool?
    /// Whether a browser link reaches it now; nil from older daemons.
    var shared: Bool?
    /// Whether this viewer can return it for revision now; nil when not, and from older daemons.
    var returnable: Bool?
    /// Set once it was returned for revision (its state is then cancelled).
    var returned: TaskReturn?
    /// The task that replaced this returned one.
    var successor: String?
    /// The returned task this one replaces, and why it was returned.
    var revises: TaskRevision?

    enum CodingKeys: String, CodingKey {
        case id, title, source, route, state, answered, total, claim, labels, notice, shareable, shared
        case returnable, returned, successor, revises
        case kind = "type"
        case dueMs = "due_ms"
        case createdMs = "created_ms"
    }

    init(id: String, title: String, source: String, kind: TaskKind, route: TaskRoute = .me,
         dueMs: Int64? = nil, createdMs: Int64, state: DeckState = .open, answered: Int = 0,
         total: Int, claim: InboxClaim? = nil, labels: DeckLabels? = nil, notice: String? = nil) {
        self.id = id
        self.title = title
        self.source = source
        self.kind = kind
        self.route = route
        self.dueMs = dueMs
        self.createdMs = createdMs
        self.state = state
        self.answered = answered
        self.total = total
        self.claim = claim
        self.labels = labels
        self.notice = notice
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        id = try c.decode(String.self, forKey: .id)
        title = (try? c.decodeIfPresent(String.self, forKey: .title)) ?? id
        source = (try? c.decodeIfPresent(String.self, forKey: .source)) ?? ""
        kind = (try? c.decodeIfPresent(TaskKind.self, forKey: .kind)) ?? .unknown("")
        route = (try? c.decodeIfPresent(TaskRoute.self, forKey: .route)) ?? .me
        dueMs = (try? c.decodeIfPresent(Int64.self, forKey: .dueMs)) ?? nil
        createdMs = (try? c.decodeIfPresent(Int64.self, forKey: .createdMs)) ?? 0
        // A state this app doesn't know is treated as closed (read-only), not as a failure.
        state = (try? c.decodeIfPresent(DeckState.self, forKey: .state)) ?? .cancelled
        answered = (try? c.decodeIfPresent(Int.self, forKey: .answered)) ?? 0
        total = (try? c.decodeIfPresent(Int.self, forKey: .total)) ?? 0
        claim = ((try? c.decodeIfPresent(TaskWireClaim.self, forKey: .claim)) ?? nil)?.claim
        labels = (try? c.decodeIfPresent(DeckLabels.self, forKey: .labels)) ?? nil
        notice = (try? c.decodeIfPresent(String.self, forKey: .notice)) ?? nil
        shareable = (try? c.decodeIfPresent(Bool.self, forKey: .shareable)) ?? nil
        shared = (try? c.decodeIfPresent(Bool.self, forKey: .shared)) ?? nil
        returnable = (try? c.decodeIfPresent(Bool.self, forKey: .returnable)) ?? nil
        returned = (try? c.decodeIfPresent(TaskReturn.self, forKey: .returned)) ?? nil
        successor = (try? c.decodeIfPresent(String.self, forKey: .successor)) ?? nil
        revises = (try? c.decodeIfPresent(TaskRevision.self, forKey: .revises)) ?? nil
    }

    var remaining: Int { max(0, total - answered) }
    var isOpen: Bool { state == .open }
    var canReturn: Bool { isOpen && returnable == true }
    /// "Revised: Include the baseline image", on the replacement of a returned task.
    var revisedLine: String? { revises.map { "Revised: \($0.reason)" } }

    func isOverdue(nowMs: Int64) -> Bool {
        guard isOpen, let dueMs else { return false }
        return dueMs < nowMs
    }

    /// "Pictor · Pick · 3/10"
    var detailLine: String {
        [source.isEmpty ? nil : source, kind.displayName, "\(answered)/\(total)"]
            .compactMap { $0 }
            .joined(separator: " · ")
    }

    /// The claim kind the daemon uses for this task: legacy decks keep `deck`.
    var claimKind: ClaimKind { claim?.itemKind ?? .task }
}

/// Who sent a task back to the agent that posted it, and why.
struct TaskReturn: Codable, Sendable, Equatable {
    var reason: String
    var by: String
    var atMs: Int64

    enum CodingKeys: String, CodingKey {
        case reason, by
        case atMs = "at_ms"
    }

    /// The daemon's limit, in characters (`MAX_RETURN_REASON`).
    static let maxReason = 500

    /// The reason as it is sent (trimmed), or nil when it's empty or too long.
    static func sendable(_ reason: String) -> String? {
        let text = reason.trimmingCharacters(in: .whitespacesAndNewlines)
        return text.isEmpty || text.unicodeScalars.count > maxReason ? nil : text
    }
}

struct TaskRevision: Codable, Sendable, Equatable {
    var id: String
    var reason: String
}

struct TaskList: Decodable, Sendable, Equatable {
    let tasks: [TaskSummary]
    /// The opaque cursor ("ms:id") for the next page of closed tasks; absent when there are no more.
    let nextClosedBefore: String?

    init(tasks: [TaskSummary], nextClosedBefore: String? = nil) {
        self.tasks = tasks
        self.nextClosedBefore = nextClosedBefore
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        tasks = try c.decodeIfPresent(Lossy<TaskSummary>.self, forKey: .tasks)?.values ?? []
        nextClosedBefore = (try? c.decodeIfPresent(String.self, forKey: .nextClosedBefore)) ?? nil
    }

    private enum CodingKeys: String, CodingKey {
        case tasks
        case nextClosedBefore = "next_closed_before"
    }
}

/// A pick option or one side of a compare: text and/or an image (fetched by index and slot).
struct TaskOption: Codable, Sendable, Equatable, Identifiable {
    let id: String
    let text: String?
    let image: String?

    init(id: String, text: String? = nil, image: String? = nil) {
        self.id = id
        self.text = text
        self.image = image
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        id = (try? c.decodeIfPresent(String.self, forKey: .id)) ?? ""
        text = (try? c.decodeIfPresent(String.self, forKey: .text)) ?? nil
        image = (try? c.decodeIfPresent(String.self, forKey: .image)) ?? nil
    }

    var hasImage: Bool { !(image ?? "").isEmpty }

    var displayText: String? {
        guard let t = text?.trimmingCharacters(in: .whitespacesAndNewlines), !t.isEmpty else { return nil }
        return t
    }
}

/// One field of a form.
struct TaskField: Codable, Sendable, Equatable, Identifiable {
    enum Kind: Equatable, Sendable {
        case text, number, yesNo
        case choice([String])
        case unknown(String)
    }

    let id: String
    let label: String
    let required: Bool
    let kind: Kind

    init(id: String, label: String, required: Bool = false, kind: Kind) {
        self.id = id
        self.label = label
        self.required = required
        self.kind = kind
    }

    private enum CodingKeys: String, CodingKey { case id, label, required, type, options }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        id = try c.decode(String.self, forKey: .id)
        label = (try? c.decodeIfPresent(String.self, forKey: .label)) ?? id
        required = (try? c.decodeIfPresent(Bool.self, forKey: .required)) ?? false
        let type = (try? c.decodeIfPresent(String.self, forKey: .type)) ?? ""
        switch type {
        case "text": kind = .text
        case "number": kind = .number
        case "yes_no": kind = .yesNo
        case "choice": kind = .choice((try? c.decodeIfPresent([String].self, forKey: .options)) ?? [])
        default: kind = .unknown(type)
        }
    }

    func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        try c.encode(id, forKey: .id)
        try c.encode(label, forKey: .label)
        try c.encode(required, forKey: .required)
        switch kind {
        case .text: try c.encode("text", forKey: .type)
        case .number: try c.encode("number", forKey: .type)
        case .yesNo: try c.encode("yes_no", forKey: .type)
        case .choice(let o): try c.encode("choice", forKey: .type); try c.encode(o, forKey: .options)
        case .unknown(let t): try c.encode(t, forKey: .type)
        }
    }
}

/// A specific saved result version to approve.
struct TaskResultRef: Codable, Sendable, Equatable {
    let id: String
    let version: Int
}

/// One item of a task. Its index in `TaskDetail.items` is what assets are fetched by.
struct TaskItem: Codable, Sendable, Equatable, Identifiable {
    enum Content: Equatable, Sendable {
        case swipe(image: String?, context: String?, channel: String?, sample: String?)
        case pick(options: [TaskOption], multiple: Bool)
        case compare(a: TaskOption, b: TaskOption)
        case form(fields: [TaskField])
        case approve(file: String?, result: TaskResultRef?)
        case unknown(String)
    }

    let id: String
    let prompt: String?
    let content: Content

    init(id: String, prompt: String? = nil, content: Content) {
        self.id = id
        self.prompt = prompt
        self.content = content
    }

    private enum CodingKeys: String, CodingKey {
        case id, prompt, type, image, context, channel, sample, options, multiple, a, b, fields, file, result
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        id = (try? c.decodeIfPresent(String.self, forKey: .id)) ?? ""
        prompt = (try? c.decodeIfPresent(String.self, forKey: .prompt)) ?? nil
        let type = (try? c.decodeIfPresent(String.self, forKey: .type)) ?? ""
        // Each shape decodes on its own; one that doesn't (a newer field shape) becomes
        // `.unknown`, keeping the item's index so the others still fetch the right assets.
        func str(_ k: CodingKeys) -> String? { (try? c.decodeIfPresent(String.self, forKey: k)) ?? nil }
        switch type {
        case "swipe":
            content = .swipe(image: str(.image), context: str(.context), channel: str(.channel), sample: str(.sample))
        case "pick":
            if let options = try? c.decode([TaskOption].self, forKey: .options) {
                content = .pick(options: options, multiple: (try? c.decodeIfPresent(Bool.self, forKey: .multiple)) ?? false)
            } else {
                content = .unknown(type)
            }
        case "compare":
            if let a = try? c.decode(TaskOption.self, forKey: .a), let b = try? c.decode(TaskOption.self, forKey: .b) {
                content = .compare(a: a, b: b)
            } else {
                content = .unknown(type)
            }
        case "form":
            if let fields = try? c.decode([TaskField].self, forKey: .fields) {
                content = .form(fields: fields)
            } else {
                content = .unknown(type)
            }
        case "approve":
            content = .approve(file: str(.file),
                               result: (try? c.decodeIfPresent(TaskResultRef.self, forKey: .result)) ?? nil)
        default:
            content = .unknown(type)
        }
    }

    func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        try c.encode(id, forKey: .id)
        try c.encodeIfPresent(prompt, forKey: .prompt)
        switch content {
        case let .swipe(image, context, channel, sample):
            try c.encode("swipe", forKey: .type)
            try c.encodeIfPresent(image, forKey: .image)
            try c.encodeIfPresent(context, forKey: .context)
            try c.encodeIfPresent(channel, forKey: .channel)
            try c.encodeIfPresent(sample, forKey: .sample)
        case let .pick(options, multiple):
            try c.encode("pick", forKey: .type)
            try c.encode(options, forKey: .options)
            try c.encode(multiple, forKey: .multiple)
        case let .compare(a, b):
            try c.encode("compare", forKey: .type)
            try c.encode(a, forKey: .a)
            try c.encode(b, forKey: .b)
        case let .form(fields):
            try c.encode("form", forKey: .type)
            try c.encode(fields, forKey: .fields)
        case let .approve(file, result):
            try c.encode("approve", forKey: .type)
            try c.encodeIfPresent(file, forKey: .file)
            try c.encodeIfPresent(result, forKey: .result)
        case let .unknown(type):
            try c.encode(type, forKey: .type)
        }
    }

    var isKnown: Bool {
        if case .unknown = content { return false }
        return true
    }

    var displayPrompt: String? {
        guard let p = prompt?.trimmingCharacters(in: .whitespacesAndNewlines), !p.isEmpty else { return nil }
        return p
    }
}

/// One task with its items and current answers (`TaskDetail`: the summary, flattened).
struct TaskDetail: Decodable, Sendable, Equatable {
    var summary: TaskSummary
    let items: [TaskItem]
    var answers: [String: JSONValue]

    init(summary: TaskSummary, items: [TaskItem], answers: [String: JSONValue] = [:]) {
        self.summary = summary
        self.items = items
        self.answers = answers
    }

    private enum CodingKeys: String, CodingKey { case items, answers }

    init(from decoder: Decoder) throws {
        summary = try TaskSummary(from: decoder)
        let c = try decoder.container(keyedBy: CodingKeys.self)
        items = (try? c.decodeIfPresent([TaskItem].self, forKey: .items)) ?? []
        let raw = (try? c.decodeIfPresent([String: JSONValue].self, forKey: .answers)) ?? [:]
        answers = raw.filter { $0.value != .null }
    }

    var id: String { summary.id }

    /// Index of the first item without an answer (where a task resumes), or `items.count`.
    var firstUnansweredIndex: Int {
        items.firstIndex(where: { answers[$0.id] == nil }) ?? items.count
    }

    /// A swipe task as the card deck screen knows it, so it opens in the existing deck view.
    var asDeckDetail: DeckDetail {
        let deckItems = items.enumerated().map { n, item -> DeckItem in
            var caption: String?
            var hasContext = false
            if case let .swipe(_, context, channel, sample) = item.content {
                let parts = [channel, sample].compactMap { $0 }.filter { !$0.trimmingCharacters(in: .whitespaces).isEmpty }
                caption = parts.isEmpty ? item.displayPrompt : parts.joined(separator: " · ")
                hasContext = !(context ?? "").isEmpty
            }
            return DeckItem(n: n, id: item.id, caption: caption, hasContext: hasContext, label: answers[item.id]?.string)
        }
        return DeckDetail(
            id: summary.id, title: summary.title, source: summary.source, folder: "",
            state: summary.state, answered: summary.answered, total: summary.total,
            createdMs: summary.createdMs,
            labels: summary.labels ?? DeckLabels(right: "yes", left: "no", up: nil),
            items: deckItems
        )
    }
}

/// `POST /v1/tasks/{id}/answers` body: the item id and its value (`null` undoes).
struct TaskAnswerRequest: Encodable, Sendable, Equatable {
    let id: String
    let answer: JSONValue
}

/// `POST /v1/tasks/{id}/return` body.
struct TaskReturnRequest: Encodable, Sendable, Equatable {
    let reason: String
}

struct TaskHandoffRequest: Encodable, Sendable, Equatable {
    let toPersonId: String
    let note: String?

    enum CodingKeys: String, CodingKey {
        case toPersonId = "to_person_id"
        case note
    }

    func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        try c.encode(toPersonId, forKey: .toPersonId)
        try c.encodeIfPresent(note, forKey: .note)
    }
}

// MARK: - Answer values

/// Builds each type's answer value exactly as the daemon validates it.
enum TaskAnswerValue {
    static func pick(_ ids: [String], multiple: Bool) -> JSONValue? {
        if multiple {
            var seen = Set<String>()
            let unique = ids.filter { seen.insert($0).inserted }
            return unique.isEmpty ? nil : .array(unique.map { .string($0) })
        }
        return ids.first.map { .string($0) }
    }

    /// The option ids a pick answer holds (one string or an array).
    static func pickedIds(_ value: JSONValue?) -> [String] {
        switch value {
        case .string(let s): [s]
        case .array(let a): a.compactMap(\.string)
        default: []
        }
    }

    enum CompareChoice: String, CaseIterable, Sendable {
        case a, same, b
    }

    static func compare(_ choice: CompareChoice) -> JSONValue { .string(choice.rawValue) }

    static func compareChoice(_ value: JSONValue?) -> CompareChoice? {
        value?.string.flatMap(CompareChoice.init(rawValue:))
    }

    enum Decision: String, Sendable {
        case approve
        case requestChanges = "request_changes"
    }

    /// Request changes needs a comment; an empty comment is left out (never sent as null).
    static func approve(_ decision: Decision, comment: String) -> JSONValue? {
        let trimmed = comment.trimmingCharacters(in: .whitespacesAndNewlines)
        if decision == .requestChanges && trimmed.isEmpty { return nil }
        var o: [String: JSONValue] = ["decision": .string(decision.rawValue)]
        if !trimmed.isEmpty { o["comment"] = .string(trimmed) }
        return .object(o)
    }

    /// What the comment box should start with: the earlier comment only when it
    /// asked for changes (an approval's comment, or none, starts empty).
    static func commentPrefill(_ value: JSONValue?) -> String {
        guard let (d, c) = decision(value), d == .requestChanges else { return "" }
        return c
    }

    /// The comment an Approve sends: only text the user changed from the prefill.
    static func approveComment(_ comment: String, prefill: String) -> String {
        comment == prefill ? "" : comment
    }

    static func decision(_ value: JSONValue?) -> (Decision, String)? {
        guard let d = value?["decision"]?.string, let decision = Decision(rawValue: d) else { return nil }
        return (decision, value?["comment"]?.string ?? "")
    }

    /// A swipe label; "unset" (the deck screen's undo) becomes null.
    static func swipe(_ label: String) -> JSONValue {
        label == "unset" ? .null : .string(label)
    }
}

/// What the person has typed or chosen in a form so far.
struct TaskFormDraft: Equatable, Sendable {
    /// Text and number fields, as typed.
    var text: [String: String] = [:]
    /// Choice fields: the chosen option.
    var choice: [String: String] = [:]
    /// Yes/no fields.
    var yesNo: [String: Bool] = [:]

    init() {}

    /// A draft prefilled from an existing answer.
    init(fields: [TaskField], answer: JSONValue?) {
        guard case .object(let o)? = answer else { return }
        for f in fields {
            guard let v = o[f.id] else { continue }
            switch (f.kind, v) {
            case (.text, .string(let s)): text[f.id] = s
            case (.number, .number(let n)): text[f.id] = TaskFormDraft.format(n)
            case (.choice, .string(let s)): choice[f.id] = s
            case (.yesNo, .bool(let b)): yesNo[f.id] = b
            default: break
            }
        }
    }

    static func format(_ n: Double) -> String {
        if n.rounded() == n, abs(n) < 1e15 { return String(Int64(n)) }
        return String(n)
    }

    /// Parses a typed number, accepting a decimal comma as well as a point.
    static func number(_ raw: String) -> Double? {
        let t = raw.trimmingCharacters(in: .whitespacesAndNewlines).replacingOccurrences(of: ",", with: ".")
        guard !t.isEmpty, let d = Double(t), d.isFinite else { return nil }
        return d
    }
}

/// Validates a form draft and builds its answer: required fields present (text
/// nonblank), numbers parse, choices are from the list; optional empties left out.
enum TaskFormValidator {
    struct Outcome: Equatable {
        /// Field id → what's wrong, shown under the field.
        let errors: [String: String]
        /// The answer to send, when there are no errors.
        let answer: JSONValue?
    }

    static func validate(_ fields: [TaskField], _ draft: TaskFormDraft) -> Outcome {
        var errors: [String: String] = [:]
        var o: [String: JSONValue] = [:]
        for f in fields {
            switch f.kind {
            case .text:
                let s = draft.text[f.id] ?? ""
                if s.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
                    if f.required { errors[f.id] = "Required" }
                } else {
                    o[f.id] = .string(s)
                }
            case .number:
                let s = (draft.text[f.id] ?? "").trimmingCharacters(in: .whitespacesAndNewlines)
                if s.isEmpty {
                    if f.required { errors[f.id] = "Required" }
                } else if let n = TaskFormDraft.number(s) {
                    o[f.id] = .number(n)
                } else {
                    errors[f.id] = "Enter a number"
                }
            case .choice(let options):
                if let c = draft.choice[f.id], !c.isEmpty {
                    if options.contains(c) { o[f.id] = .string(c) } else { errors[f.id] = "Pick one of the options" }
                } else if f.required {
                    errors[f.id] = "Required"
                }
            case .yesNo:
                if let b = draft.yesNo[f.id] {
                    o[f.id] = .bool(b)
                } else if f.required {
                    errors[f.id] = "Required"
                }
            case .unknown:
                if f.required { errors[f.id] = "Update the app to answer this field" }
            }
        }
        return Outcome(errors: errors, answer: errors.isEmpty ? .object(o) : nil)
    }
}

// MARK: - Queue order and due times

enum TaskOrdering {
    /// Open tasks first: overdue ones, then by due time (soonest first), then the
    /// undated ones newest first; closed ones after, newest first.
    static func sorted(_ tasks: [TaskSummary], nowMs: Int64) -> [TaskSummary] {
        tasks.sorted { precedes($0, $1, nowMs: nowMs) }
    }

    static func precedes(_ a: TaskSummary, _ b: TaskSummary, nowMs: Int64) -> Bool {
        if a.isOpen != b.isOpen { return a.isOpen }
        if a.isOpen {
            let ao = a.isOverdue(nowMs: nowMs), bo = b.isOverdue(nowMs: nowMs)
            if ao != bo { return ao }
            switch (a.dueMs, b.dueMs) {
            case let (x?, y?) where x != y: return x < y
            case (.some, nil): return true
            case (nil, .some): return false
            default: break
            }
        }
        if a.createdMs != b.createdMs { return a.createdMs > b.createdMs }
        return a.id < b.id
    }
}

/// Closed tasks past the first page: "Show older" asks `GET /v1/tasks` with
/// `closed_limit` (the first time, newest closed first) and then `closed_before`, the
/// opaque `next_closed_before` the daemon sent, verbatim. No cursor in the answer
/// means there is no more (an older daemon ignores the parameters and sends none).
enum TaskPaging {
    /// What a daemon lists of the closed tasks by default.
    static let pageSize = 20

    /// The closed tasks in `fetched` that aren't in `known` yet.
    static func newClosed(_ fetched: [TaskSummary], known: Set<String>) -> [TaskSummary] {
        var seen = known
        return fetched.filter { !$0.isOpen && seen.insert($0.id).inserted }
    }

    /// Whether "Show older" is offered: a full first page, and nothing said it was the end.
    static func canShowOlder(closedShown: Int, exhausted: Bool) -> Bool {
        !exhausted && closedShown >= pageSize
    }

    /// The first page sends no cursor; later ones send the daemon's, unchanged.
    static func query(cursor: String?) -> [URLQueryItem] {
        var items = [URLQueryItem(name: "closed_limit", value: String(pageSize))]
        if let cursor { items.append(URLQueryItem(name: "closed_before", value: cursor)) }
        return items
    }
}

enum TaskDue {
    /// "Due in 25 min", "Due in 3 h", "Due in 2 days", "Overdue by 4 h".
    static func text(dueMs: Int64, nowMs: Int64) -> String {
        let diff = dueMs - nowMs
        let span = amount(abs(diff))
        return diff < 0 ? "Overdue by \(span)" : "Due in \(span)"
    }

    private static func amount(_ ms: Int64) -> String {
        let minutes = max(1, Int(ms / 60_000))
        if minutes < 60 { return "\(minutes) min" }
        let hours = minutes / 60
        if hours < 48 { return "\(hours) h" }
        let days = hours / 24
        return days == 1 ? "1 day" : "\(days) days"
    }
}

/// Whether a Mac has the task queue, from what `GET /v1/tasks` answered: 404 means an
/// older Mac (list its card decks as before); other failures change nothing.
enum TasksSupport {
    static func after(status: Int, was: Bool?) -> Bool? {
        switch status {
        case 200: true
        case 404: false
        default: was
        }
    }
}
