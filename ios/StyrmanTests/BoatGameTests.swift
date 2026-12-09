import Foundation
import Testing
@testable import Styrman

@Suite struct BoatGameTests {
    private func sailing() -> (BoatGameModel, Date) {
        let g = BoatGameModel()
        g.size = CGSize(width: 400, height: 700)
        g.start()
        let t0 = Date(timeIntervalSinceReferenceDate: 1000)
        g.step(to: t0)
        return (g, t0)
    }

    @Test func wheelToStarboardTurnsTheBoatRight() {
        let (g, t0) = sailing()
        let x0 = g.boatX
        g.holding = true
        g.turn(by: .pi)
        for i in 1...20 { g.step(to: t0.addingTimeInterval(Double(i) / 30)) }
        #expect(g.boatX > x0 + 10)
        #expect(g.heading > 0)
    }

    @Test func wheelToPortTurnsTheBoatLeft() {
        let (g, t0) = sailing()
        let x0 = g.boatX
        g.holding = true
        g.turn(by: -.pi)
        for i in 1...20 { g.step(to: t0.addingTimeInterval(Double(i) / 30)) }
        #expect(g.boatX < x0 - 10)
    }

    @Test func theWheelStopsAtItsLimitAndEasesBackWhenLetGo() {
        let (g, t0) = sailing()
        g.turn(by: 100)
        #expect(g.wheel == BoatGameModel.maxWheel)
        g.holding = false
        for i in 1...60 { g.step(to: t0.addingTimeInterval(Double(i) / 30)) }
        #expect(abs(g.wheel) < BoatGameModel.maxWheel / 2)
    }

    @Test func touchingRocksAndLogs() {
        let rock = BoatGameModel.Thing(id: 1, kind: .rock, x: 100, y: 100, r: 20, spin: 0)
        #expect(BoatGameModel.touches(rock, x: 110, y: 100, r: 11))
        #expect(!BoatGameModel.touches(rock, x: 140, y: 100, r: 11))
        let log = BoatGameModel.Thing(id: 2, kind: .log, x: 100, y: 100, r: 30, spin: 0)
        #expect(BoatGameModel.touches(log, x: 125, y: 105, r: 11))   // near its end
        #expect(!BoatGameModel.touches(log, x: 100, y: 130, r: 11))  // well clear below
    }

    @Test func theBoatStaysInTheChannel() {
        let (g, t0) = sailing()
        g.holding = true
        g.turn(by: 100)
        for i in 1...300 { g.step(to: t0.addingTimeInterval(Double(i) / 30)) }
        #expect(g.boatX <= 400 - 16)
    }
}
