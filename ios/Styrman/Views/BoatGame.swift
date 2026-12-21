import SwiftUI
#if canImport(UIKit)
import UIKit
#endif

/// A small game behind the boat at the top of a chat: you sail up a channel seen
/// from above and steer around rocks, buoys and drifting logs, picking up coins.
/// The water speeds up as you go; touching anything runs you aground. You steer
/// with the helm: turn the wheel (drag round it; on the Mac also ← →) and the boat
/// turns, harder the further the wheel is over. Let go and the wheel eases back.
///
/// In team mode a chat in a workspace has a board: each person's best run there.
/// Runs go to it (via the chat's session) and the cards show it; with no board the
/// game keeps only this phone's best.
struct BoatGame: View {
    /// The chat the game was opened from: its workspace has the board.
    var session: String? = nil
    @Environment(\.dismiss) private var dismiss
    @Environment(DaemonConnection.self) private var connection
    @AppStorage("boatGameBest") private var best: Double = 0
    @State private var game = BoatGameModel()
    @FocusState private var focused: Bool
    @Environment(\.scenePhase) private var scenePhase
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @State private var newBest = false

    private var board: SailBoard? { session.flatMap { connection.sailBoard(for: $0) } }

    var body: some View {
        NavigationStack {
            playfield
                .background(Theme.canvas.ignoresSafeArea())
                .focusable()
                .focused($focused)
                .focusEffectDisabled()
                .onKeyPress(keys: [.leftArrow, .rightArrow]) { press in
                    game.nudge(press.key == .leftArrow ? -1 : 1)
                    return .handled
                }
                .onKeyPress(.space, phases: .down) { _ in
                    game.primaryAction(keyTime: CACurrentMediaTime())
                    return .handled
                }
                .onKeyPress(.return, phases: .down) { _ in
                    if game.phase != .sailing { game.primaryAction(keyTime: CACurrentMediaTime()) }
                    return .handled
                }
                .onAppear {
                    focused = true; game.loop.attach(game)
                    if let session { connection.getSailBoard(session: session) }
                }
                .onDisappear { game.loop.stop() }
                .onChange(of: scenePhase) { _, phase in
                    if phase != .active { game.pause() }
                }
                // Turning the wheel downwards must not pull the sheet away.
                .interactiveDismissDisabled(game.phase == .sailing)
                #if os(iOS) && !targetEnvironment(macCatalyst)
                .sensoryFeedback(.impact(weight: .medium), trigger: game.phase) { _, phase in phase == .aground }
                #endif
                .onChange(of: game.phase) { _, phase in
                    guard phase == .aground else { return }
                    newBest = game.miles > best
                    best = max(best, game.miles)
                    if let session, board != nil {
                        connection.postSailRun(session: session, miles: game.miles, coins: game.coins)
                    }
                }
                .navigationTitle("Sail")
                .toolbarBackground(Theme.canvas, for: .navigationBar)
                .navigationBarTitleDisplayMode(.inline)
                .toolbar {
                    ToolbarItem(placement: .cancellationAction) {
                        if game.phase == .sailing {
                            Button("Pause", systemImage: "pause.fill") { game.pause() }
                        }
                    }
                    ToolbarItem(placement: .confirmationAction) { Button("Done") { dismiss() } }
                }
        }
    }

    private var playfield: some View {
        GeometryReader { geo in
            let helmHeight = min(170, geo.size.height * 0.32)
            let channel = CGSize(width: geo.size.width, height: geo.size.height - helmHeight)
            let hub = CGPoint(x: channel.width / 2, y: channel.height + helmHeight / 2 + 2)
            let radius = min(helmHeight * 0.39, 70)
            // The game runs on its own display link, outside SwiftUI's updates
            // (stepping it from a view body changed state mid-update: that
            // was the stutter and the odd jumps). Only the Canvas reads tick.
            Canvas { g, size in
                _ = game.tick
                var water = g
                BoatGameDrawing.draw(game, in: &water, size: size, channel: channel, reduceMotion: reduceMotion)
                BoatGameDrawing.drawHelm(in: g, center: hub, radius: radius, angle: game.wheel)
            }
            .onChange(of: channel, initial: true) { _, size in game.size = size }
            .overlay(alignment: .bottom) {
                BoatScore(game: game, helmRadius: radius).frame(height: helmHeight)
            }
            .overlay(alignment: .bottom) {
                HelmWheel(game: game, radius: radius)
                    .frame(height: helmHeight)
                    .allowsHitTesting(game.phase == .sailing)
            }
            .overlay {
                if game.phase != .sailing {
                    // Keep the helm visible when there's room. On small
                    // screens the board and controls can scroll together.
                    ViewThatFits(in: .vertical) {
                        card.padding(.bottom, helmHeight + channel.height * 0.22)
                        card.padding(.bottom, helmHeight)
                        ScrollView { card.frame(maxWidth: .infinity) }
                            .defaultScrollAnchor(.center, for: .alignment)
                    }
                    .transition(.opacity.animation(reduceMotion || game.phase != .aground
                        ? nil : .easeIn(duration: 0.15).delay(0.25)))
                }
            }
            .waitingPresentation(presented: true)
        }
    }

    private var card: some View {
        VStack(spacing: 10) {
            switch game.phase {
            case .ready:
                Text("Set sail").font(.title2.weight(.bold))
                Text(steerHint).font(.callout).foregroundStyle(Theme.textSecondary).multilineTextAlignment(.center)
                Label("Every third coin in a row earns double.", systemImage: "circle.circle.fill")
                    .font(.footnote.weight(.medium)).foregroundStyle(Theme.attention)
                if best > 0 { Text("Best: \(BoatGameModel.format(best))").font(.footnote).foregroundStyle(Theme.textSecondary) }
                if let board, !board.entries.isEmpty { leaderboard(board) }
            case .aground:
                Text("Ran aground").font(.title2.weight(.bold))
                if let impact = game.impact {
                    Text(impact.cause).font(.callout).foregroundStyle(Theme.textSecondary)
                }
                runStats
                Text(newBest ? "New best!" : "Best: \(BoatGameModel.format(best))")
                    .font(.footnote.weight(.semibold)).foregroundStyle(newBest ? Theme.attention : Theme.textSecondary)
            case .paused:
                Text("Paused").font(.title2.weight(.bold))
                runStats
            case .sailing:
                EmptyView()
            }
            if game.phase != .paused, let line = board?.placeLine {
                Text(line).font(.footnote.weight(.semibold)).foregroundStyle(Theme.textPrimary)
            }
            Button {
                game.primaryAction()
                focused = true
            } label: {
                Text(game.phase == .ready ? "Cast off" : game.phase == .paused ? "Resume" : "Sail again")
                    .fontWeight(.semibold).foregroundStyle(Theme.onSolid)
                    .padding(.horizontal, 18).frame(minHeight: 44)
                    .background(Theme.solid, in: RoundedRectangle(cornerRadius: Theme.Radius.control))
            }
            .buttonStyle(.plain)
            .padding(.top, 4)
        }
        .foregroundStyle(Theme.textPrimary)
        .multilineTextAlignment(.center)
        .padding(20)
        .frame(maxWidth: 340)
        .background(Theme.surface, in: RoundedRectangle(cornerRadius: Theme.Radius.card))
        .overlay(RoundedRectangle(cornerRadius: Theme.Radius.card).strokeBorder(Theme.hairline))
        .padding(.horizontal, 28)
        .padding(.vertical, 8)
    }

    private var runStats: some View {
        VStack(spacing: 6) {
            Text(BoatGameModel.format(game.miles)).font(.title.monospacedDigit().bold())
            if game.coins > 0 {
                Text("\(game.coins) \(game.coins == 1 ? "coin" : "coins") · Best streak \(game.longestStreak)")
                    .font(.callout.monospacedDigit())
            }
        }
    }

    /// The workspace's top five, quietly: rank, name, miles; you in bold.
    private func leaderboard(_ board: SailBoard) -> some View {
        VStack(spacing: 4) {
            if let workspace = board.workspace {
                Text(workspace).font(.caption.weight(.semibold)).foregroundStyle(Theme.textSecondary)
            }
            ForEach(board.top()) { entry in
                HStack(spacing: 8) {
                    Text("\(entry.rank)").frame(width: 18, alignment: .trailing).foregroundStyle(Theme.textSecondary)
                    Text(entry.me ? "\(entry.name) (you)" : entry.name).lineLimit(1)
                    Spacer(minLength: 8)
                    Text(BoatGameModel.format(entry.miles))
                }
                .font(.footnote.monospacedDigit().weight(entry.me ? .semibold : .regular))
                .foregroundStyle(entry.me ? Theme.textPrimary : Theme.textSecondary)
                .accessibilityElement(children: .combine)
            }
        }
        .frame(maxWidth: 220)
        .padding(.vertical, 8)
        .padding(.horizontal, 12)
        .overlay(RoundedRectangle(cornerRadius: 10, style: .continuous).strokeBorder(Theme.hairline))
    }

    private var steerHint: String {
        #if targetEnvironment(macCatalyst)
        "Drag around the wheel or use ← →. Follow the coins past rocks, buoys and logs. Space pauses."
        #else
        "Drag around the wheel to steer. Follow the coins past rocks, buoys and logs."
        #endif
    }
}

/// GameLoop advances the simulation outside view updates. Only the Canvas
/// observes every frame. The controls observe discrete changes.
@Observable
final class BoatGameModel {
    enum Phase { case ready, sailing, paused, aground }
    enum Kind { case rock, buoy, log, coin }
    enum WheelSide: String { case port = "To port", midships = "Midships", starboard = "To starboard" }

    struct Score: Equatable {
        let tenths: Int
        let coins: Int
        let streak: Int
    }

    struct Thing: Identifiable {
        let id: Int
        let kind: Kind
        var x: Double
        var y: Double
        let r: Double          // radius; a log's half length
        let spin: Double       // a rock's shape and a log's angle
    }

    private(set) var phase: Phase = .ready
    private(set) var tick = 0
    private(set) var score = Score(tenths: 0, coins: 0, streak: 0)
    private(set) var wheelSide: WheelSide = .midships
    // Swift's random(in:using:) takes a concrete generator by inout.
    private struct CourseRandom: RandomNumberGenerator {
        var source: any RandomNumberGenerator
        mutating func next() -> UInt64 { source.next() }
    }
    @ObservationIgnored private var random: CourseRandom
    @ObservationIgnored let loop = GameLoop()
    @ObservationIgnored var size: CGSize = CGSize(width: 390, height: 700) {
        didSet {
            guard size != oldValue else { return }
            if phase == .ready { boatX = size.width / 2; return }
            guard phase == .sailing || phase == .paused else { return }
            pause()
            // Move the course with the boat. Shrinking a sheet mustn't
            // squeeze a nearby hazard into the hull on resume.
            // From hard over the released helm coasts about 60 points.
            // Leave room for that, the hull and the wavering shoreline.
            let inset = min(size.width / 2, Self.bank + 80)
            var x = boatX + (size.width - oldValue.width) / 2
            if size.width < oldValue.width { x = min(size.width - inset, max(inset, x)) }
            let dx = x - boatX, dy = (size.height - oldValue.height) * Self.boatHeightFraction
            boatX = x
            let gapInset = min(size.width / 2, Self.bank + 6 + gapWidth / 2)
            gapX = min(size.width - gapInset, max(gapInset, gapX + dx))
            for i in things.indices {
                things[i].x += dx
                things[i].y += dy
            }
            wake.removeAll(keepingCapacity: true)
            pickup = nil
        }
    }
    @ObservationIgnored private(set) var boatX: Double = 195
    @ObservationIgnored private(set) var heading: Double = 0
    /// The wheel's angle in radians (+ is to starboard, right), within ±`maxWheel`.
    @ObservationIgnored private(set) var wheel: Double = 0 {
        didSet {
            let side: WheelSide = wheel == 0 ? .midships : wheel > 0 ? .starboard : .port
            if side != wheelSide { wheelSide = side }
        }
    }
    @ObservationIgnored var holding = false
    static let maxWheel = Double.pi
    @ObservationIgnored private(set) var things: [Thing] = []
    @ObservationIgnored private(set) var wake: [CGPoint] = []
    @ObservationIgnored private(set) var travelled: Double = 0
    @ObservationIgnored private(set) var elapsed: Double = 0
    @ObservationIgnored private(set) var waterPhase: Double = 0
    @ObservationIgnored private var nextSpawn: Double = 0
    @ObservationIgnored private var last: TimeInterval?
    @ObservationIgnored private var splashEndedAt: TimeInterval?
    @ObservationIgnored private var serial = 0
    @ObservationIgnored private(set) var coins = 0

    /// Distance in nautical miles, at a playful scale.
    var miles: Double { travelled / 900 }
    private static let boatHeightFraction = 0.78
    var boatY: Double { size.height * Self.boatHeightFraction }
    /// Half the increase in about 45 seconds. Level off at 310 pt/s.
    var difficulty: Double { 1 - exp(-elapsed / 65) }
    var speed: Double { 150 + 160 * difficulty }
    /// The clear way through the last row, which the next row's gap is always within reach of.
    @ObservationIgnored private(set) var gapX: Double = 195

    /// How far each bank reaches into the picture.
    static let bank = 18.0

    static func format(_ miles: Double) -> String { String(format: "%.1f nm", miles) }

    /// Three forgiving circles along the hull. The sail can brush a hazard.
    private static let hull = [(offset: -18.0, radius: 6.0), (0.0, 10.0), (11.0, 10.0)]
    static let pickupRadius = 22.0
    static let splashDuration = 0.42
    @ObservationIgnored private(set) var streak = 0
    @ObservationIgnored private(set) var longestStreak = 0
    @ObservationIgnored private(set) var pickup: (point: CGPoint, time: Double, bonus: Bool)?
    @ObservationIgnored private(set) var impact: (point: CGPoint, cause: String)?
    @ObservationIgnored private(set) var splashAge = 0.0
    @ObservationIgnored private var lastTouch: Double?
    @ObservationIgnored private var row = 0
    @ObservationIgnored private var direction = 1.0
    @ObservationIgnored private(set) var spacing = 0.0

    init(random: any RandomNumberGenerator = SystemRandomNumberGenerator()) {
        self.random = CourseRandom(source: random)
    }

    deinit { loop.stop() }

    /// The display link stops after the splash. Check the same monotonic
    /// clock on key-down so the grace period needs no timer or extra frames.
    func primaryAction(keyTime: TimeInterval? = nil) {
        switch phase {
        case .ready: start()
        case .aground:
            if let keyTime {
                guard let splashEndedAt, keyTime - splashEndedAt >= 0.3 else { return }
            }
            start()
        case .paused: resume()
        case .sailing: pause()
        }
    }

    func start() {
        things.removeAll(keepingCapacity: true)
        wake.removeAll(keepingCapacity: true)
        travelled = 0; elapsed = 0; coins = 0
        streak = 0; longestStreak = 0; pickup = nil; impact = nil; splashAge = 0
        splashEndedAt = nil
        updateScore()
        boatX = size.width / 2; heading = 0; wheel = 0
        releaseHelm()
        last = nil; gapX = boatX; row = 0
        direction = Bool.random(using: &random) ? 1 : -1
        nextSpawn = 0
        spawnRow()
        phase = .sailing
        loop.run(true)
    }

    func pause() {
        guard phase == .sailing else { return }
        releaseHelm()
        phase = .paused
        loop.stop()
    }

    func resume() {
        guard phase == .paused else { return }
        last = nil
        phase = .sailing
        loop.run(true)
    }

    /// The display link keeps drawing briefly after a hit. The result is
    /// already final, even if the player leaves during the splash.
    func frame(_ now: TimeInterval) {
        step(to: now)
        tick &+= 1
        if phase != .sailing && (phase != .aground || splashAge >= Self.splashDuration) {
            loop.stop()
        }
    }

    func turn(by radians: Double) {
        guard phase == .sailing else { return }
        wheel = min(max(wheel + radians, -Self.maxWheel), Self.maxWheel)
    }

    func dragHelm(angle: Double?) {
        guard phase == .sailing else { return }
        // Lose the bearing at the hub so crossing it can't add half a turn.
        if let angle, let lastTouch {
            let delta = angle - lastTouch
            turn(by: atan2(sin(delta), cos(delta)))
        }
        holding = true
        lastTouch = angle
    }

    func releaseHelm() {
        lastTouch = nil
        holding = false
    }

    func nudge(_ dir: Double) {
        turn(by: dir * .pi / 4)
    }

    func step(to now: TimeInterval) {
        defer { last = now }
        guard let last else { return }
        let dt = min(max(now - last, 0), 1.0 / 20)
        if phase == .aground {
            splashAge = min(Self.splashDuration, splashAge + dt)
            if splashAge == Self.splashDuration && splashEndedAt == nil { splashEndedAt = now }
            return
        }
        guard phase == .sailing, dt > 0 else { return }
        // Short substeps keep a fast diagonal turn from skipping a log tip.
        let steps = Int(ceil(dt * 120))
        for _ in 0..<steps where phase == .sailing { advance(dt / Double(steps)) }
        updateScore()
    }

    private func updateScore() {
        let value = Score(tenths: Int((miles * 10).rounded()), coins: coins, streak: streak)
        if value != score { score = value }
    }

    private func advance(_ dt: Double) {
        elapsed += dt
        let distance = speed * dt
        travelled += distance
        waterPhase += distance

        // Track the wheel while held. On release the rudder and heading
        // settle quickly enough to catch the next gate without countersteer.
        if !holding {
            wheel *= exp(-dt * 7)
            if abs(wheel) < 0.003 { wheel = 0 }
        }
        let r = wheel / Self.maxWheel
        let rudder = (r < 0 ? -1 : 1) * pow(abs(r), 0.8)
        heading += (rudder * 0.9 - heading) * (1 - exp(-dt * (holding ? 11 : 16)))
        let lateral = sin(heading)
        let forward = cos(heading)
        boatX += lateral * 300 * dt

        for i in things.indices { things[i].y += distance }
        things.removeAll { $0.y > size.height + 60 }
        // Sample by distance so the trail has the same length at 30 and 60 Hz.
        for i in wake.indices { wake[i].y += distance }
        let stern = CGPoint(x: boatX - lateral * 18, y: boatY + forward * 18)
        if (wake.last?.y ?? .infinity) - stern.y >= 4 {
            wake.append(stern)
            if wake.count > 26 { wake.removeFirst() }
        }

        nextSpawn -= distance
        if nextSpawn <= 0 { spawnRow() }

        // Resolve hazards first. A fatal contact never earns a pickup.
        for (offset, radius) in Self.hull {
            let x = boatX - lateral * offset, y = boatY + forward * offset
            if x - radius <= bankX(at: y, right: false) || x + radius >= bankX(at: y, right: true) {
                ground(at: CGPoint(x: x, y: y), cause: "Hit the bank")
                return
            }
            for t in things where t.kind != .coin && abs(t.y - y) < 55 {
                if Self.touches(t, x: x, y: y, r: radius) {
                    ground(at: CGPoint(x: x, y: y), cause: "Hit a \(t.kind)")
                    return
                }
            }
        }
        things.removeAll { t in
            guard t.kind == .coin else { return false }
            if hypot(t.x - boatX, t.y - boatY) <= Self.pickupRadius {
                coins += 1
                streak += 1
                longestStreak = max(streak, longestStreak)
                let bonus = streak.isMultiple(of: 3)
                travelled += bonus ? 180 : 90
                pickup = (CGPoint(x: t.x, y: t.y), elapsed, bonus)
                return true
            }
            // Count a miss once, as the coin slips out of reach astern.
            let missY = boatY + Self.pickupRadius
            if t.y > missY && t.y - distance <= missY { streak = 0 }
            return false
        }
    }

    private func ground(at point: CGPoint, cause: String) {
        releaseHelm()
        impact = (point, cause)
        phase = .aground
    }

    func bankX(at y: Double, right: Bool) -> Double {
        let side = right ? 1.0 : 0.0
        let level = y - waterPhase
        let wobble = 2.5 * sin(level / 23 + side * 2) + 1.5 * sin(level / 9 + side)
        return (right ? size.width - Self.bank : Self.bank) + wobble
    }

    var gapWidth: Double { 120 - 44 * difficulty }

    /// Three marked gates, then a single hazard and a longer beat to recover.
    /// The first coin is straight ahead. Subsequent bends usually continue
    /// in the same direction, turning back before they run out of channel.
    func spawnRow() {
        let w = size.width
        let margin = Self.bank + 6
        let half = gapWidth / 2
        let limit = max(0, w / 2 - margin - half)
        let centre = w / 2
        let rest = row % 4 == 3
        if row > 0 {
            // Use the distance from the previous row. Allow for acceleration
            // on approach and leave over half the helm's travel for corrections.
            let reach = min(60 + 35 * difficulty, spacing / (speed + 12) * 100)
            let shift = reach * Double.random(in: 0.55...0.95, using: &random)
            if abs(gapX + direction * shift - centre) > limit { direction *= -1 }
            gapX = min(centre + limit, max(centre - limit, gapX + direction * shift))
        }
        let seconds = (1.18 - 0.43 * difficulty) * (rest ? 1.25 : Double.random(in: 0.94...1.06, using: &random))
        spacing = seconds * speed
        nextSpawn += spacing

        // Place from the passage outwards. Reserve the full rounded end of
        // each log and fall back to a buoy when only a small pocket fits.
        // Occasionally tempt the player toward a hazard for the third
        // coin. Offset toward the previous gate, keeping the middle clear.
        let risk = row >= 6 && row % 4 == 2 && Bool.random(using: &random)
        var coinX = gapX
        let sides = rest ? [-direction] : [-1.0, 1.0]
        for side in sides {
            let space = (side < 0 ? gapX : w - gapX) - half - margin
            guard space >= 18 else { continue }
            let kind: Kind
            let radius: Double
            if row > 1, space >= 60, Double.random(in: 0...1, using: &random) < 0.18 + 0.24 * difficulty {
                kind = .log
                radius = Double.random(in: 24...min(36, space / 2 - 6), using: &random)
            } else if space >= 28, Bool.random(using: &random) {
                kind = .rock
                radius = Double.random(in: 14...min(24, space / 2), using: &random)
            } else {
                kind = .buoy
                radius = 9
            }
            let extent = radius + (kind == .log ? 6 : 0)
            let slack = min(16, max(0, space - 2 * extent))
            let padding = Double.random(in: 0...slack, using: &random)
            let x = gapX + side * (half + extent + padding)
            add(kind, x: x, r: radius)
            if risk && side == -direction {
                // Keep it outside the centre line's pickup radius, with
                // at least 15 points of room to the hazard on that side.
                coinX += side * min(32, half - 15)
            }
        }
        if !rest { add(.coin, x: coinX, r: 8) }
        if rest, Bool.random(using: &random) { direction *= -1 }
        row += 1
    }

    private func add(_ kind: Kind, x: Double, r: Double) {
        serial += 1
        let spin = Double.random(in: -0.6...0.6, using: &random)
        things.append(Thing(id: serial, kind: kind, x: x, y: -40, r: r, spin: spin))
    }

    /// Whether a circle of radius `r` at (x, y) touches `t` (a log is a short thick line).
    static func touches(_ t: Thing, x: Double, y: Double, r: Double) -> Bool {
        if t.kind == .log {
            let dx = cos(t.spin) * t.r, dy = sin(t.spin) * t.r
            let ax = t.x - dx, ay = t.y - dy, bx = t.x + dx, by = t.y + dy
            let len2 = (bx - ax) * (bx - ax) + (by - ay) * (by - ay)
            let u = max(0, min(1, ((x - ax) * (bx - ax) + (y - ay) * (by - ay)) / len2))
            let px = ax + u * (bx - ax), py = ay + u * (by - ay)
            return hypot(x - px, y - py) < r + 6
        }
        // Rocks are drawn a little ragged: forgive their edge.
        let reach = t.kind == .rock ? t.r * 0.85 : t.r
        return hypot(t.x - x, t.y - y) < reach + r
    }
}

enum BoatGameDrawing {
    /// Ink on paper, like the boat over the chat: faint lines for the water.
    static var foam: Color { Theme.textSecondary.opacity(0.28) }
    static let wood = Color(red: 0.55, green: 0.38, blue: 0.22)

    static func draw(_ game: BoatGameModel, in g: inout GraphicsContext, size: CGSize, channel: CGSize, reduceMotion: Bool) {
        drawWater(game, in: &g, size: size)
        g.clip(to: Path(CGRect(origin: .zero, size: channel)))

        // Spread the wake along the actual course, fading towards the tail.
        for side in [-1.0, 1.0] {
            var p = Path()
            for (i, pt) in game.wake.reversed().enumerated() {
                let spread = 6 + Double(i) * 0.85
                let q = CGPoint(x: pt.x + side * spread, y: pt.y)
                i == 0 ? p.move(to: q) : p.addLine(to: q)
            }
            let start = CGPoint(x: game.boatX, y: game.boatY + 15)
            g.stroke(p, with: .linearGradient(Gradient(colors: [Theme.reasoning.opacity(0.7), .clear]),
                                             startPoint: start, endPoint: CGPoint(x: start.x, y: start.y + 105)),
                     style: StrokeStyle(lineWidth: 1.8, lineCap: .round, lineJoin: .round))
        }
        for t in game.things { drawThing(t, in: &g) }
        drawBoat(at: CGPoint(x: game.boatX, y: game.boatY), heading: game.heading, in: &g)

        if let hit = game.impact {
            if !reduceMotion {
                burst(at: hit.point, progress: game.splashAge / BoatGameModel.splashDuration, color: Theme.error, in: g)
            }
        } else if let pop = game.pickup, game.elapsed - pop.time < 0.6 {
            let progress = (game.elapsed - pop.time) / 0.6
            if !reduceMotion { burst(at: pop.point, progress: progress, color: Theme.attention, in: g) }
            let x = min(max(pop.point.x, 62), channel.width - 62)
            let y = pop.point.y - 36 - (reduceMotion ? 0 : progress * 24)
            let label = Text(pop.bonus ? "+0.2 nm  ×2" : "+0.1 nm")
                .font(.callout.bold().monospacedDigit()).foregroundColor(Theme.attention)
            g.draw(label, at: CGPoint(x: x, y: y))
        }
    }

    private static func burst(at point: CGPoint, progress: Double, color: Color, in context: GraphicsContext) {
        guard progress < 1 else { return }
        var g = context
        g.translateBy(x: point.x, y: point.y)
        g.opacity = 1 - progress
        let radius = 12 + 30 * progress
        var rays = Path()
        for i in 0..<12 {
            let a = Double(i) * .pi / 6
            let length = i.isMultiple(of: 2) ? 10.0 : 4.0
            rays.move(to: CGPoint(x: cos(a) * radius, y: sin(a) * radius))
            rays.addLine(to: CGPoint(x: cos(a) * (radius + length), y: sin(a) * (radius + length)))
        }
        g.stroke(rays, with: .color(color), style: StrokeStyle(lineWidth: 2.5, lineCap: .round))
    }

    /// The same current runs under the helm. Keep each ripple's horizontal
    /// position when the previous row leaves the screen.
    private static func drawWater(_ game: BoatGameModel, in g: inout GraphicsContext, size: CGSize) {
        let gap = 70.0
        let offset = game.waterPhase.truncatingRemainder(dividingBy: gap)
        var ripples = Path()
        var row = -Int(game.waterPhase / gap)
        for y in stride(from: -gap + offset, through: size.height + gap, by: gap) {
            let shift = Double((row % 3 + 3) % 3) * 37
            for x in stride(from: -20 + shift * 1.6, through: size.width + 40, by: 170) {
                ripples.move(to: CGPoint(x: x, y: y))
                ripples.addQuadCurve(to: CGPoint(x: x + 16, y: y), control: CGPoint(x: x + 8, y: y - 3))
            }
            row += 1
        }
        g.stroke(ripples, with: .color(foam), style: StrokeStyle(lineWidth: 1.2, lineCap: .round))
        drawBanks(game, in: &g, size: size)
    }

    /// A shore down each side, a wavering ink line with the land lightly
    /// shaded beyond it, drifting down with the water.
    private static func drawBanks(_ game: BoatGameModel, in g: inout GraphicsContext, size: CGSize) {
        for side in [0.0, 1.0] {
            var line = Path(), land = Path()
            let steps = max(Int(size.height / 8), 10)
            for i in 0...steps {
                let y = Double(i) / Double(steps) * size.height
                let x = game.bankX(at: y, right: side == 1)
                i == 0 ? line.move(to: CGPoint(x: x, y: y)) : line.addLine(to: CGPoint(x: x, y: y))
            }
            land.addPath(line)
            let outer = side == 0 ? 0.0 : size.width
            land.addLine(to: CGPoint(x: outer, y: size.height))
            land.addLine(to: CGPoint(x: outer, y: 0))
            land.closeSubpath()
            g.fill(land, with: .color(Theme.textSecondary.opacity(0.12)))
            g.stroke(line, with: .color(Theme.textPrimary.opacity(0.55)), lineWidth: 1.2)
        }
    }

    private static func drawThing(_ t: BoatGameModel.Thing, in g: inout GraphicsContext) {
        switch t.kind {
        case .rock:
            // A rounded, lumpy stone: points round a circle, joined by curves
            // through their midpoints.
            let n = 12
            let pts = (0..<n).map { i -> CGPoint in
                let a = Double(i) / Double(n) * 2 * .pi
                let wobble = 0.9 + 0.1 * sin(a * 3 + t.spin * 9) + 0.04 * cos(a * 5 + t.spin * 4)
                return CGPoint(x: t.x + cos(a) * t.r * wobble, y: t.y + sin(a) * t.r * wobble * 0.9)
            }
            func mid(_ a: CGPoint, _ b: CGPoint) -> CGPoint { CGPoint(x: (a.x + b.x) / 2, y: (a.y + b.y) / 2) }
            var p = Path()
            p.move(to: mid(pts[n - 1], pts[0]))
            for i in 0..<n { p.addQuadCurve(to: mid(pts[i], pts[(i + 1) % n]), control: pts[i]) }
            p.closeSubpath()
            g.fill(p, with: .color(Theme.textSecondary.opacity(0.3)))
            g.stroke(p, with: .color(Theme.textPrimary), lineWidth: 1.3)
            var glint = Path()
            glint.addArc(center: CGPoint(x: t.x, y: t.y), radius: t.r * 0.56,
                         startAngle: .degrees(202), endAngle: .degrees(260), clockwise: false)
            g.stroke(glint, with: .color(Theme.textPrimary.opacity(0.45)),
                     style: StrokeStyle(lineWidth: 1.4, lineCap: .round))
        case .buoy:
            let c = CGRect(x: t.x - t.r, y: t.y - t.r, width: t.r * 2, height: t.r * 2)
            g.fill(Path(ellipseIn: c), with: .color(Theme.error))
            // A white band across the float distinguishes it from a coin
            // even without colour.
            g.fill(Path(roundedRect: CGRect(x: t.x - 7, y: t.y - 2, width: 14, height: 4),
                        cornerRadius: 2), with: .color(.white))
        case .log:
            var p = Path()
            let dx = cos(t.spin) * t.r, dy = sin(t.spin) * t.r
            p.move(to: CGPoint(x: t.x - dx, y: t.y - dy))
            p.addLine(to: CGPoint(x: t.x + dx, y: t.y + dy))
            g.stroke(p, with: .color(Theme.textPrimary), style: StrokeStyle(lineWidth: 11, lineCap: .round))
            g.stroke(p, with: .color(wood), style: StrokeStyle(lineWidth: 8.5, lineCap: .round))
            for side in [-1.0, 1.0] {
                let end = CGRect(x: t.x + side * dx - 3, y: t.y + side * dy - 3, width: 6, height: 6)
                g.fill(Path(ellipseIn: end), with: .color(.white.opacity(0.38)))
            }
        case .coin:
            let c = CGRect(x: t.x - t.r, y: t.y - t.r, width: t.r * 2, height: t.r * 2)
            g.fill(Path(ellipseIn: c), with: .color(Theme.attention))
            g.stroke(Path(ellipseIn: c.insetBy(dx: 2.5, dy: 2.5)), with: .color(Theme.canvas), lineWidth: 1.2)
            g.fill(Path(CGRect(x: t.x - 1, y: t.y - 3, width: 2, height: 6)), with: .color(Theme.canvas))
        }
    }

    /// The boat from above: a pointed hull, the mast, and the sail swung out on its boom.
    private static func drawBoat(at p: CGPoint, heading: Double, in g: inout GraphicsContext) {
        var b = g
        b.translateBy(x: p.x, y: p.y)
        b.rotate(by: .radians(heading))
        b.scaleBy(x: 1.3, y: 1.3)
        var hull = Path()
        hull.move(to: CGPoint(x: 0, y: -24))
        hull.addQuadCurve(to: CGPoint(x: 10, y: 12), control: CGPoint(x: 12, y: -8))
        hull.addLine(to: CGPoint(x: 7, y: 18))
        hull.addLine(to: CGPoint(x: -7, y: 18))
        hull.addLine(to: CGPoint(x: -10, y: 12))
        hull.addQuadCurve(to: CGPoint(x: 0, y: -24), control: CGPoint(x: -12, y: -8))
        hull.closeSubpath()
        b.fill(hull.offsetBy(dx: 2, dy: 3), with: .color(.black.opacity(0.12)))
        b.fill(hull, with: .color(Theme.textPrimary))
        b.fill(hull.applying(CGAffineTransform(scaleX: 0.7, y: 0.78)), with: .color(Theme.canvas.opacity(0.38)))
        // Sail out to one side, filled by the wind, the boom under it.
        let swing = -0.75 - heading * 0.6
        var sail = Path()
        sail.move(to: CGPoint(x: 0, y: -4))
        let end = CGPoint(x: sin(swing) * 30, y: -4 + cos(swing) * 30)
        let belly = CGPoint(x: end.x / 2 - 18 * cos(swing), y: (end.y - 4) / 2 + 18 * sin(swing))
        sail.addQuadCurve(to: end, control: belly)
        sail.closeSubpath()
        b.fill(sail.offsetBy(dx: 1.5, dy: 2), with: .color(.black.opacity(0.15)))
        b.fill(sail, with: .color(.white))
        b.stroke(sail, with: .color(Theme.ink.opacity(0.8)), lineWidth: 1)
        var boom = Path()
        boom.move(to: CGPoint(x: 0, y: -4))
        boom.addLine(to: end)
        b.stroke(boom, with: .color(wood), style: StrokeStyle(lineWidth: 1.5, lineCap: .round))
        b.fill(Path(ellipseIn: CGRect(x: -2.5, y: -6.5, width: 5, height: 5)), with: .color(Theme.attention))
    }

    /// The Styrman helm, with a bright mark on the spoke at midships.
    static func drawHelm(in g: GraphicsContext, center c: CGPoint, radius r: Double, angle: Double) {
        var w = g
        w.translateBy(x: c.x, y: c.y)
        w.rotate(by: .radians(angle))
        let s = r * 1.12 / 40            // the logo's handles reach r = 40
        let ink = Theme.textPrimary
        func ring(_ rr: Double) -> Path { Path(ellipseIn: CGRect(x: -rr * s, y: -rr * s, width: rr * 2 * s, height: rr * 2 * s)) }
        var spokes = Path(), handles = Path()
        for k in 0..<8 {
            let a = Double(k) * .pi / 4
            let at = { (rr: Double) in CGPoint(x: cos(a) * rr * s, y: sin(a) * rr * s) }
            spokes.move(to: at(18.5)); spokes.addLine(to: at(33))
            handles.move(to: at(34)); handles.addLine(to: at(40))
        }
        w.stroke(ring(26.5), with: .color(ink), lineWidth: 4.5 * s)
        w.stroke(ring(17), with: .color(ink), lineWidth: 3 * s)
        w.stroke(spokes, with: .color(ink), style: StrokeStyle(lineWidth: 3.2 * s, lineCap: .round))
        w.stroke(handles, with: .color(ink), style: StrokeStyle(lineWidth: 6 * s, lineCap: .round))
        var prompt = Path()
        prompt.move(to: CGPoint(x: -8.25 * s, y: -6.75 * s))
        prompt.addLine(to: CGPoint(x: -1.5 * s, y: 0))
        prompt.addLine(to: CGPoint(x: -8.25 * s, y: 6.75 * s))
        w.stroke(prompt, with: .color(ink), style: StrokeStyle(lineWidth: 4.2 * s, lineCap: .round, lineJoin: .round))
        var cursor = Path()
        cursor.move(to: CGPoint(x: 1.5 * s, y: 6.75 * s)); cursor.addLine(to: CGPoint(x: 9 * s, y: 6.75 * s))
        w.stroke(cursor, with: .color(Color(red: 0.784, green: 0.333, blue: 0.239)), style: StrokeStyle(lineWidth: 4.2 * s, lineCap: .round))
        w.fill(Path(ellipseIn: CGRect(x: -2 * s, y: -39 * s, width: 4 * s, height: 4 * s)),
               with: .color(Theme.attention))
    }
}

/// Update only when a displayed number changes.
private struct BoatScore: View {
    let game: BoatGameModel
    let helmRadius: Double

    var body: some View {
        let score = game.score
        HStack(spacing: 0) {
            VStack(spacing: 5) {
                Image(systemName: "sailboat")
                Text(BoatGameModel.format(Double(score.tenths) / 10))
            }
            .accessibilityElement(children: .combine)
            .frame(maxWidth: .infinity)
            Color.clear.frame(width: helmRadius * 2.45)
            VStack(spacing: 5) {
                Label("\(score.coins)", systemImage: "circle.circle.fill")
                    .foregroundStyle(Theme.attention)
                if score.streak >= 2 {
                    Text("\(score.streak) in a row").font(.footnote.weight(.medium))
                }
            }
            .frame(maxWidth: .infinity)
        }
        .lineLimit(1)
        .minimumScaleFactor(0.65)
        .font(.callout.weight(.semibold).monospacedDigit())
        .foregroundStyle(Theme.textPrimary)
        .padding(.horizontal, 22)
        .opacity(game.phase == .sailing ? 1 : 0)
        .accessibilityHidden(game.phase != .sailing)
        #if os(iOS) && !targetEnvironment(macCatalyst)
        .sensoryFeedback(.selection, trigger: score.coins) { old, new in new > old }
        #endif
    }
}

/// A touch surface over the wheel drawn in the game's Canvas.
private struct HelmWheel: View {
    let game: BoatGameModel
    let radius: Double
    @GestureState private var dragging = false

    var body: some View {
        GeometryReader { geo in
            let c = CGPoint(x: geo.size.width / 2, y: geo.size.height / 2 + 2)
            Color.clear.contentShape(Rectangle())
                .gesture(DragGesture(minimumDistance: 0)
                    .updating($dragging) { _, active, _ in active = true }
                    .onChanged { v in
                        let dx = v.location.x - c.x, dy = v.location.y - c.y
                        game.dragHelm(angle: hypot(dx, dy) > radius * 0.25 ? atan2(dy, dx) : nil)
                    }
                    .onEnded { _ in game.releaseHelm() })
                .onChange(of: dragging) { _, active in if !active { game.releaseHelm() } }
                .accessibilityElement()
                .accessibilityLabel("Ship's wheel")
                .accessibilityValue(game.wheelSide.rawValue)
                .accessibilityAdjustableAction { dir in game.turn(by: dir == .increment ? .pi / 4 : -.pi / 4) }
        }
    }
}

/// Drives the game once a screen refresh, from outside SwiftUI's view updates.
final class GameLoop: NSObject {
    private weak var game: BoatGameModel?
    #if canImport(UIKit)
    private var link: CADisplayLink?
    #endif

    func attach(_ game: BoatGameModel) { self.game = game; if game.phase == .sailing { run(true) } }

    func run(_ on: Bool) {
        #if canImport(UIKit)
        if on, game != nil, link == nil {
            let l = CADisplayLink(target: self, selector: #selector(fire))
            l.preferredFrameRateRange = CAFrameRateRange(minimum: 30, maximum: 60, preferred: 60)
            l.add(to: .main, forMode: .common)
            link = l
        } else if !on {
            link?.invalidate(); link = nil
        }
        #endif
    }

    func stop() { run(false) }

    #if canImport(UIKit)
    @objc private func fire(_ l: CADisplayLink) {
        guard let game else { stop(); return }
        game.frame(l.targetTimestamp)
    }
    #endif
}

#Preview { BoatGame() }

#if DEBUG
extension BoatGameModel {
    func setElapsedForTesting(_ seconds: Double) { elapsed = seconds }
    func setThingsForTesting(_ fixtures: [Thing]) { things = fixtures }
}
#endif
