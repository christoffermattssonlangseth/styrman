import Foundation

struct RunFormRef: Codable, Hashable, Sendable {
    let repo: String
    let slug: String
    let sha256: String
}

struct SavedRunForm: Decodable, Identifiable, Sendable {
    let reference: RunFormRef
    let title: String
    let description: String
    let agent: AgentKind
    let size: String
    let worktree: Bool
    let allowEdit: Bool
    let fields: [RunFormField]

    var id: RunFormRef { reference }
    var repoName: String { URL(fileURLWithPath: reference.repo).lastPathComponent }

    enum CodingKeys: String, CodingKey {
        case reference, title, description, agent, size, worktree, fields
        case allowEdit = "allow_edit"
    }

    var initialValues: [String: String] {
        Dictionary(uniqueKeysWithValues: fields.filter { $0.kind == .boolean && $0.defaultValue == nil }.map { ($0.name, "false") })
    }

    func validationError(_ values: [String: String]) -> String? {
        fields.lazy.compactMap { $0.validationError(values[$0.name]) }.first
    }
}

struct RunFormField: Decodable, Identifiable, Sendable {
    enum Kind: String, Decodable, Sendable { case folder, text, number, choice, boolean }

    let name: String
    let label: String
    let kind: Kind
    let roots: [String]?
    let choices: [String]?
    let min: Double?
    let max: Double?
    private let required: Bool?
    let defaultValue: String?
    var isRequired: Bool { required ?? true }
    var id: String { name }

    enum CodingKeys: String, CodingKey {
        case name, label, kind, roots, choices, min, max, required
        case defaultValue = "default"
    }

    func validationError(_ value: String?) -> String? {
        guard let value, !value.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else {
            return isRequired && defaultValue == nil && kind != .boolean ? "Fill in \(label)." : nil
        }
        guard value.utf8.count <= 4096 else { return "\(label) is too long." }
        switch kind {
        case .folder:
            let path = (value as NSString).standardizingPath
            if roots?.contains(where: { path == $0 || path.hasPrefix($0 + "/") }) != true {
                return "Choose an allowed folder for \(label)."
            }
        case .number:
            let numberText = value.trimmingCharacters(in: .whitespacesAndNewlines)
            guard numberText.range(of: #"^[+-]?(?:[0-9]+(?:\.[0-9]*)?|\.[0-9]+)(?:[eE][+-]?[0-9]+)?$"#,
                                   options: .regularExpression) != nil,
                  let number = Double(numberText), number.isFinite else {
                return "Enter a number for \(label)."
            }
            if let min, number < min { return "\(label) must be at least \(min.formatted())." }
            if let max, number > max { return "\(label) must be at most \(max.formatted())." }
        case .choice:
            if choices?.contains(value) != true { return "Choose a value for \(label)." }
        case .boolean:
            if value != "true" && value != "false" { return "Choose yes or no for \(label)." }
        case .text: break
        }
        return nil
    }
}

struct SavedFormRun: Decodable, Identifiable, Sendable {
    let form: RunFormRef
    let session: String
    let title: String
    let inputs: [String: String]
    let instructions: String
    let runner: String
    let startedMs: Int64

    var id: String { session }
    var date: Date { Date(timeIntervalSince1970: Double(startedMs) / 1000) }

    enum CodingKeys: String, CodingKey {
        case form, session, title, inputs, instructions, runner
        case startedMs = "started_ms"
    }
}

enum RunFormRequest: Encodable, Sendable {
    case list
    case preview(RunFormRef, inputs: [String: String])
    case browse(RunFormRef, field: String, path: String)
    case run(RunFormRef, inputs: [String: String], instructions: String?)
    case history(RunFormRef, before: UInt64?)
    case fromSession(String)

    enum Key: String, CodingKey { case action, form, inputs, field, path, instructions, before, session }

    func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: Key.self)
        switch self {
        case .list:
            try c.encode("list", forKey: .action)
        case .preview(let form, let inputs):
            try c.encode("preview", forKey: .action)
            try c.encode(form, forKey: .form)
            try c.encode(inputs, forKey: .inputs)
        case .browse(let form, let field, let path):
            try c.encode("browse", forKey: .action)
            try c.encode(form, forKey: .form)
            try c.encode(field, forKey: .field)
            try c.encode(path, forKey: .path)
        case .run(let form, let inputs, let instructions):
            try c.encode("run", forKey: .action)
            try c.encode(form, forKey: .form)
            try c.encode(inputs, forKey: .inputs)
            try c.encodeIfPresent(instructions, forKey: .instructions)
        case .history(let form, let before):
            try c.encode("history", forKey: .action)
            try c.encode(form, forKey: .form)
            try c.encodeIfPresent(before, forKey: .before)
        case .fromSession(let session):
            try c.encode("from_session", forKey: .action)
            try c.encode(session, forKey: .session)
        }
    }

    var timeout: Duration {
        if case .run = self { return .seconds(180) }
        return .seconds(30)
    }
}

enum RunFormReply: Decodable, Sendable {
    case list([SavedRunForm])
    case preview(String)
    case browse(path: String, entries: [FolderEntry])
    case started(String)
    case history(runs: [SavedFormRun], before: UInt64?)
    case fromSession(SavedFormRun?)

    enum Key: String, CodingKey { case action, forms, instructions, path, entries, session, runs, before, run }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: Key.self)
        switch try c.decode(String.self, forKey: .action) {
        case "list": self = .list(try c.decode([SavedRunForm].self, forKey: .forms))
        case "preview": self = .preview(try c.decode(String.self, forKey: .instructions))
        case "browse":
            self = .browse(path: try c.decode(String.self, forKey: .path),
                           entries: try c.decode([FolderEntry].self, forKey: .entries))
        case "started": self = .started(try c.decode(String.self, forKey: .session))
        case "history":
            self = .history(runs: try c.decode([SavedFormRun].self, forKey: .runs),
                            before: try c.decodeIfPresent(UInt64.self, forKey: .before))
        case "from_session": self = .fromSession(try c.decodeIfPresent(SavedFormRun.self, forKey: .run))
        default: throw DecodingError.dataCorruptedError(forKey: .action, in: c, debugDescription: "Unknown forms response")
        }
    }
}

struct RunFormError: LocalizedError {
    let message: String
    var errorDescription: String? { message }
}
