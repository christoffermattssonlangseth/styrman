import Foundation
import Testing
@testable import Styrman

/// Shared notes on the wire, their order on the Notes screen, and the Inbox wording.
struct NotesTests {
    private func decode(_ json: String) throws -> ServerMsg {
        try JSONDecoder().decode(ServerMsg.self, from: Data(json.utf8))
    }

    private func encode(_ msg: ClientMsg) throws -> [String: Any] {
        let data = try JSONEncoder().encode(msg)
        return try #require(try JSONSerialization.jsonObject(with: data) as? [String: Any])
    }

    @Test func notesDecodeSkippingBrokenOnes() throws {
        guard case .notes(let notes) = try decode(#"""
            {"type":"notes","notes":[
              {"id":1,"scope":"","text":"Use fixtures","by":"you","created_ms":10,"updated_ms":10,"pinned":true,"proposed":false},
              {"id":2,"scope":"/r/styrman","text":"Never run hook_e2e","by":"Claude","agent":"claude","session":"S","created_ms":20,"updated_ms":20,"proposed":true},
              {"id":"broken"}]}
            """#)
        else { Issue.record("not notes"); return }
        #expect(notes.count == 2)
        #expect(notes[0].pinned && notes[0].isGlobal && notes[0].scopeName == "Everywhere")
        #expect(notes[1].agent == .claude && notes[1].proposed && notes[1].scopeName == "styrman")
    }

    @Test func clientMessagesEncodeAsStyrdReadsThem() throws {
        let add = try encode(.addNote(scope: "/r", text: "t", pinned: true))
        #expect(add["type"] as? String == "add_note" && add["pinned"] as? Bool == true)
        let edit = try encode(.editNote(id: 4, text: nil, pinned: false))
        #expect(edit["type"] as? String == "edit_note" && edit["id"] as? Int == 4)
        #expect(edit["text"] == nil && edit["pinned"] as? Bool == false)
        let accept = try encode(.acceptNote(id: 5, text: nil))
        #expect(accept["type"] as? String == "accept_note" && accept["text"] == nil)
        #expect(try encode(.dismissNote(id: 5))["type"] as? String == "dismiss_note")
        #expect(try encode(.deleteNote(id: 5))["type"] as? String == "delete_note")
        #expect(try encode(.getNotes)["type"] as? String == "get_notes")
        let propose = try encode(.proposeNote(scope: "", text: "x"))
        #expect(propose["type"] as? String == "propose_note" && propose["scope"] as? String == "")
    }

    @Test func groupsPutEverywhereFirstThenPinnedThenNewest() {
        let notes = [
            Note(id: 1, scope: "/r/zeta", text: "z", createdMs: 5),
            Note(id: 2, scope: "/r/alpha", text: "old", createdMs: 1),
            Note(id: 3, scope: "/r/alpha", text: "new", createdMs: 9),
            Note(id: 4, scope: "/r/alpha", text: "pinned", createdMs: 2, pinned: true),
            Note(id: 5, scope: "", text: "global", createdMs: 3),
            Note(id: 6, scope: "/r/alpha", text: "suggested", createdMs: 99, proposed: true),
        ]
        let groups = NoteBook.groups(notes)
        #expect(groups.map(\.name) == ["Everywhere", "alpha", "zeta"])
        #expect(groups[1].notes.map(\.text) == ["pinned", "new", "old"])
        #expect(NoteBook.proposals(notes).map(\.id) == [6])
    }

    @Test func theInboxSaysWhoSuggestsWhat() {
        let claude = Note(id: 1, scope: "/r/styrman", text: "x", by: "Claude", agent: .claude, proposed: true)
        #expect(NoteBook.suggestion(claude) == "Claude suggests a note for styrman")
        let mia = Note(id: 2, scope: "", text: "x", by: "Mia", proposed: true)
        #expect(NoteBook.suggestion(mia) == "Mia suggests a note everywhere")
        #expect(NoteBook.author(Note(id: 3, scope: "", text: "x")) == "You")
    }

    @Test func teamMembersOnlyPropose() {
        #expect(NoteBook.canDecide(teamMode: false, isOwner: false, role: nil))
        #expect(NoteBook.canDecide(teamMode: true, isOwner: true, role: nil))
        #expect(NoteBook.canDecide(teamMode: true, isOwner: false, role: "approver"))
        #expect(!NoteBook.canDecide(teamMode: true, isOwner: false, role: "member"))
        #expect(!NoteBook.canDecide(teamMode: true, isOwner: false, role: "viewer"))
        #expect(!NoteBook.canDecide(teamMode: true, isOwner: false, role: nil))
    }
}
