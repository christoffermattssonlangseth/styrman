// SyntaxColor: cheap source colouring shared by the file browser (iOS) and FilesAPI (also the native Mac app).

import SwiftUI

// MARK: - Syntax colouring

/// Cheap colouring for source code: comments, strings, numbers and keywords by
/// pattern. Not a parser: good enough to read by, and skipped for big files.
enum SyntaxColor {
    struct Language {
        var keywords: Set<String>
        var lineComment: String?
        var blockComments = true
    }

    static let maxLength = 120_000

    private static let cLike: Set<String> = [
        "if", "else", "for", "while", "do", "return", "break", "continue", "switch", "case", "default",
        "true", "false", "null", "nil", "let", "var", "const", "func", "fn", "function", "class", "struct",
        "enum", "impl", "trait", "pub", "use", "import", "from", "export", "static", "self", "Self", "this",
        "new", "try", "catch", "throw", "throws", "async", "await", "match", "mut", "mod", "type",
        "interface", "extends", "implements", "private", "public", "protected", "guard", "in", "where",
        "package", "go", "defer", "int", "void", "char", "bool", "float", "double", "unsafe", "dyn", "override",
        "init", "extension", "protocol", "some", "any", "final", "loop", "crate", "super", "as",
    ]
    private static let scripting: Set<String> = [
        "if", "elif", "else", "for", "while", "in", "not", "and", "or", "return", "def", "class", "import",
        "from", "as", "with", "try", "except", "finally", "raise", "True", "False", "None", "lambda", "yield",
        "pass", "break", "continue", "then", "fi", "do", "done", "case", "esac", "function", "local", "export",
        "end", "begin", "module", "require", "nil", "self", "async", "await", "is", "global",
    ]

    static func language(for ext: String) -> Language? {
        switch ext.lowercased() {
        case "rs", "swift", "c", "h", "cc", "cpp", "hpp", "m", "mm", "java", "kt", "kts", "go", "js", "jsx",
             "ts", "tsx", "mjs", "cjs", "cs", "scala", "dart", "zig", "php", "proto", "gradle", "groovy":
            return Language(keywords: cLike, lineComment: "//")
        case "py", "rb", "sh", "bash", "zsh", "fish", "r", "jl", "pl", "ex", "exs", "nix", "mk", "cmake":
            return Language(keywords: scripting, lineComment: "#", blockComments: false)
        case "toml", "yaml", "yml", "ini", "cfg", "conf", "properties", "gitignore", "dockerignore":
            return Language(keywords: ["true", "false", "null", "yes", "no"], lineComment: "#", blockComments: false)
        case "sql":
            return Language(keywords: ["select", "from", "where", "insert", "into", "update", "delete", "create",
                                       "table", "join", "on", "and", "or", "not", "null", "values", "set",
                                       "group", "by", "order", "limit", "as", "SELECT", "FROM", "WHERE",
                                       "INSERT", "INTO", "UPDATE", "DELETE", "CREATE", "TABLE", "JOIN", "ON",
                                       "AND", "OR", "NOT", "NULL", "VALUES", "SET", "GROUP", "BY", "ORDER",
                                       "LIMIT", "AS"], lineComment: "--")
        case "lua", "hs":
            return Language(keywords: scripting, lineComment: "--", blockComments: false)
        case "json", "css", "scss", "less":
            return Language(keywords: ["true", "false", "null"], lineComment: nil)
        default:
            return nil
        }
    }

    static func highlight(_ text: String, name: String) -> AttributedString {
        var plain = AttributedString(text)
        let ext = (name as NSString).pathExtension
        guard text.utf16.count <= maxLength, let lang = language(for: ext) else { return plain }
        let ns = text as NSString
        let all = NSRange(location: 0, length: ns.length)
        // Comments and strings first; a later match inside an earlier one is skipped.
        var taken = IndexSet()
        var spans: [(NSRange, Color)] = []
        func mark(_ pattern: String, _ color: Color, options: NSRegularExpression.Options = []) {
            guard let re = try? NSRegularExpression(pattern: pattern, options: options) else { return }
            for m in re.matches(in: text, range: all) {
                let r = m.range
                guard r.length > 0, !taken.intersects(integersIn: r.location..<(r.location + r.length)) else { continue }
                taken.insert(integersIn: r.location..<(r.location + r.length))
                spans.append((r, color))
            }
        }
        let comment = Theme.textSecondary
        if let line = lang.lineComment {
            // A line comment: the marker at a line's start or after a space (not inside a URL).
            mark("(?:^|(?<=\\s))" + NSRegularExpression.escapedPattern(for: line) + ".*$", comment,
                 options: .anchorsMatchLines)
        }
        if lang.blockComments { mark("/\\*[\\s\\S]*?\\*/", comment) }
        mark("\"(?:[^\"\\\\\\n]|\\\\.)*\"|'(?:[^'\\\\\\n]|\\\\.)*'", Theme.diffAdded)
        mark("\\b\\d+(?:\\.\\d+)?\\b", Theme.attention)
        if !lang.keywords.isEmpty {
            let words = lang.keywords.map(NSRegularExpression.escapedPattern(for:)).joined(separator: "|")
            mark("\\b(?:" + words + ")\\b", Theme.tokens == nil ? Color(red: 0.55, green: 0.33, blue: 0.85) : Theme.reasoning)
        }
        for (r, color) in spans {
            guard let range = Range(r, in: text),
                  let lo = AttributedString.Index(range.lowerBound, within: plain),
                  let hi = AttributedString.Index(range.upperBound, within: plain) else { continue }
            plain[lo..<hi].foregroundColor = color
        }
        return plain
    }
}
