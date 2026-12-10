import Testing
@testable import Styrman

@MainActor
struct WorkbenchTests {
    @Test func terminalFolderPrecedence() {
        #expect(TerminalShortcut.folder(session: "/worktree", last: "/last", home: "/home") == "/worktree")
        #expect(TerminalShortcut.folder(session: nil, last: "/last", home: "/home") == "/last")
        #expect(TerminalShortcut.folder(session: "", last: nil, home: "/home") == "/home")
        #expect(TerminalShortcut.folder(session: nil, last: nil, home: nil) == "~")
    }

    @Test func terminalReuseExcludesAttachedAndOpenTabs() {
        #expect(TerminalShortcut.reuseExcept(forceNew: false, openTabs: ["one", "two"], attached: ["two", "three"]) == ["one", "three", "two"])
        #expect(TerminalShortcut.reuseExcept(forceNew: false, openTabs: [], attached: []) == [])
        #expect(TerminalShortcut.reuseExcept(forceNew: true, openTabs: [], attached: []) == nil)
    }

    @Test func explorerGroupsAndCollapses() {
        let c = DaemonConnection.fixture()
        let machine = WorkbenchTree.Machine(id: "studio", name: "Studio", sessions: c.sessions,
                                            branches: ["sess-harbor-claude": "feature/retry"])
        let rows = WorkbenchTree.rows([machine])
        #expect(rows.first?.kind == .machine)
        #expect(rows.filter { $0.kind == .repo }.count == 3)
        #expect(rows.contains { $0.kind == .branch && $0.title == "feature/retry" })
        #expect(rows.filter { if case .agent = $0.kind { true } else { false } }.count == 7)
        #expect(WorkbenchTree.rows([machine], collapsed: ["studio"]).count == 1)
        let harbor = rows.first { $0.kind == .repo && $0.title == "harbor" }!
        let collapsed = WorkbenchTree.rows([machine], collapsed: [harbor.id])
        #expect(!collapsed.contains { $0.ancestors.contains(harbor.id) })
    }

    @Test func tabsOpenCloseReorderRestore() {
        let chat = WorkbenchTab(session: "s")
        let diff = WorkbenchTab(session: "s", kind: .diff, path: "src/main.rs")
        let file = WorkbenchTab(session: "s", kind: .file, path: "src/main.rs")
        var state = WorkbenchTabs()
        state.open(chat); state.open(diff); state.open(file); state.open(diff)
        #expect(state.tabs == [chat, diff, file])
        #expect(state.selected == diff)
        state.move(file, before: chat)
        #expect(state.tabs == [file, chat, diff])
        #expect(WorkbenchTabs.restore(state.saved()) == state)
        state.close(diff)
        #expect(state.selected == chat)
        state.select(0)
        #expect(state.selected == file)
        state.close(file); state.close(chat)
        #expect(state.selected == nil)
        #expect(WorkbenchTabs.restore("bad").tabs.isEmpty)
    }

    @Test func fuzzyMatching() {
        #expect(WorkbenchMatch.score("rnf", in: "Run Form") != nil)
        #expect(WorkbenchMatch.score("run", in: "Run Form")! > WorkbenchMatch.score("rnf", in: "Run Form")!)
        #expect(WorkbenchMatch.score("xyz", in: "Run Form") == nil)
        #expect(WorkbenchMatch.score("  DIFF ", in: "Open Diff") != nil)
    }

    @Test func parseChecksOutput() {
        let problems = WorkbenchProblem.parse("""
        src/main.rs:14:7: error[E123]: expected expression
        error[E0308]: mismatched types
         --> src/lib.rs:22:4
        test retry::backoff ... FAILED
        thread 'retry::backoff' panicked at tests/retry.rs:31:5:
        FAIL another_test
        test result: FAILED. 12 passed; 2 failed
        """)
        #expect(problems.map(\.file) == ["src/main.rs", "src/lib.rs", "tests/retry.rs", nil])
        #expect(problems.map(\.line) == [14, 22, 31, nil])
        #expect(problems[2].message.contains("retry::backoff"))
    }
}
