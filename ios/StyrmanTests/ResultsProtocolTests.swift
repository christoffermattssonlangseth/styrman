import XCTest
@testable import Styrman

final class ResultsProtocolTests: XCTestCase {
    /// JSON as styrd sends it (serde, snake_case, empty optionals left out).
    private let detailJSON = """
    {"id":"r01","folder":"/Users/a/work/lab","path":"out/umap.png","name":"umap.png",
     "versions":[
       {"version":2,"sha256":"bb","bytes":20,"mime":"image/png","session":"s2","agent":"codex",
        "machine":"lab-mac","created_ms":2000,"command":"make figures","inputs":[{"path":"counts.csv","sha256":"c0ffee","bytes":4}],
        "code":{"commit":"0123456789abcdef","branch":"main","dirty":true,"diff_sha256":"d1"}},
       {"version":1,"sha256":"aa","bytes":10,"mime":"image/png","session":"s1","agent":"claude",
        "session_title":"Plots","machine":"lab-mac","created_ms":1000,"caption":"UMAP",
        "command":"python plot.py counts.csv","guessed":true}
     ],
     "approvals":[{"version":1,"by":"Ada","person_id":"p1","at_ms":3000}]}
    """

    func testDecodesADetailWithProvenance() throws {
        let d = try ResultsJSON.decoder.decode(ResultDetail.self, from: Data(detailJSON.utf8))
        XCTAssertEqual(d.versions.map(\.version), [2, 1])
        let v2 = d.versions[0]
        XCTAssertEqual(v2.code, ResultCodeVersion(commit: "0123456789abcdef", branch: "main", dirty: true, diffSha256: "d1"))
        XCTAssertEqual(v2.code?.shortCommit, "01234567")
        XCTAssertEqual(v2.inputs, [ResultInput(path: "counts.csv", sha256: "c0ffee", bytes: 4)])
        XCTAssertFalse(v2.guessed)
        XCTAssertNil(v2.caption)
        let v1 = d.versions[1]
        XCTAssertTrue(v1.guessed)
        XCTAssertEqual(v1.sessionTitle, "Plots")
        XCTAssertEqual(v1.inputs, [])
        XCTAssertNil(v1.code)
        XCTAssertTrue(v1.isImage)
        XCTAssertEqual(d.approvals(of: 1).map(\.by), ["Ada"])
        XCTAssertEqual(d.approvals(of: 2), [])
        XCTAssertEqual(ProvenanceText.code(v2.code!), "Commit 01234567 on main, with uncommitted changes")
    }

    func testDecodesAListAndGroupsItByFolderNewestFirst() throws {
        func summary(_ id: String, _ folder: String, _ at: Int64, approved: Bool = false) -> String {
            let a = approved ? #","approved":{"version":1,"by":"Grace","at_ms":9}"# : ""
            return """
            {"id":"\(id)","folder":"\(folder)","path":"\(id).png","name":"\(id).png","versions":1,
             "latest":{"version":1,"sha256":"x","bytes":1,"mime":"application/pdf","session":"s","agent":"agy",
                       "machine":"m","created_ms":\(at)},"updated_ms":\(at)\(a)}
            """
        }
        let json = #"{"results":["# + [summary("a", "/w/lab", 1), summary("b", "/w/other", 5, approved: true),
                                         summary("c", "/w/lab", 3)].joined(separator: ",") + "]}"
        let list = try ResultsJSON.decoder.decode(ResultList.self, from: Data(json.utf8)).results
        XCTAssertEqual(list[1].approved?.by, "Grace")
        XCTAssertNil(list[0].approved)
        XCTAssertFalse(list[0].latest.isImage)
        let groups = ResultGroup.grouped(list)
        XCTAssertEqual(groups.map(\.name), ["other", "lab"])
        XCTAssertEqual(groups[1].results.map(\.id), ["c", "a"])
    }

    func testApproveBodyIsSnakeCase() throws {
        let body = try ResultsJSON.encoder.encode(ApproveResultRequest(version: 3))
        XCTAssertEqual(String(decoding: body, as: UTF8.self), #"{"version":3}"#)
    }
}
