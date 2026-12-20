import Foundation
import Testing
@testable import Styrman

@Suite struct ResumeProtocolTests {
    @Test func capabilityDefaultsOffAndEnablesWhenAdvertised() throws {
        let template = #"{"type":"hello","protocol":1,"daemon_version":"test","device_id":"test","host":"Mac"CAPABILITY}"#
        for enabled in [false, true] {
            let suffix = enabled ? #","resume_supported":true"# : ""
            let data = Data(template.replacingOccurrences(of: "CAPABILITY", with: suffix).utf8)
            guard case .hello(_, _, _, _, _, _, _, let supported, _, _, _, _, _, _, _, _) = try JSONDecoder().decode(ServerMsg.self, from: data)
            else { Issue.record("Expected hello"); return }
            #expect(supported == enabled)
        }
    }

    @Test func notesAndContinuationUseTheDaemonWireKeys() throws {
        let notes = ResumeNotes(goal: "goal", findings: "findings", nextStep: "next")
        let bytes = try ResumeWire.encode(notes)
        let object = try #require(JSONSerialization.jsonObject(with: bytes) as? [String: String])
        #expect(object["next_step"] == "next")
        #expect(try ResumeWire.decode(ResumeNotes.self, bytes) == notes)
        let id = "01M92XVF1V2HFCH18R2VS0XKXP"
        let link = ContinuationLink("Continued from Studio Mac\nstyrman://session/\(id)")
        #expect(link?.session == id)
        #expect(link?.label == "Continued from Studio Mac")
        #expect(ContinuationLink("Continued on Unknown\nhttps://example.test") == nil)
    }
}
