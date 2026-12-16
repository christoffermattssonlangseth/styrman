import Foundation
import Observation

/// What a working agent is doing right now, for the one status line under the
/// conversation: its latest step, its latest reasoning, its to-do list. Kept apart
/// from the timeline's items, so a token or a step updates only the small view that
/// reads this, not the conversation's rows.
@MainActor
@Observable
final class WorkActivity {
    /// The agent's to-do list (Claude TodoWrite / task tools, Codex plan updates).
    private(set) var todos: [PlanEntry] = []
    /// The latest step the agent took (not its plan updates).
    private(set) var stepTool: ToolInfo?
    /// The latest reasoning text (never empty: redacted thinking is not kept).
    private(set) var thought: String?
    /// The reasoning came after the latest step: the agent is thinking now.
    private(set) var thoughtIsLatest = false

    @ObservationIgnored private var thoughtId: String?
    @ObservationIgnored private var thoughtRaw = ""
    /// Claude's task tools build the list one call at a time: (id, entry).
    @ObservationIgnored private var tasks: [(id: String, entry: PlanEntry)] = []
    @ObservationIgnored private var nextTaskId = 1
    @ObservationIgnored private var createCalls: Set<String> = []

    /// Most reasoning kept (the panel scrolls it; a long chain of thought is not a page).
    nonisolated static let thoughtLimit = 6000

    func reset() {
        setTodos([])
        setStep(nil)
        setThought(nil)
        setThinking(false)
        thoughtId = nil
        thoughtRaw = ""
        tasks = []
        nextTaskId = 1
        createCalls = []
    }

    func restore(from replay: WorkActivity) {
        setTodos(replay.todos)
        setStep(replay.stepTool)
        setThought(replay.thought)
        setThinking(replay.thoughtIsLatest)
        thoughtId = replay.thoughtId
        thoughtRaw = replay.thoughtRaw
        tasks = replay.tasks
        nextTaskId = replay.nextTaskId
        createCalls = replay.createCalls
    }

    private func setTodos(_ v: [PlanEntry]) { if todos != v { todos = v } }
    private func setStep(_ v: ToolInfo?) { if stepTool != v { stepTool = v } }
    private func setThought(_ v: String?) { if thought != v { thought = v } }
    private func setThinking(_ v: Bool) { if thoughtIsLatest != v { thoughtIsLatest = v } }

    func note(_ e: Event) {
        switch e.kind {
        case .turnStarted, .turnEnded, .sessionEnded:
            setStep(nil)
            setThought(nil)
            setThinking(false)
            thoughtId = nil
        case .reasoning(let id, let text, let delta):
            let clean = text.trimmingCharacters(in: .whitespacesAndNewlines)
            // Redacted thinking arrives empty: show nothing, keep what was there.
            guard !clean.isEmpty || (delta && id == thoughtId) else { return }
            // Streamed pieces keep their spaces until they are put together.
            let raw = delta && id == thoughtId ? thoughtRaw + text : text
            thoughtId = id
            // Keep the newest text: the panel follows the thought as it grows. The O(1)
            // utf8 count keeps short thoughts from being walked on every token.
            thoughtRaw = raw.utf8.count > Self.thoughtLimit ? String(raw.suffix(Self.thoughtLimit)) : raw
            setThought(thoughtRaw.trimmingCharacters(in: .whitespacesAndNewlines))
            setThinking(true)
        case .plan(let entries):
            tasks = []
            setTodos(entries)
        case .toolCall(let call, let tool, _, _):
            switch tool.name {
            case "TaskCreate": taskCreated(call: call, tool: tool)
            case "TaskUpdate": taskUpdated(tool: tool)
            case "TodoWrite", "TaskList", "TaskGet", "update_plan": break
            default:
                if tool.kind == .think { break }
                setStep(tool)
                setThinking(false)
            }
        default:
            break
        }
    }

    private func taskCreated(call: String, tool: ToolInfo) {
        guard createCalls.insert(call).inserted else { return }
        let subject = tool.input["subject"]?.string ?? tool.input["activeForm"]?.string ?? "Task"
        tasks.append((String(nextTaskId), PlanEntry(content: subject, status: "pending")))
        nextTaskId += 1
        setTodos(tasks.map(\.entry))
    }

    private func taskUpdated(tool: ToolInfo) {
        var id: String?
        switch tool.input["taskId"] {
        case .string(let s)?: id = s
        case .number(let n)?: id = String(Int(n))
        default: break
        }
        guard let id, let i = tasks.firstIndex(where: { $0.id == id }) else { return }
        switch tool.input["status"]?.string {
        case "deleted": tasks.remove(at: i)
        case let s?: tasks[i].entry = PlanEntry(content: tasks[i].entry.content, status: s)
        default: break
        }
        setTodos(tasks.map(\.entry))
    }
}

/// The words of the status line, as plain functions.
enum ActivityText {
    /// "2/5" and the entry being worked on; nil with no list or nothing left to do.
    static func progress(_ todos: [PlanEntry]) -> (done: Int, total: Int, active: String?)? {
        guard !todos.isEmpty else { return nil }
        let done = todos.filter { $0.status == "completed" }.count
        guard done < todos.count else { return nil }
        let active = todos.first { $0.status == "in_progress" } ?? todos.first { $0.status != "completed" }
        return (done, todos.count, active?.content)
    }

    /// The first line of some reasoning, without Markdown emphasis or heading marks
    /// (Codex summaries open with a "**Title**").
    static func firstLine(_ text: String?) -> String? {
        guard let text else { return nil }
        let marks = CharacterSet(charactersIn: "*_#`").union(.whitespaces)
        for raw in text.split(whereSeparator: \.isNewline) {
            let line = raw.trimmingCharacters(in: marks)
            if !line.isEmpty { return line }
        }
        return nil
    }

    /// One step as a short phrase: "Running scripts/check", "Reading Foo.swift".
    static func step(_ tool: ToolInfo, cwd: String?) -> String {
        func file() -> String? {
            let path = tool.locations?.first ?? tool.input["file_path"]?.string ?? tool.input["path"]?.string
            return path.map { ($0 as NSString).lastPathComponent }
        }
        func line(_ s: String) -> String { s.split(whereSeparator: \.isNewline).first.map(String.init) ?? s }
        switch tool.kind {
        case .execute:
            if let cmd = tool.input["command"]?.string {
                var c = line(cmd).trimmingCharacters(in: .whitespaces)
                if let cwd, !cwd.isEmpty {
                    c = c.replacingOccurrences(of: (cwd.hasSuffix("/") ? cwd : cwd + "/"), with: "")
                    let cd = "cd \(cwd) && "
                    if c.hasPrefix(cd) { c = String(c.dropFirst(cd.count)) }
                }
                return "Running \(c)"
            }
            return tool.title
        case .read: return file().map { "Reading \($0)" } ?? tool.title
        case .edit: return file().map { "Editing \($0)" } ?? tool.title
        case .delete: return file().map { "Deleting \($0)" } ?? tool.title
        case .move: return file().map { "Moving \($0)" } ?? tool.title
        default:
            guard let cwd, !cwd.isEmpty else { return tool.title }
            return tool.title.replacingOccurrences(of: cwd.hasSuffix("/") ? cwd : cwd + "/", with: "")
        }
    }

    /// The status line's text when something real is known, else nil (the sailing
    /// phrase stays): "2/5 · Merge notes", "2/5 · Running scripts/check", "Reading Foo.swift",
    /// or the first line of the latest reasoning while it thinks.
    static func line(todos: [PlanEntry], stepTool: ToolInfo?, thought: String?,
                     thoughtIsLatest: Bool, cwd: String?) -> String? {
        let thinking = thoughtIsLatest ? firstLine(thought) : nil
        let doing = thinking ?? stepTool.map { step($0, cwd: cwd) } ?? (stepTool == nil ? firstLine(thought) : nil)
        let p = progress(todos)
        let head = p.map { "\($0.done)/\($0.total)" }
        let body = doing ?? p?.active
        switch (head, body) {
        case let (h?, b?): return "\(h) · \(b)"
        case let (nil, b?): return b
        case let (h?, nil): return h
        default: return nil
        }
    }
}

extension SessionTimeline {
    /// The steps of the turn now running: the tool calls after the last message from the
    /// user, oldest first, the latest `limit` of them. Read only while the panel is open.
    func turnTools(limit: Int = 40) -> [ToolItem] {
        var out: [ToolItem] = []
        for item in items.reversed() {
            if case .user = item { break }
            if case .tool(_, let t) = item { out.append(t) }
            if out.count == limit { break }
        }
        return out.reversed()
    }
}
