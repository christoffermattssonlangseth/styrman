import Foundation
import Testing
@testable import Styrman

/// Your own terminal on the wire: what the app sends and what it reads back.
struct ShellProtocolTests {
    private func decode(_ json: String) throws -> ServerMsg {
        try JSONDecoder().decode(ServerMsg.self, from: Data(json.utf8))
    }

    private func encode(_ msg: ClientMsg) throws -> [String: Any] {
        let data = try JSONEncoder().encode(msg)
        return try #require(try JSONSerialization.jsonObject(with: data) as? [String: Any])
    }

    @Test func helloSaysWhetherThisPhoneMayOpenATerminal() throws {
        let yes = try decode(#"{"type":"hello","protocol":1,"daemon_version":"0.1.0","device_id":"D","host":"mac","shell_supported":true}"#)
        guard case .hello(_, _, _, _, _, _, _, _, let may, _, _, _, _, _, _, _) = yes else { Issue.record("not hello"); return }
        #expect(may)
        // Older daemons, and phones that may not, leave it out.
        let no = try decode(#"{"type":"hello","protocol":1,"daemon_version":"0.1.0","device_id":"D","host":"mac"}"#)
        guard case .hello(_, _, _, _, _, _, _, _, let mayNot, _, _, _, _, _, _, _) = no else { Issue.record("not hello"); return }
        #expect(!mayNot)
    }

    @Test func shellMessagesDecode() throws {
        let info = ShellInfo(id: "sh-1", cwd: "/Users/ana/work/harbor", name: "zsh", openedMs: 1_765_000_000_000)
        guard case .shellOpened(let opened) = try decode(#"{"type":"shell_opened","shell":{"id":"sh-1","cwd":"/Users/ana/work/harbor","name":"zsh","opened_ms":1765000000000}}"#)
        else { Issue.record("not shell_opened"); return }
        #expect(opened == info)

        guard case .shells(let list) = try decode(#"{"type":"shells","shells":[{"id":"sh-1","cwd":"/Users/ana/work/harbor","name":"zsh","opened_ms":1765000000000}]}"#)
        else { Issue.record("not shells"); return }
        #expect(list == [info])

        guard case .shellFrame(let id, let data, let full, let cols, let rows) = try decode(#"{"type":"shell_frame","shell":"sh-1","data":"aGk=","full":true,"cols":80,"rows":24}"#)
        else { Issue.record("not shell_frame"); return }
        #expect(id == "sh-1" && data == "aGk=" && full && cols == 80 && rows == 24)

        guard case .shellClosed(_, let code) = try decode(#"{"type":"shell_closed","shell":"sh-1","code":3}"#)
        else { Issue.record("not shell_closed"); return }
        #expect(code == 3)
        guard case .shellClosed(_, let none) = try decode(#"{"type":"shell_closed","shell":"sh-1"}"#)
        else { Issue.record("not shell_closed"); return }
        #expect(none == nil)
    }

    @Test func shellMessagesEncode() throws {
        let inSession = try encode(.openShell(session: "S", cwd: nil, cols: 80, rows: 24))
        #expect(inSession["type"] as? String == "open_shell")
        #expect(inSession["session"] as? String == "S")
        #expect(inSession["cwd"] == nil, "no folder when it's the session's")
        #expect(inSession["cols"] as? Int == 80)

        let home = try encode(.openShell(session: nil, cwd: "~", cols: 0, rows: 0))
        #expect(home["session"] == nil)
        #expect(home["cwd"] as? String == "~")
        #expect(home["reuse_except"] == nil)
        let reuse = try encode(.openShell(session: nil, cwd: "/work", cols: 0, rows: 0, reuseExcept: ["sh-busy"]))
        #expect(reuse["reuse_except"] as? [String] == ["sh-busy"])

        let input = try encode(.shellInput(shell: "sh-1", data: "ZWNobyBoaQ0="))
        #expect(input["type"] as? String == "shell_input")
        #expect(input["shell"] as? String == "sh-1")
        #expect(input["data"] as? String == "ZWNobyBoaQ0=")

        let resize = try encode(.shellResize(shell: "sh-1", cols: 100, rows: 30))
        #expect(resize["type"] as? String == "shell_resize")
        #expect(resize["rows"] as? Int == 30)

        #expect(try encode(.closeShell(shell: "sh-1"))["type"] as? String == "close_shell")
        #expect(try encode(.attachShell(shell: "sh-1"))["type"] as? String == "attach_shell")
        #expect(try encode(.listShells)["type"] as? String == "list_shells")
    }

    @Test func keysSendWhatATerminalExpects() {
        #expect(TerminalKey.esc.bytes(applicationCursor: false, control: false) == [0x1B])
        #expect(TerminalKey.tab.bytes(applicationCursor: false, control: false) == [0x09])
        #expect(TerminalKey.up.bytes(applicationCursor: false, control: false) == [0x1B, 0x5B, 0x41])
        // vim and less switch the arrows to application mode.
        #expect(TerminalKey.up.bytes(applicationCursor: true, control: false) == [0x1B, 0x4F, 0x41])
        #expect(TerminalKey.left.bytes(applicationCursor: false, control: false) == [0x1B, 0x5B, 0x44])
        #expect(TerminalKey.pipe.bytes(applicationCursor: false, control: false) == Array("|".utf8))
        #expect(TerminalKey.slash.bytes(applicationCursor: false, control: true) == [0x1F])
    }
}
