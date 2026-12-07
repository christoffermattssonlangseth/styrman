// Result packages ("lab notebook"): files agents showed, kept on the Mac with what
// made them. Mirrors crates/styr-core/src/results.rs (snake_case JSON over HTTP:
// GET /v1/results, GET /v1/results/{id}, POST /v1/results/{id}/approve,
// GET /v1/results/{id}/file?version=n).

import Foundation

struct ResultInput: Codable, Equatable, Hashable, Sendable {
    let path: String
    let sha256: String?
    let bytes: Int64?
}

struct ResultCodeVersion: Codable, Equatable, Hashable, Sendable {
    let commit: String
    let branch: String?
    let dirty: Bool
    let diffSha256: String?

    var shortCommit: String { String(commit.prefix(8)) }
}

struct ResultApproval: Codable, Equatable, Hashable, Sendable {
    let version: Int
    let by: String
    let personId: String?
    let atMs: Int64
}

struct ResultVersion: Codable, Equatable, Hashable, Identifiable, Sendable {
    let version: Int
    let sha256: String
    let bytes: Int64
    let mime: String
    let session: String
    let agent: String
    let sessionTitle: String?
    let machine: String
    let createdMs: Int64
    let caption: String?
    let command: String?
    let guessed: Bool
    let inputs: [ResultInput]
    let code: ResultCodeVersion?

    var id: Int { version }
    var isImage: Bool { mime.hasPrefix("image/") && mime != "image/svg+xml" }
    var created: Date { Date(timeIntervalSince1970: TimeInterval(createdMs) / 1000) }

    enum CodingKeys: String, CodingKey {
        case version, sha256, bytes, mime, session, agent, sessionTitle, machine, createdMs
        case caption, command, guessed, inputs, code
    }

    init(version: Int, sha256: String, bytes: Int64, mime: String, session: String, agent: String,
         sessionTitle: String? = nil, machine: String, createdMs: Int64, caption: String? = nil,
         command: String? = nil, guessed: Bool = false, inputs: [ResultInput] = [], code: ResultCodeVersion? = nil) {
        self.version = version; self.sha256 = sha256; self.bytes = bytes; self.mime = mime
        self.session = session; self.agent = agent; self.sessionTitle = sessionTitle
        self.machine = machine; self.createdMs = createdMs; self.caption = caption
        self.command = command; self.guessed = guessed; self.inputs = inputs; self.code = code
    }

    // Optional fields are left out of the JSON when empty.
    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        version = try c.decode(Int.self, forKey: .version)
        sha256 = try c.decode(String.self, forKey: .sha256)
        bytes = try c.decode(Int64.self, forKey: .bytes)
        mime = try c.decode(String.self, forKey: .mime)
        session = try c.decode(String.self, forKey: .session)
        agent = try c.decode(String.self, forKey: .agent)
        sessionTitle = try c.decodeIfPresent(String.self, forKey: .sessionTitle)
        machine = try c.decode(String.self, forKey: .machine)
        createdMs = try c.decode(Int64.self, forKey: .createdMs)
        caption = try c.decodeIfPresent(String.self, forKey: .caption)
        command = try c.decodeIfPresent(String.self, forKey: .command)
        guessed = try c.decodeIfPresent(Bool.self, forKey: .guessed) ?? false
        inputs = try c.decodeIfPresent([ResultInput].self, forKey: .inputs) ?? []
        code = try c.decodeIfPresent(ResultCodeVersion.self, forKey: .code)
    }
}

struct ResultSummary: Codable, Equatable, Hashable, Identifiable, Sendable {
    let id: String
    let folder: String
    let path: String
    let name: String
    let versions: Int
    let latest: ResultVersion
    let approved: ResultApproval?
    let updatedMs: Int64

    /// The folder's last part ("styrman" for /Users/x/work/styrman).
    var folderName: String { (folder as NSString).lastPathComponent }
}

struct ResultDetail: Codable, Equatable, Sendable {
    let id: String
    let folder: String
    let path: String
    let name: String
    /// Newest first.
    let versions: [ResultVersion]
    /// Newest first.
    let approvals: [ResultApproval]

    func approvals(of version: Int) -> [ResultApproval] { approvals.filter { $0.version == version } }

    init(id: String, folder: String, path: String, name: String, versions: [ResultVersion], approvals: [ResultApproval] = []) {
        self.id = id; self.folder = folder; self.path = path; self.name = name
        self.versions = versions; self.approvals = approvals
    }

    enum CodingKeys: String, CodingKey { case id, folder, path, name, versions, approvals }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        id = try c.decode(String.self, forKey: .id)
        folder = try c.decode(String.self, forKey: .folder)
        path = try c.decode(String.self, forKey: .path)
        name = try c.decode(String.self, forKey: .name)
        versions = try c.decode([ResultVersion].self, forKey: .versions)
        approvals = try c.decodeIfPresent([ResultApproval].self, forKey: .approvals) ?? []
    }
}

struct ResultList: Codable, Sendable {
    let results: [ResultSummary]
}

struct ApproveResultRequest: Codable, Sendable {
    let version: Int?
}

enum ResultsJSON {
    static var decoder: JSONDecoder {
        let d = JSONDecoder()
        d.keyDecodingStrategy = .convertFromSnakeCase
        return d
    }
    static var encoder: JSONEncoder {
        let e = JSONEncoder()
        e.keyEncodingStrategy = .convertToSnakeCase
        return e
    }
}

/// Results grouped by folder, newest first (by each folder's newest result).
struct ResultGroup: Identifiable, Equatable {
    let folder: String
    let results: [ResultSummary]
    var id: String { folder }
    var name: String { (folder as NSString).lastPathComponent }

    static func grouped(_ results: [ResultSummary]) -> [ResultGroup] {
        let sorted = results.sorted { $0.updatedMs != $1.updatedMs ? $0.updatedMs > $1.updatedMs : $0.id < $1.id }
        var order: [String] = []
        var by: [String: [ResultSummary]] = [:]
        for r in sorted {
            if by[r.folder] == nil { order.append(r.folder) }
            by[r.folder, default: []].append(r)
        }
        return order.map { ResultGroup(folder: $0, results: by[$0] ?? []) }
    }
}
