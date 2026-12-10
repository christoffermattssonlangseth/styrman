import Foundation
import Testing
@testable import Styrman

@MainActor
struct FormsTests {
    private let ref = #"{"repo":"/work/lab","slug":"microscopy","sha256":"abc"}"#

    private func decode(_ text: String) throws -> ServerMsg {
        try JSONDecoder().decode(ServerMsg.self, from: Data(text.utf8))
    }

    @Test func listAndValidation() throws {
        let wire = """
        {"type":"forms","id":"form-1","reply":{"action":"list","forms":[{
          "reference":\(ref),"title":"Microscopy","description":"Measure images",
          "agent":"codex","size":"auto","worktree":true,"allow_edit":true,"fields":[
            {"name":"dataset","label":"Dataset","kind":"folder","roots":["/work/lab/data"]},
            {"name":"limit","label":"Limit","kind":"number","min":1,"max":5},
            {"name":"channel","label":"Channel","kind":"choice","choices":["DAPI","FITC"]},
            {"name":"plots","label":"Plots","kind":"boolean"},
            {"name":"title","label":"Title","kind":"text"}
          ]}]}}
        """
        guard case .forms(let id, .list(let forms)) = try decode(wire) else {
            Issue.record("Expected a forms list")
            return
        }
        let form = try #require(forms.first)
        #expect(id == "form-1")
        #expect(form.allowEdit && form.worktree)
        #expect(form.size == "auto")
        #expect(form.initialValues == ["plots": "false"])
        #expect(form.validationError(form.initialValues) == "Fill in Dataset.")
        let values = ["dataset": "/work/lab/data/day1", "limit": "1.5", "channel": "DAPI",
                      "plots": "false", "title": "Batch 1"]
        #expect(form.validationError(values) == nil)
        for (field, invalid) in [("dataset", "/work/lab/data-other"), ("limit", "6"), ("limit", "nan"),
                                 ("limit", "0x2"), ("channel", "invalid"), ("plots", "no"), ("title", " ")] {
            var changed = values
            changed[field] = invalid
            #expect(form.validationError(changed) != nil)
        }
    }

    @Test func optionalFieldsAndDefaults() throws {
        let data = Data("""
        {"name":"limit","label":"Limit","kind":"number","min":1,"required":false,"default":"2"}
        """.utf8)
        let field = try JSONDecoder().decode(RunFormField.self, from: data)
        #expect(!field.isRequired)
        #expect(field.defaultValue == "2")
        #expect(field.validationError(nil) == nil)
        #expect(field.validationError("") == nil)
        #expect(field.validationError("0") != nil)
    }

    @Test func runRequestAndSessionProvenance() throws {
        let form = RunFormRef(repo: "/work/lab", slug: "microscopy", sha256: "abc")
        let data = try JSONEncoder().encode(ClientMsg.forms(id: "form-2", request: .run(
            form, inputs: ["limit": "3"], instructions: "Edited"
        )))
        let message = try #require(JSONSerialization.jsonObject(with: data) as? [String: Any])
        let request = try #require(message["request"] as? [String: Any])
        #expect(message["type"] as? String == "forms")
        #expect(request["action"] as? String == "run")
        #expect(request["instructions"] as? String == "Edited")
        let wire = """
        {"type":"forms","id":"form-2","reply":{"action":"from_session","run":{
           "form":\(ref),"session":"S1","title":"Microscopy","inputs":{"limit":"3"},
           "instructions":"Edited","runner":"Ada","runner_id":"ada","started_ms":3600000
        }}}
        """
        guard case .forms(_, .fromSession(let run?)) = try decode(wire) else {
            Issue.record("Expected saved session provenance")
            return
        }
        #expect(run.session == "S1")
        #expect(run.inputs == ["limit": "3"])
        #expect(run.runner == "Ada")
        #expect(run.instructions == "Edited")
    }
}
