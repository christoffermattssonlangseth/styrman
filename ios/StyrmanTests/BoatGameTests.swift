import Foundation
import Testing
@testable import Styrman

@Suite struct BoatGameTests {
    /// Repeatable courses without changing the app's system RNG.
    private struct TestRandom: RandomNumberGenerator {
        var state: UInt64 = 0x5A17
        mutating func next() -> UInt64 {
            state = state &* 6364136223846793005 &+ 1442695040888963407
            return state ^ (state >> 32)
        }
    }

    private func sailing() -> (BoatGameModel, TimeInterval) {
        let g = BoatGameModel(random: TestRandom())
        g.size = CGSize(width: 400, height: 700)
        g.start()
        let t0 = 1000.0
        g.step(to: t0)
        return (g, t0)
    }

    @Test func wheelToStarboardTurnsTheBoatRight() {
        let (g, t0) = sailing()
        let x0 = g.boatX
        g.holding = true
        g.turn(by: .pi)
        for i in 1...20 { g.step(to: t0 + Double(i) / 30) }
        #expect(g.boatX > x0 + 10)
        #expect(g.heading > 0)
    }

    @Test func wheelToPortTurnsTheBoatLeft() {
        let (g, t0) = sailing()
        let x0 = g.boatX
        g.holding = true
        g.turn(by: -.pi)
        for i in 1...20 { g.step(to: t0 + Double(i) / 30) }
        #expect(g.boatX < x0 - 10)
    }

    @Test func theWheelStopsAtItsLimitAndEasesBackWhenLetGo() {
        let (g, t0) = sailing()
        g.turn(by: 100)
        #expect(g.wheel == BoatGameModel.maxWheel)
        g.holding = false
        for i in 1...60 { g.step(to: t0 + Double(i) / 30) }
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

    @Test func steeringIntoTheBankRunsYouAground() {
        let (g, t0) = sailing()
        g.holding = true
        g.turn(by: 100)
        for i in 1...300 { g.step(to: t0 + Double(i) / 30) }
        #expect(g.phase == .aground)
        #expect(g.boatX <= 400 - BoatGameModel.bank)
    }

    @Test func arrowsOnlySteerAndStartKeysWaitForTheSplashAndGracePeriod() {
        let g = BoatGameModel(random: TestRandom())
        g.nudge(-1)
        #expect(g.phase == .ready)
        g.primaryAction(keyTime: 0)
        g.frame(0)
        g.setThingsForTesting([.init(id: 1, kind: .rock, x: g.boatX, y: g.boatY, r: 16, spin: 0)])
        g.frame(0.01)
        g.nudge(1)
        g.primaryAction(keyTime: 0.02)
        #expect(g.phase == .aground)
        for i in 1...9 { g.frame(0.01 + 0.05 * Double(i)) }
        #expect(g.splashAge == BoatGameModel.splashDuration)
        // The link has stopped. No more frames arrive during the grace period.
        g.primaryAction(keyTime: 0.75)
        #expect(g.phase == .aground)
        g.nudge(-1)
        #expect(g.phase == .aground)
        g.primaryAction(keyTime: 0.77)
        #expect(g.phase == .sailing && g.miles == 0)
    }

    @Test func resizingPausesAndPreservesClearanceOnResume() {
        let (g, t0) = sailing()
        g.dragHelm(angle: 0)
        g.dragHelm(angle: .pi)
        for i in 1...18 { g.frame(t0 + Double(i) / 30) }
        #expect(g.boatX > 240)
        g.setThingsForTesting([.init(id: 1, kind: .buoy, x: g.boatX - 35, y: g.boatY, r: 9, spin: 0)])
        let miles = g.miles
        g.size = CGSize(width: 240, height: 480)
        #expect(g.phase == .paused && !g.holding)
        #expect(g.boatX < 240 - BoatGameModel.bank && g.gapX < 240 - BoatGameModel.bank)
        #expect(abs(g.things[0].x - (g.boatX - 35)) < 0.001)
        #expect(abs(g.things[0].y - g.boatY) < 0.001)
        g.resume()
        g.frame(t0 + 100)
        #expect(g.miles == miles)
        for i in 1...30 { g.frame(t0 + 100 + Double(i) / 30) }
        #expect(g.phase == .sailing)
    }

    @MainActor @Test func releasingTheGameReleasesItsDisplayLinkTarget() {
        weak var loop: GameLoop?
        do {
            let g = BoatGameModel(random: TestRandom())
            loop = g.loop
            g.loop.attach(g)
            g.start()
            #expect(loop != nil)
        }
        #expect(loop == nil)
    }

    @Test func helmCrossesTheSeamAndHubWithoutJumping() {
        let (g, _) = sailing()
        g.dragHelm(angle: .pi - 0.1)
        g.dragHelm(angle: -.pi + 0.1)
        #expect(abs(g.wheel - 0.2) < 0.001)
        g.dragHelm(angle: nil)
        g.dragHelm(angle: 0.1)
        #expect(abs(g.wheel - 0.2) < 0.001)
        g.releaseHelm()
        g.dragHelm(angle: 2)
        #expect(abs(g.wheel - 0.2) < 0.001)
    }

    @Test func aNudgeSettlesInTimeForTheNextGate() {
        let (g, t0) = sailing()
        let start = g.boatX
        g.nudge(1)
        #expect(g.wheelSide == .starboard)
        for i in 1...30 { g.step(to: t0 + Double(i) / 30) }
        #expect(g.boatX > start && g.wheelSide == .midships)
        #expect(g.wheel == 0 && abs(g.heading) < 0.005)
    }

    @Test func pausingFreezesTheCourseAndDropsTheInterruptedDrag() {
        let (g, t0) = sailing()
        g.dragHelm(angle: 0)
        g.dragHelm(angle: 0.5)
        g.step(to: t0 + 0.03)
        let miles = g.miles, y = g.things.first?.y, wheel = g.wheel
        g.pause()
        #expect(g.phase == .paused && !g.holding)
        g.nudge(-1)
        g.frame(t0 + 120)
        #expect(g.phase == .paused && g.miles == miles && g.wheel == wheel)
        g.resume()
        g.frame(t0 + 240)
        #expect(g.miles == miles && g.things.first?.y == y)
        g.frame(t0 + 240.03)
        #expect(g.miles > miles && g.wheel < wheel)
    }

    @Test(arguments: [30, 60])
    func followingTheFirstThreeCoinsEarnsABonus(fps: Int) {
        let (g, t0) = sailing()
        // Steer only toward the nearest visible coin, with a quarter turn
        // or less. Exercise the real spawns, movement and collisions together.
        g.holding = true
        for frame in 1...(fps * 8) {
            if let coin = g.things.first(where: { $0.kind == .coin && $0.y > 0 && $0.y < g.boatY }) {
                let target = min(.pi / 2, max(-.pi / 2, (coin.x - g.boatX) * 0.035))
                g.turn(by: target - g.wheel)
            }
            g.step(to: t0 + Double(frame) / Double(fps))
            if g.phase == .aground || g.coins == 3 { break }
        }
        #expect(g.phase == .sailing)
        #expect(g.streak == 3 && g.pickup?.bonus == true)
        #expect(g.wake.count <= 26)
    }

    @Test func collectThreeMissOneAndRestart() {
        let (g, t0) = sailing()
        for i in 1...6 {
            g.setThingsForTesting([.init(id: i, kind: .coin, x: g.boatX, y: g.boatY, r: 8, spin: 0)])
            g.step(to: t0 + Double(i) * 0.03)
            #expect(g.coins == i && g.streak == i && g.things.isEmpty)
            #expect(g.pickup?.bonus == i.isMultiple(of: 3))
            #expect(g.score.coins == i && g.score.streak == i)
            #expect(g.score.tenths == Int((g.miles * 10).rounded()))
            let bonus = Double(i + i / 3) * 0.1
            #expect(abs(g.miles - g.waterPhase / 900 - bonus) < 0.00001)
        }
        let miss = BoatGameModel.Thing(id: 7, kind: .coin, x: 80, y: g.boatY + 21, r: 8, spin: 0)
        g.setThingsForTesting([miss])
        g.step(to: t0 + 0.21)
        #expect(g.streak == 0 && g.longestStreak == 6 && g.coins == 6)
        g.setThingsForTesting(g.things + [.init(id: 8, kind: .coin, x: g.boatX, y: g.boatY, r: 8, spin: 0)])
        g.step(to: t0 + 0.24)
        #expect(g.streak == 1 && g.pickup?.bonus == false)
        g.start()
        #expect(g.streak == 0 && g.longestStreak == 0 && g.coins == 0)
        #expect(g.miles == 0 && g.pickup == nil)
        #expect(g.score == BoatGameModel.Score(tenths: 0, coins: 0, streak: 0))
    }

    @Test func aBowStrikeEndsScoringBeforeTheSplash() {
        let (g, t0) = sailing()
        g.setThingsForTesting([
            .init(id: 1, kind: .coin, x: g.boatX, y: g.boatY, r: 8, spin: 0),
            .init(id: 2, kind: .buoy, x: g.boatX, y: g.boatY - 30, r: 9, spin: 0)
        ])
        g.frame(t0 + 0.02)
        #expect(g.phase == .aground && g.impact?.cause == "Hit a buoy")
        #expect(g.coins == 0)
        let result = g.miles
        for i in 1...20 { g.frame(t0 + Double(i) / 30) }
        #expect(g.miles == result && g.splashAge == BoatGameModel.splashDuration)
        g.start()
        #expect(g.phase == .sailing && g.impact == nil && g.splashAge == 0)
    }

    @Test func anAngledLogHasRoundedEndsAndTheSailCanBrushPast() {
        let (g, t0) = sailing()
        let log = BoatGameModel.Thing(id: 1, kind: .log, x: 100, y: 100, r: 30, spin: .pi / 4)
        #expect(BoatGameModel.touches(log, x: 132, y: 132, r: 10))
        #expect(!BoatGameModel.touches(log, x: 134, y: 134, r: 10))
        g.setThingsForTesting([.init(id: 2, kind: .rock, x: g.boatX - 25, y: g.boatY + 10, r: 14, spin: 0)])
        g.step(to: t0 + 0.02)
        #expect(g.phase == .sailing)
    }

    @Test(arguments: [240.0, 320, 390, 460])
    func everyRowLeavesAWayThroughWithinReach(width: Double) {
        let g = BoatGameModel(random: TestRandom())
        g.size = CGSize(width: width, height: 500)
        g.start()
        #expect(g.gapX == width / 2)
        #expect(g.things.first(where: { $0.kind == .coin })?.x == g.boatX)
        var riskCoins = 0
        for row in 1...240 {
            let lastGap = g.gapX, previousSpacing = g.spacing
            g.setElapsedForTesting(Double(row) * 2)
            g.setThingsForTesting([])
            g.spawnRow()
            let left = g.gapX - g.gapWidth / 2, right = g.gapX + g.gapWidth / 2
            #expect(g.gapWidth >= 76 && left >= 23.99 && right <= width - 23.99)
            #expect(abs(g.gapX - lastGap) <= previousSpacing / g.speed * 100)
            let coins = g.things.filter { $0.kind == .coin }
            #expect(coins.count == (row % 4 == 3 ? 0 : 1))
            for coin in coins where coin.x != g.gapX {
                riskCoins += 1
                #expect(row >= 6 && row % 4 == 2)
                #expect(coin.x >= left + 14.99 && coin.x <= right - 14.99)
                #expect(abs(coin.x - g.gapX) > BoatGameModel.pickupRadius)
                #expect(abs(coin.x - lastGap) <= abs(g.gapX - lastGap))
                #expect(g.things.contains { $0.kind != .coin && ($0.x - g.gapX) * (coin.x - g.gapX) > 0 })
            }
            for t in g.things where t.kind != .coin {
                let extent = t.r + (t.kind == .log ? 6 : 0)
                #expect(t.x - extent >= 23.99 && t.x + extent <= width - 23.99)
                #expect(t.x + extent <= left + 0.001 || t.x - extent >= right - 0.001)
            }
        }
        #expect(riskCoins > 0)
    }

    @Test func itGetsHarderButLevelsOff() {
        let g = BoatGameModel(random: TestRandom())
        g.setElapsedForTesting(0); let s0 = g.speed
        g.setElapsedForTesting(120); let s2 = g.speed
        g.setElapsedForTesting(3600); let sEnd = g.speed
        #expect(s0 < s2 && s2 < sEnd)
        #expect(sEnd <= 310)
    }
}
