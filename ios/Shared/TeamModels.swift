// Shared by the app and its notification extension: Team mode wire types
// (matching crates/styr-core/src/team.rs) and the small HTTP calls for
// listing/deciding pending owner admin requests.

import Foundation

// MARK: - Sign-in challenge & proof

struct SignInProvider: Codable, Equatable, Hashable, Identifiable, Sendable {
    let provider: String
    let clientId: String
    let authority: String?

    var id: String { provider }

    enum CodingKeys: String, CodingKey {
        case provider
        case clientId = "client_id"
        case authority
    }

    init(provider: String, clientId: String, authority: String? = nil) {
        self.provider = provider
        self.clientId = clientId
        self.authority = authority
    }
}

struct SignInChallenge: Codable, Equatable, Sendable {
    let nonce: String
    let expiresMs: Int64
    let providers: [SignInProvider]

    enum CodingKeys: String, CodingKey {
        case nonce
        case expiresMs = "expires_ms"
        case providers
    }
}

struct PairingChallengeRequest: Codable, Equatable, Sendable {
    let code: String
}

struct SignInProof: Codable, Equatable, Sendable {
    let provider: String
    let idToken: String

    enum CodingKeys: String, CodingKey {
        case provider
        case idToken = "id_token"
    }
}

// MARK: - People & workspaces

struct TeamDevice: Codable, Equatable, Hashable, Identifiable, Sendable {
    let id: String
    let name: String
}

struct TeamMembership: Codable, Equatable, Hashable, Identifiable, Sendable {
    let id: String
    let name: String
    let approver: Bool
}

struct TeamPerson: Codable, Equatable, Hashable, Identifiable, Sendable {
    let id: String
    let name: String
    let role: String
    let email: String?
    let devices: [TeamDevice]
    let workspaces: [TeamMembership]
}

struct TeamPeople: Codable, Equatable, Sendable {
    let people: [TeamPerson]
}

struct TeamWorkspacePerson: Codable, Equatable, Hashable, Identifiable, Sendable {
    let id: String
    let name: String
    let role: String
    let approver: Bool
}

struct TeamWorkspace: Codable, Equatable, Hashable, Identifiable, Sendable {
    let id: String
    let name: String
    let path: String
    let createdMs: Int64
    let people: [TeamWorkspacePerson]
    let allow: [String]
    let rules: [WorkspaceApprovalRule]

    enum CodingKeys: String, CodingKey {
        case id, name, path, people, allow, rules
        case createdMs = "created_ms"
    }

    init(
        id: String,
        name: String,
        path: String,
        createdMs: Int64,
        people: [TeamWorkspacePerson],
        allow: [String],
        rules: [WorkspaceApprovalRule] = []
    ) {
        self.id = id
        self.name = name
        self.path = path
        self.createdMs = createdMs
        self.people = people
        self.allow = allow
        self.rules = rules
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        id = try c.decode(String.self, forKey: .id)
        name = try c.decode(String.self, forKey: .name)
        path = try c.decode(String.self, forKey: .path)
        createdMs = try c.decode(Int64.self, forKey: .createdMs)
        people = try c.decode([TeamWorkspacePerson].self, forKey: .people)
        allow = try c.decode([String].self, forKey: .allow)
        rules = (try? c.decodeIfPresent([WorkspaceApprovalRule].self, forKey: .rules)) ?? []
    }
}

struct TeamWorkspaces: Codable, Equatable, Sendable {
    let workspaces: [TeamWorkspace]
}

// MARK: - Workspace approval levels

/// Workspace rule input checks, mirroring `styr_core::team` (used by styrd and
/// `styr`), so the app refuses the same rules before submitting them.
enum WorkspaceRuleValidation {
    static let toolKinds: Set<String> = [
        "read", "edit", "delete", "move", "execute", "search", "think", "fetch", "mcp", "other", "any",
    ]
    static let maxPrefixCharacters = 200

    /// Collapse argument separators outside quotes; nil if empty or a quote is open.
    static func normalizePrefix(_ prefix: String) -> String? {
        var out = ""
        var quote: Character?
        var space = false
        for ch in prefix {
            if let delimiter = quote {
                if ch == delimiter { quote = nil }
            } else if ch == " " || ch == "\t" {
                space = !out.isEmpty
                continue
            } else if ch == "'" || ch == "\"" {
                quote = ch
            }
            if space {
                out.append(" ")
                space = false
            }
            out.append(ch)
        }
        return quote == nil && !out.isEmpty ? out : nil
    }

    /// Shell chaining, substitution, redirection, or control characters.
    static func hasShellChaining(_ text: String) -> Bool {
        if text.contains(where: { ";|&<>`".contains($0) }) || text.contains("$(") { return true }
        return text.unicodeScalars.contains { $0 != "\t" && CharacterSet.controlCharacters.contains($0) }
    }

    /// A tool kind (`edit`) or a command prefix (`cargo test`), checked for `level`.
    /// Returns the rule's tool kind and prefix, or a message saying what's wrong.
    static func rule(
        target: String,
        level: ApprovalLevel,
        allowShellChaining: Bool = false
    ) -> Result<(toolKind: String, prefix: String?), RuleInputError> {
        let trimmed = target.trimmingCharacters(in: .whitespaces)
        if trimmed.isEmpty { return .failure(RuleInputError("Enter a command prefix or tool kind.")) }
        let lower = trimmed.lowercased()
        if toolKinds.contains(lower) { return .success((lower, nil)) }
        if trimmed.unicodeScalars.contains(where: { $0 != "\t" && CharacterSet.controlCharacters.contains($0) }) {
            return .failure(RuleInputError("The prefix must be one line."))
        }
        guard let prefix = normalizePrefix(trimmed) else {
            return .failure(RuleInputError("Close the quote in the prefix."))
        }
        if prefix.count > maxPrefixCharacters {
            return .failure(RuleInputError("The prefix is too long (at most \(maxPrefixCharacters) characters)."))
        }
        if (level == .autoAllow || level == .member) && !allowShellChaining && hasShellChaining(prefix) {
            return .failure(RuleInputError("Chained or redirected commands can't be allowed without an approver."))
        }
        return .success(("execute", prefix))
    }
}

struct RuleInputError: Error, Equatable {
    let message: String
    init(_ message: String) { self.message = message }
}

enum ApprovalLevel: String, Codable, CaseIterable, Equatable, Hashable, Identifiable, Sendable {
    case autoAllow = "auto_allow"
    case member
    case approver
    case deny

    var id: String { rawValue }

    var label: String {
        switch self {
        case .autoAllow: "Auto-allow"
        case .member: "Member"
        case .approver: "Approver only"
        case .deny: "Deny"
        }
    }
}

struct WorkspaceApprovalRule: Codable, Equatable, Hashable, Identifiable, Sendable {
    let id: String
    let toolKind: String
    let prefix: String?
    let level: ApprovalLevel
    let allowShellChaining: Bool
    let addedBy: String?
    let addedMs: Int64

    enum CodingKeys: String, CodingKey {
        case id, prefix, level
        case toolKind = "tool_kind"
        case allowShellChaining = "allow_shell_chaining"
        case addedBy = "added_by"
        case addedMs = "added_ms"
    }

    init(
        id: String,
        toolKind: String,
        prefix: String? = nil,
        level: ApprovalLevel,
        allowShellChaining: Bool = false,
        addedBy: String? = nil,
        addedMs: Int64
    ) {
        self.id = id
        self.toolKind = toolKind
        self.prefix = prefix
        self.level = level
        self.allowShellChaining = allowShellChaining
        self.addedBy = addedBy
        self.addedMs = addedMs
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        id = try c.decode(String.self, forKey: .id)
        toolKind = try c.decode(String.self, forKey: .toolKind)
        prefix = try c.decodeIfPresent(String.self, forKey: .prefix)
        level = try c.decode(ApprovalLevel.self, forKey: .level)
        allowShellChaining = (try? c.decodeIfPresent(Bool.self, forKey: .allowShellChaining)) ?? false
        addedBy = try c.decodeIfPresent(String.self, forKey: .addedBy)
        addedMs = try c.decode(Int64.self, forKey: .addedMs)
    }

    var patternLabel: String {
        if let prefix, !prefix.isEmpty { return prefix }
        return toolKind
    }

    var addedAt: Date {
        Date(timeIntervalSince1970: Double(addedMs) / 1000)
    }
}

/// Pure helpers for suggesting safe command prefixes and evaluating workspace rules.
enum WorkspaceRuleHelper {
    /// Commands whose arguments change their blast radius drastically: never default
    /// to including arguments beyond the first word.
    static let singleWordVerbs: Set<String> = [
        "rm", "rmdir", "curl", "wget", "ssh", "scp", "rsync", "sudo",
        "dd", "mkfs", "chmod", "chown", "kill", "pkill", "sh", "bash", "zsh"
    ]

    /// Default editable prefix for "Always allow in this workspace": first two words
    /// (e.g. `cargo test`, `git commit`), or only the first word for dangerous verbs
    /// like `rm`/`curl`/`ssh`, stopping before any shell chaining operator or flag.
    static func suggestedPrefix(for command: String) -> String {
        let trimmed = command.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return "" }
        let rawWords = trimmed.split(whereSeparator: { $0 == " " || $0 == "\t" || $0 == "\n" }).map(String.init)
        var clean: [String] = []
        for word in rawWords {
            if hasShellChaining(word) { break }
            clean.append(word)
            if clean.count == 2 { break }
        }
        guard let first = clean.first else { return "" }
        let base = URL(fileURLWithPath: first).lastPathComponent.lowercased()
        if singleWordVerbs.contains(base) {
            return first
        }
        if clean.count >= 2, !clean[1].hasPrefix("-") {
            return "\(clean[0]) \(clean[1])"
        }
        return first
    }

    static func isDangerousPrefix(_ prefix: String) -> Bool {
        let first = prefix.trimmingCharacters(in: .whitespacesAndNewlines)
            .split(whereSeparator: { $0 == " " || $0 == "\t" })
            .first
            .map { URL(fileURLWithPath: String($0)).lastPathComponent.lowercased() } ?? ""
        return singleWordVerbs.contains(first)
    }

    static func hasShellChaining(_ text: String) -> Bool {
        WorkspaceRuleValidation.hasShellChaining(text)
    }

    static func matchingRule(
        in rules: [WorkspaceApprovalRule],
        toolKind: String,
        toolName: String,
        command: String?
    ) -> WorkspaceApprovalRule? {
        let kind = toolKind.lowercased()
        let normCmd = command?
            .split(whereSeparator: { $0 == " " || $0 == "\t" })
            .joined(separator: " ")

        func levelRank(_ level: ApprovalLevel) -> Int {
            switch level {
            case .deny: 4
            case .approver: 3
            case .member: 2
            case .autoAllow: 1
            }
        }

        var best: ((Int, Int, Int), WorkspaceApprovalRule)?
        for rule in rules {
            let rk = rule.toolKind.lowercased()
            if rk != "any" && rk != kind { continue }
            let kindSpec = rk == "any" ? 0 : 1
            let prefixLen: Int
            if kind == "execute" {
                if let p = rule.prefix, !p.isEmpty {
                    let normP = p.split(whereSeparator: { $0 == " " || $0 == "\t" }).joined(separator: " ")
                    guard let cmd = normCmd, cmd.hasPrefix(normP) else { continue }
                    let rest = cmd.dropFirst(normP.count)
                    guard rest.isEmpty || rest.first == " " else { continue }
                    if (rule.level == .autoAllow || rule.level == .member) && !rule.allowShellChaining && hasShellChaining(command ?? "") {
                        continue
                    }
                    prefixLen = normP.count
                } else {
                    if (rule.level == .autoAllow || rule.level == .member) && !rule.allowShellChaining && hasShellChaining(command ?? "") {
                        continue
                    }
                    prefixLen = 0
                }
            } else if let p = rule.prefix, !p.isEmpty {
                guard toolName.caseInsensitiveCompare(p) == .orderedSame else { continue }
                prefixLen = p.count
            } else {
                prefixLen = 0
            }
            let key = (prefixLen, kindSpec, levelRank(rule.level))
            if best == nil || key > best!.0 {
                best = (key, rule)
            }
        }
        return best?.1
    }
}

// MARK: - Admin requests

enum AdminChange: Codable, Equatable, Hashable, Sendable {
    case addPerson(name: String, role: String, email: String?)
    case setPersonRole(person: String, role: String)
    case removePerson(person: String)
    case linkDevice(device: String, person: String)
    case addWorkspace(path: String, name: String?)
    case removeWorkspace(workspace: String)
    case setWorkspacePerson(workspace: String, person: String, approver: Bool, remove: Bool)
    case setWorkspaceAllow(workspace: String, prefix: String, remove: Bool)
    case addWorkspaceRule(workspace: String, toolKind: String, prefix: String?, level: ApprovalLevel, allowShellChaining: Bool)
    case removeWorkspaceRule(workspace: String, ruleId: String)
    case setTeamMode(mode: String)

    private enum CodingKeys: String, CodingKey {
        case type, name, role, email, person, device, path, workspace, approver, remove, prefix, mode, level
        case toolKind = "tool_kind"
        case allowShellChaining = "allow_shell_chaining"
        case ruleId = "rule_id"
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        let type = try c.decode(String.self, forKey: .type)
        switch type {
        case "add_person":
            self = .addPerson(
                name: try c.decode(String.self, forKey: .name),
                role: try c.decode(String.self, forKey: .role),
                email: try c.decodeIfPresent(String.self, forKey: .email)
            )
        case "set_person_role":
            self = .setPersonRole(
                person: try c.decode(String.self, forKey: .person),
                role: try c.decode(String.self, forKey: .role)
            )
        case "remove_person":
            self = .removePerson(person: try c.decode(String.self, forKey: .person))
        case "link_device":
            self = .linkDevice(
                device: try c.decode(String.self, forKey: .device),
                person: try c.decode(String.self, forKey: .person)
            )
        case "add_workspace":
            self = .addWorkspace(
                path: try c.decode(String.self, forKey: .path),
                name: try c.decodeIfPresent(String.self, forKey: .name)
            )
        case "remove_workspace":
            self = .removeWorkspace(workspace: try c.decode(String.self, forKey: .workspace))
        case "set_workspace_person":
            self = .setWorkspacePerson(
                workspace: try c.decode(String.self, forKey: .workspace),
                person: try c.decode(String.self, forKey: .person),
                approver: try c.decode(Bool.self, forKey: .approver),
                remove: try c.decode(Bool.self, forKey: .remove)
            )
        case "set_workspace_allow":
            self = .setWorkspaceAllow(
                workspace: try c.decode(String.self, forKey: .workspace),
                prefix: try c.decode(String.self, forKey: .prefix),
                remove: try c.decode(Bool.self, forKey: .remove)
            )
        case "add_workspace_rule":
            self = .addWorkspaceRule(
                workspace: try c.decode(String.self, forKey: .workspace),
                toolKind: try c.decode(String.self, forKey: .toolKind),
                prefix: try c.decodeIfPresent(String.self, forKey: .prefix),
                level: try c.decode(ApprovalLevel.self, forKey: .level),
                allowShellChaining: (try? c.decodeIfPresent(Bool.self, forKey: .allowShellChaining)) ?? false
            )
        case "remove_workspace_rule":
            self = .removeWorkspaceRule(
                workspace: try c.decode(String.self, forKey: .workspace),
                ruleId: try c.decode(String.self, forKey: .ruleId)
            )
        case "set_team_mode":
            self = .setTeamMode(mode: try c.decode(String.self, forKey: .mode))
        default:
            throw DecodingError.dataCorruptedError(
                forKey: .type,
                in: c,
                debugDescription: "Unknown admin change type: \(type)"
            )
        }
    }

    func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        switch self {
        case .addPerson(let name, let role, let email):
            try c.encode("add_person", forKey: .type)
            try c.encode(name, forKey: .name)
            try c.encode(role, forKey: .role)
            try c.encodeIfPresent(email, forKey: .email)
        case .setPersonRole(let person, let role):
            try c.encode("set_person_role", forKey: .type)
            try c.encode(person, forKey: .person)
            try c.encode(role, forKey: .role)
        case .removePerson(let person):
            try c.encode("remove_person", forKey: .type)
            try c.encode(person, forKey: .person)
        case .linkDevice(let device, let person):
            try c.encode("link_device", forKey: .type)
            try c.encode(device, forKey: .device)
            try c.encode(person, forKey: .person)
        case .addWorkspace(let path, let name):
            try c.encode("add_workspace", forKey: .type)
            try c.encode(path, forKey: .path)
            try c.encodeIfPresent(name, forKey: .name)
        case .removeWorkspace(let workspace):
            try c.encode("remove_workspace", forKey: .type)
            try c.encode(workspace, forKey: .workspace)
        case .setWorkspacePerson(let workspace, let person, let approver, let remove):
            try c.encode("set_workspace_person", forKey: .type)
            try c.encode(workspace, forKey: .workspace)
            try c.encode(person, forKey: .person)
            try c.encode(approver, forKey: .approver)
            try c.encode(remove, forKey: .remove)
        case .setWorkspaceAllow(let workspace, let prefix, let remove):
            try c.encode("set_workspace_allow", forKey: .type)
            try c.encode(workspace, forKey: .workspace)
            try c.encode(prefix, forKey: .prefix)
            try c.encode(remove, forKey: .remove)
        case .addWorkspaceRule(let workspace, let toolKind, let prefix, let level, let allowShellChaining):
            try c.encode("add_workspace_rule", forKey: .type)
            try c.encode(workspace, forKey: .workspace)
            try c.encode(toolKind, forKey: .toolKind)
            try c.encodeIfPresent(prefix, forKey: .prefix)
            try c.encode(level, forKey: .level)
            try c.encode(allowShellChaining, forKey: .allowShellChaining)
        case .removeWorkspaceRule(let workspace, let ruleId):
            try c.encode("remove_workspace_rule", forKey: .type)
            try c.encode(workspace, forKey: .workspace)
            try c.encode(ruleId, forKey: .ruleId)
        case .setTeamMode(let mode):
            try c.encode("set_team_mode", forKey: .type)
            try c.encode(mode, forKey: .mode)
        }
    }

    /// Plain-language title for approval cards and push notifications.
    var summary: String {
        switch self {
        case .addPerson(let name, let role, _):
            "Add \(name) as \(role)"
        case .setPersonRole(let person, let role):
            "Change \(person)’s role to \(role)"
        case .removePerson(let person):
            "Remove \(person)"
        case .linkDevice(let device, let person):
            "Link device \(device) to \(person)"
        case .addWorkspace(let path, let name):
            "Add workspace \(name ?? URL(fileURLWithPath: path).lastPathComponent)"
        case .removeWorkspace(let workspace):
            "Remove workspace \(workspace)"
        case .setWorkspacePerson(let workspace, let person, let approver, let remove):
            if remove {
                "Remove \(person) from \(workspace)"
            } else if approver {
                "Make \(person) an approver in \(workspace)"
            } else {
                "Add \(person) to \(workspace)"
            }
        case .setWorkspaceAllow(let workspace, let prefix, let remove):
            remove ? "Remove allowed command `\(prefix)` in \(workspace)"
                   : "Allow command `\(prefix)` in \(workspace)"
        case .addWorkspaceRule(let workspace, let toolKind, let prefix, let level, _):
            "\(level.label) `\(prefix ?? toolKind)` in \(workspace)"
        case .removeWorkspaceRule(let workspace, _):
            "Remove workspace rule in \(workspace)"
        case .setTeamMode(let mode):
            "Switch mode to \(mode)"
        }
    }

    /// Optional extra context (e.g. email or full path).
    var detail: String? {
        switch self {
        case .addPerson(_, _, let email):
            email?.isEmpty == false ? email : nil
        case .addWorkspace(let path, _):
            path
        default:
            nil
        }
    }
}

enum AdminDecision: String, Codable, Equatable, Hashable, Sendable {
    case approve
    case deny
}

enum AdminStatus: String, Codable, Equatable, Hashable, Sendable {
    case pending
    case approved
    case denied
    case expired
}

struct AdminRequest: Codable, Equatable, Hashable, Identifiable, Sendable {
    let id: String
    let change: AdminChange
    let status: AdminStatus
    let requestedBy: String
    let requestedDevice: String
    let createdMs: Int64
    let decidedBy: String?
    let decidedMs: Int64?

    enum CodingKeys: String, CodingKey {
        case id, change, status
        case requestedBy = "requested_by"
        case requestedDevice = "requested_device"
        case createdMs = "created_ms"
        case decidedBy = "decided_by"
        case decidedMs = "decided_ms"
    }

    var createdAt: Date {
        Date(timeIntervalSince1970: Double(createdMs) / 1000)
    }
}

struct PendingAdminRequests: Codable, Equatable, Sendable {
    let requests: [AdminRequest]
}

struct DecideAdminRequest: Codable, Equatable, Sendable {
    let decision: AdminDecision
}

// MARK: - Team API errors

struct TeamAPIError: LocalizedError, Equatable, Sendable {
    let status: Int
    let serverMessage: String

    var requiresReauth: Bool {
        status == 403 && Self.isReauthMessage(serverMessage)
    }

    static func isReauthMessage(_ message: String) -> Bool {
        let lower = message.lowercased()
        return lower.contains("reauthenticate") || lower.contains("sign-in required")
    }

    var errorDescription: String? {
        let lower = serverMessage.lowercased()
        if status == 401 {
            if lower.contains("pairing code") || lower.contains("expired") || lower.contains("used") {
                return "That pairing code has expired or was already used. Run `styr pair` again."
            }
            if lower.contains("reauth") {
                return "That sign-in challenge expired. Try signing in again."
            }
            return serverMessage.isEmpty ? "Authentication failed (401)." : serverMessage
        }
        if status == 403 {
            if lower.contains("no approved person") {
                return "No approved person matches this sign-in. Ask a Styrman owner to add your email or identity."
            }
            if lower.contains("personal microsoft") {
                return "Personal Microsoft accounts are not allowed for this team. Use a work or school account, or ask an owner to enable personal accounts."
            }
            if requiresReauth {
                return "Sign in again to keep using this Mac."
            }
            return serverMessage.isEmpty ? "You don’t have permission to do that." : serverMessage
        }
        if status == 409 {
            return serverMessage.isEmpty ? "That change conflicts with the current team state and was left pending." : serverMessage
        }
        if status == 404 {
            return serverMessage.isEmpty ? "This request was already decided or no longer exists." : serverMessage
        }
        return serverMessage.isEmpty ? "The Mac answered with an error (\(status))." : serverMessage
    }

    static func parse(status: Int, data: Data) -> TeamAPIError {
        let msg = (try? JSONDecoder().decode([String: String].self, from: data))?["error"] ?? ""
        return TeamAPIError(status: status, serverMessage: msg)
    }
}

// MARK: - Shared admin HTTP calls (app + notification extension)

enum TeamAdminAPI {
    static func pendingRequests(_ c: Credentials, timeout: TimeInterval = 8) async throws -> [AdminRequest] {
        var r = URLRequest(url: c.httpBase.appending(path: "v1/admin/requests"))
        r.setValue("Bearer \(c.token)", forHTTPHeaderField: "Authorization")
        r.timeoutInterval = timeout
        let (data, resp) = try await URLSession.shared.data(for: r)
        let status = (resp as? HTTPURLResponse)?.statusCode ?? 0
        guard status == 200 else { throw TeamAPIError.parse(status: status, data: data) }
        return try JSONDecoder().decode(PendingAdminRequests.self, from: data).requests
    }

    static func decide(_ c: Credentials, id: String, decision: AdminDecision, timeout: TimeInterval = 10) async throws -> AdminRequest {
        var r = URLRequest(url: c.httpBase.appending(path: "v1/admin/requests").appending(path: id).appending(path: "decision"))
        r.httpMethod = "POST"
        r.setValue("Bearer \(c.token)", forHTTPHeaderField: "Authorization")
        r.setValue("application/json", forHTTPHeaderField: "Content-Type")
        r.timeoutInterval = timeout
        r.httpBody = try JSONEncoder().encode(DecideAdminRequest(decision: decision))
        let (data, resp) = try await URLSession.shared.data(for: r)
        let status = (resp as? HTTPURLResponse)?.statusCode ?? 0
        guard status == 200 else { throw TeamAPIError.parse(status: status, data: data) }
        return try JSONDecoder().decode(AdminRequest.self, from: data)
    }

    /// Find which paired machine owns a pending admin request ID (used by ADMIN push notifications).
    static func machine(forAdminRequest id: String, named: String? = nil, timeout: TimeInterval = 8) async -> (Credentials, AdminRequest)? {
        let machines = CredentialStore.loadAll().machines
        if let named, let c = machines.first(where: { $0.deviceId == named }) {
            if let req = (try? await pendingRequests(c, timeout: timeout))?.first(where: { $0.id == id }) {
                return (c, req)
            }
            return nil
        }
        return await withTaskGroup(of: (Credentials, AdminRequest)?.self) { group in
            for c in machines {
                group.addTask {
                    guard let req = (try? await pendingRequests(c, timeout: timeout))?.first(where: { $0.id == id }) else {
                        return nil
                    }
                    return (c, req)
                }
            }
            for await found in group where found != nil {
                group.cancelAll()
                return found
            }
            return nil
        }
    }
}
