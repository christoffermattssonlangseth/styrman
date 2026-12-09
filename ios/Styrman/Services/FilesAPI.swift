// The Mac's file browser over HTTP (`/v1/files`, `/v1/files/read`): read-only
// listings and file contents, confined by the Mac to what this phone may see.

import Foundation

struct FileListing: Codable, Equatable {
    var path: String
    var home: String
    /// The top of what may be browsed above `path` (the home or a workspace).
    var root: String
    var parent: String?
    var gitBranch: String?
    var entries: [FileEntry]
    var total: Int
    var offset: Int
    var more: Bool
    var truncated: Bool
}

struct FileEntry: Codable, Equatable, Identifiable, Hashable {
    enum Kind: String, Codable { case dir, file, other }
    enum GitMark: String, Codable { case modified, new, ignored }

    var name: String
    var kind: Kind
    var size: Int64
    var modifiedMs: Int64
    var git: GitMark?
    var link: Bool?
    /// A secret file (keys, `.env`…): listed, never opened.
    var blocked: Bool?

    var id: String { name }
    var isDir: Bool { kind == .dir }
    var isBlocked: Bool { blocked == true }
    var modified: Date { Date(timeIntervalSince1970: TimeInterval(modifiedMs) / 1000) }

    var symbol: String {
        if isBlocked { return "lock.doc" }
        if isDir { return link == true ? "folder.badge.questionmark" : "folder" }
        switch FileKind.of(name: name) {
        case .pdf: return "doc.richtext"
        case .image: return "photo"
        case .csv: return "tablecells"
        case .markdown: return "doc.plaintext"
        case .code: return "chevron.left.forwardslash.chevron.right"
        case .text, .other: return "doc.text"
        }
    }
}

/// How the viewer shows a file.
enum FileKind: Equatable {
    case markdown, csv, image, pdf, code, text, other

    static func of(name: String, mime: String? = nil) -> FileKind {
        let ext = (name as NSString).pathExtension.lowercased()
        switch ext {
        case "md", "markdown": return .markdown
        case "csv", "tsv": return .csv
        case "png", "jpg", "jpeg", "gif", "webp", "heic", "tif", "tiff", "bmp": return .image
        case "pdf": return .pdf
        default: break
        }
        if SyntaxColor.language(for: ext) != nil { return .code }
        if let mime {
            if mime.hasPrefix("image/") && mime != "image/svg+xml" { return .image }
            if mime == "application/pdf" { return .pdf }
            if mime.hasPrefix("text/") || mime == "application/json" { return .text }
            return .other
        }
        return ["txt", "log", "json", "xml", "svg", "html", "htm"].contains(ext) ? .text : .other
    }
}

/// A file (or the first part of one) read from the Mac.
struct FileContent: Equatable {
    var path: String
    var name: String
    var data: Data
    var mime: String
    /// The whole file's size.
    var size: Int64
    var offset: Int64
    var partial: Bool

    var kind: FileKind { FileKind.of(name: name, mime: mime) }
    var text: String {
        String(decoding: data, as: UTF8.self)
    }
}

extension DaemonConnection {
    func listFiles(_ path: String, hidden: Bool = false, offset: Int = 0) async throws -> FileListing {
        var q = [URLQueryItem(name: "path", value: path)]
        if hidden { q.append(URLQueryItem(name: "hidden", value: "true")) }
        if offset > 0 { q.append(URLQueryItem(name: "offset", value: String(offset))) }
        let (data, status, _) = try await httpResponse("v1/files", query: q, timeout: 20, ephemeral: true)
        guard status == 200 else { throw Self.fileFailure(status, data) }
        return try Self.filesDecoder.decode(FileListing.self, from: data)
    }

    /// A file's contents: text a chunk at a time from `offset`, anything else whole.
    func readFile(_ path: String, offset: Int64 = 0, limit: Int64? = nil) async throws -> FileContent {
        var q = [URLQueryItem(name: "path", value: path)]
        if offset > 0 { q.append(URLQueryItem(name: "offset", value: String(offset))) }
        if let limit { q.append(URLQueryItem(name: "limit", value: String(limit))) }
        let (data, status, headers) = try await httpResponse("v1/files/read", query: q, timeout: 60, ephemeral: true)
        guard status == 200 else { throw Self.fileFailure(status, data) }
        let name = (path as NSString).lastPathComponent
        return FileContent(
            path: path, name: name, data: data,
            mime: headers["content-type"] ?? "application/octet-stream",
            size: headers["x-styr-size"].flatMap { Int64($0) } ?? Int64(data.count),
            offset: headers["x-styr-offset"].flatMap { Int64($0) } ?? offset,
            partial: headers["x-styr-partial"] == "1")
    }

    static let filesDecoder: JSONDecoder = {
        let d = JSONDecoder()
        d.keyDecodingStrategy = .convertFromSnakeCase
        return d
    }()

    static func fileFailure(_ status: Int, _ data: Data) -> Error {
        let message = (try? JSONDecoder().decode([String: String].self, from: data))?["error"]
        let text = message.map { $0.prefix(1).uppercased() + $0.dropFirst() + "." }
        return QuickAnswer.Failure.status(status, text ?? "Couldn't load it (\(status)).")
    }
}

/// Where a file is, for asking an agent about it: `@relative/path` inside the
/// session's folder, otherwise the path itself.
enum FileReference {
    static func mention(_ path: String, sessionFolder: String?) -> String {
        if let folder = sessionFolder?.trimmingCharacters(in: CharacterSet(charactersIn: "/")),
           !folder.isEmpty {
            let base = "/" + folder + "/"
            if path.hasPrefix(base) {
                return "@" + String(path.dropFirst(base.count)) + " "
            }
        }
        return path.contains(" ") ? "\"\(path)\" " : path + " "
    }
}
