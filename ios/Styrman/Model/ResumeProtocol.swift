import Foundation

struct ResumeNotes: Codable, Equatable, Sendable {
    var goal = ""
    var findings = ""
    var nextStep = ""
}

struct ResumeManifest: Codable, Sendable {
    struct File: Codable, Sendable {
        let path: String
        let added: UInt32?
        let removed: UInt32?
    }
    let id: String
    let session: String
    let host: String
    let agent: AgentKind
    let repo: String
    let remotes: [String]
    let branch: String?
    let base: String
    let notes: ResumeNotes
    let files: [File]
    let unpushed: [String]
    let bytes: Int
}

struct ResumeSourcePreview: Decodable, Sendable {
    let manifest: ResumeManifest
    let overLimit: Bool
    let warnings: [String]

    var canTransfer: Bool { !overLimit && warnings.isEmpty }
}

struct ResumeTargetRequest: Encodable, Sendable {
    let manifest: ResumeManifest
    let path: String?
}

struct ResumeTargetPreview: Decodable, Sendable {
    let path: String?
    let branch: String
    let dirty: Bool
    let baseMissing: Bool
    let warnings: [String]
}

struct ResumeCheckpoint: Codable, Sendable {
    struct Payload: Codable, Sendable {
        let manifest: ResumeManifest
        let patch: String
        let bundle: String
    }

    let version: Int
    let sha256: String
    let payload: Payload
}

struct ResumeImport: Encodable, Sendable {
    let checkpoint: ResumeCheckpoint
    let path: String
    let agent: AgentKind
    let notes: ResumeNotes
}

struct ResumedSession: Decodable, Sendable {
    let session: String
    let host: String
    let path: String
    let branch: String
}

struct RecordContinuation: Encodable, Sendable {
    let session: String
    let remoteSession: String
    let host: String
}

enum ResumeWire {
    static func encode<T: Encodable>(_ value: T) throws -> Data {
        let encoder = JSONEncoder()
        encoder.keyEncodingStrategy = .convertToSnakeCase
        return try encoder.encode(value)
    }

    static func decode<T: Decodable>(_ type: T.Type, _ data: Data) throws -> T {
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        return try decoder.decode(type, from: data)
    }
}

struct ContinuationLink {
    let label: String
    let session: String

    init?(_ notice: String) {
        let lines = notice.split(separator: "\n", omittingEmptySubsequences: false)
        guard lines.count == 2, lines[0].hasPrefix("Continued on ") || lines[0].hasPrefix("Continued from "),
              lines[1].hasPrefix("styrman://session/") else { return nil }
        let id = lines[1].dropFirst("styrman://session/".count)
        guard id.utf8.count == 26, id.utf8.allSatisfy({ (48...57).contains($0) || (65...90).contains($0) }) else { return nil }
        label = String(lines[0])
        session = String(id)
    }
}
