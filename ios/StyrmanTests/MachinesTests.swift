import Foundation
import Testing
@testable import Styrman

@Suite struct MachinesTests {
    func mac(_ id: String, _ host: String) -> Credentials {
        Credentials(wsURL: URL(string: "ws://\(host):4719/v1/ws")!, token: "t-\(id)", deviceId: id, host: host)
    }

    @Test func aNewMachineJoinsAndIsShown() {
        var p = Paired(machines: [mac("a", "studio")], current: "a")
        p.add(mac("b", "remote"))
        #expect(p.machines.map(\.deviceId) == ["a", "b"])
        #expect(p.shown?.deviceId == "b")
    }

    @Test func pairingTheSameMacAgainReplacesIt() {
        var p = Paired(machines: [mac("a", "studio"), mac("b", "remote")], current: "b")
        p.add(mac("c", "studio"))
        #expect(p.machines.map(\.deviceId) == ["b", "c"])
        #expect(p.shown?.host == "studio")
    }

    @Test func forgettingTheShownMachineShowsAnother() {
        var p = Paired(machines: [mac("a", "studio"), mac("b", "remote")], current: "b")
        p.remove("b")
        #expect(p.shown?.deviceId == "a")
        p.remove("a")
        #expect(p.shown == nil)
    }

    @Test func aChangedRouteIsKeptForItsMachineOnly() {
        var p = Paired(machines: [mac("a", "studio"), mac("b", "remote")], current: "a")
        var b = mac("b", "remote")
        b.lanCert = "abc"
        p.update(b)
        #expect(p.machines[1].lanCert == "abc")
        #expect(p.machines[0].lanCert == nil)
        #expect(p.current == "a")
    }

    @Test func anUnknownCurrentFallsBackToTheFirst() {
        let p = Paired(machines: [mac("a", "studio")], current: "gone")
        #expect(p.shown?.deviceId == "a")
    }
}
