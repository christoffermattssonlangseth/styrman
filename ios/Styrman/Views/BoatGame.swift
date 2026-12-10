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

    private var board: SailBoard? { session.flatMap { connection.sailBoard(for: $0) } }

    var body: some View {
        NavigationStack {
            VStack(spacing: 0) {
                // The game runs on its own display link, outside SwiftUI's updates
                // (stepping it from a view body changed state mid-update: that
                // was the stutter and the odd jumps). Only the water, the score
                // and the wheel read `tick`, so only they redraw each frame.
                Canvas { g, size in
                    _ = game.tick
                    BoatGameDrawing.draw(game, in: &g, size: size)
                }
                .onGeometryChange(for: CGSize.self) { $0.size } action: { game.size = $0 }
                .clipped()
                .overlay(alignment: .topLeading) { scoreBoard }
                .overlay { card }
                .waitingPresentation(presented: true)
                HelmWheel(game: game)
                .frame(height: 170)
                .frame(maxWidth: .infinity)
                // The water runs on under the wheel (no panel of its own,
                // which showed as a black box in dark mode).
                .background {
                    Canvas { g, size in
                        _ = game.tick
                        BoatGameDrawing.drawWater(game, in: &g, size: size, top: game.size.height)
                    }
                    .clipped()
                }
            }
            // Paper all the way down: behind the home indicator too (the sheet's own
            // black showed under the wheel).
            .background(Theme.canvas.ignoresSafeArea())
            .focusable()
            .focused($focused)
            .focusEffectDisabled()
            .onKeyPress(.leftArrow) { game.nudge(-1); return .handled }
            .onKeyPress(.rightArrow) { game.nudge(1); return .handled }
            .onKeyPress(.space) { startIfIdle(); return .handled }
            .onKeyPress(.return) { startIfIdle(); return .handled }
            .onAppear {
                focused = true; game.loop.attach(game)
                if let session { connection.getSailBoard(session: session) }
            }
            .onDisappear { game.loop.stop() }
            // Turning the wheel downwards must not pull the sheet away.
            .interactiveDismissDisabled(game.phase == .sailing)
            .onChange(of: game.phase) { _, phase in
                guard phase == .aground else { return }
                best = max(best, game.miles)
                if let session, board != nil {
                    connection.postSailRun(session: session, miles: game.miles, coins: game.coins)
                }
            }
            .navigationTitle("Sail")
            .toolbarBackground(Theme.canvas, for: .navigationBar)
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .confirmationAction) { Button("Done") { dismiss() } }
            }
        }
    }

    private var scoreBoard: some View {
        let _ = game.tick
        return HStack(spacing: 10) {
            Label(BoatGameModel.format(game.miles), systemImage: "sailboat")
            if game.coins > 0 { Label("\(game.coins)", systemImage: "circle.circle.fill").foregroundStyle(Theme.attention) }
        }
        .font(.callout.weight(.semibold).monospacedDigit())
        .foregroundStyle(Theme.textPrimary)
        .padding(14)
        .opacity(game.phase == .ready ? 0 : 1)
    }

    @ViewBuilder
    private var card: some View {
        switch game.phase {
        case .ready:
            VStack(spacing: 10) {
                Text("Set sail").font(.title2.weight(.bold))
                Text(steerHint).font(.callout).foregroundStyle(Theme.textSecondary).multilineTextAlignment(.center)
                if best > 0 { Text("Best: \(BoatGameModel.format(best))").font(.footnote).foregroundStyle(Theme.textSecondary) }
                if let board, !board.entries.isEmpty { leaderboard(board) }
                Button("Cast off") { game.start() }.buttonStyle(.borderedProminent).tint(Theme.solid).padding(.top, 4)
            }
            .padding(24)
            .background(Theme.canvas, in: RoundedRectangle(cornerRadius: 18, style: .continuous))
            .overlay(RoundedRectangle(cornerRadius: 18, style: .continuous).strokeBorder(Theme.hairline))
            .padding(32)
        case .aground:
            VStack(spacing: 10) {
                Text("Ran aground").font(.title2.weight(.bold))
                Text("\(BoatGameModel.format(game.miles))\(game.coins > 0 ? " · \(game.coins) coins" : "")")
                    .font(.title3.monospacedDigit())
                Text(game.miles >= best ? "A new best!" : "Best: \(BoatGameModel.format(best))")
                    .font(.footnote).foregroundStyle(game.miles >= best ? Theme.attention : Theme.textSecondary)
                // Your place, updated when the Mac answers the run.
                if let line = board?.placeLine {
                    Text(line).font(.footnote.weight(.semibold)).foregroundStyle(Theme.textPrimary)
                }
                Button("Sail again") { game.start() }.buttonStyle(.borderedProminent).tint(Theme.solid).padding(.top, 4)
            }
            .padding(24)
            .background(Theme.canvas, in: RoundedRectangle(cornerRadius: 18, style: .continuous))
            .overlay(RoundedRectangle(cornerRadius: 18, style: .continuous).strokeBorder(Theme.hairline))
            .padding(32)
        case .sailing:
            EmptyView()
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
        "Turn the wheel to steer (drag round it, or ← →). Mind the rocks, buoys and logs; pick up the coins."
        #else
        "Turn the wheel to steer: drag round it. Mind the rocks, buoys and logs; pick up the coins."
        #endif
    }

    private func startIfIdle() { if game.phase != .sailing { game.start() } }
}

/// The game's state and rules, stepped once a frame. A reference type the view
/// doesn't observe for every move (the timeline redraws it); only `phase` changes
/// go through SwiftUI.
@Observable
final class BoatGameModel {
    enum Phase { case ready, sailing, aground }
    enum Kind { case rock, buoy, log, coin }

    struct Thing: Identifiable {
        let id: Int
        let kind: Kind
        var x: Double
        var y: Double
        let r: Double          // radius; a log's half length
        let spin: Double       // a rock's shape and a log's angle
    }

    /// What SwiftUI watches: the phase, and a frame counter the drawing reads.
    private(set) var phase: Phase = .ready
    private(set) var tick = 0
    @ObservationIgnored let loop = GameLoop()
    @ObservationIgnored var size: CGSize = CGSize(width: 390, height: 700)
    @ObservationIgnored private(set) var boatX: Double = 195
    @ObservationIgnored private(set) var heading: Double = 0
    /// The wheel's angle in radians (+ is to starboard, right), within ±`maxWheel`.
    @ObservationIgnored private(set) var wheel: Double = 0
    @ObservationIgnored var holding = false
    static let maxWheel = Double.pi
    @ObservationIgnored private(set) var things: [Thing] = []
    @ObservationIgnored private(set) var wake: [CGPoint] = []
    @ObservationIgnored private(set) var travelled: Double = 0
    @ObservationIgnored private(set) var elapsed: Double = 0
    @ObservationIgnored private(set) var waterPhase: Double = 0
    @ObservationIgnored private var nextSpawn: Double = 0
    @ObservationIgnored private var last: Date?
    @ObservationIgnored private var serial = 0
    @ObservationIgnored private(set) var coins = 0

    /// Distance in nautical miles, at a playful scale.
    var miles: Double { travelled / 900 }
    var boatY: Double { size.height * 0.78 }
    /// Points a second the water moves: picks up over a minute or so.
    /// How far into the run's difficulty: 0 at the start, rising quickly at
    /// first then slowly (half way after about a minute and three quarters,
    /// 0.9 after six minutes), never quite 1.
    var difficulty: Double { 1 - exp(-elapsed / 150) }
    /// Faster over time: 150 at the start, about 205 after a minute, 290 after
    /// five, never more than 310.
    var speed: Double { 150 + 160 * difficulty }
    /// The clear way through the last row, which the next row's gap is always within reach of.
    @ObservationIgnored private(set) var gapX: Double = 195

    /// How far each bank reaches into the picture.
    static let bank = 18.0

    static func format(_ miles: Double) -> String { String(format: "%.1f nm", miles) }

    func start() {
        things = []; wake = []; travelled = 0; elapsed = 0; coins = 0
        boatX = size.width / 2; heading = 0; wheel = 0
        nextSpawn = 60; last = nil; gapX = size.width / 2
        phase = .sailing
        loop.run(true)
    }

    /// One frame of the display link: step, then let the drawing know.
    func frame(_ now: Date) {
        step(to: now)
        tick &+= 1
        if phase != .sailing { loop.run(false) }
    }

    func turn(by radians: Double) {
        wheel = min(max(wheel + radians, -Self.maxWheel), Self.maxWheel)
    }
    /// A key press: a quarter turn of the wheel.
    func nudge(_ dir: Double) {
        if phase != .sailing { start(); return }
        turn(by: dir * .pi / 4)
    }

    /// Moves the world on to `now`: called from the timeline, once a frame.
    func step(to now: Date) {
        defer { last = now }
        guard phase == .sailing, let last else { return }
        let dt = min(max(now.timeIntervalSince(last), 0), 1.0 / 20)
        elapsed += dt
        let v = speed
        travelled += v * dt
        waterPhase += v * dt

        // The helm: the wheel sets the rudder, the boat comes round to it and
        // crabs across the channel the way it points. Let go and the wheel
        // eases back towards midships.
        if !holding { wheel -= wheel * min(1, dt * 2.5) }
        // Half a turn either way is hard over. Small turns already bite (the
        // curve is steeper near midships) and the boat answers quickly.
        let r = wheel / Self.maxWheel
        let rudder = (r < 0 ? -1 : 1) * pow(abs(r), 0.7)
        heading += (rudder * 0.9 - heading) * min(1, dt * 7)
        // Across the channel at a pace of its own, not the water's: at full
        // speed it used to fly sideways.
        boatX += sin(heading) * 300 * dt
        // The banks: touch one and you're aground, as on a rock (hugging the
        // edge used to keep you safe for ever).
        let edge = Self.bank + 8
        if boatX < edge || boatX > size.width - edge {
            boatX = min(max(boatX, edge), size.width - edge)
            phase = .aground
            return
        }

        for i in things.indices { things[i].y += v * dt }
        things.removeAll { $0.y > size.height + 60 }

        wake.append(CGPoint(x: boatX, y: boatY + 16))
        wake = wake.map { CGPoint(x: $0.x, y: $0.y + v * dt) }.filter { $0.y < size.height + 10 }
        if wake.count > 40 { wake.removeFirst(wake.count - 40) }

        nextSpawn -= v * dt
        if nextSpawn <= 0 { spawnRow() }

        // Coins collected, anything else and you're aground.
        let hitR = 11.0
        var aground = false
        things.removeAll { t in
            guard Self.touches(t, x: boatX, y: boatY, r: hitR) else { return false }
            if t.kind == .coin { coins += 1; travelled += 90; return true }
            aground = true
            return false
        }
        if aground { phase = .aground }
    }

    /// The widest clear way a row can leave; it narrows as the run goes on.
    var gapWidth: Double { 120 - 45 * difficulty }

    /// A row of obstacles across the channel. Each row leaves a clear way
    /// through that the boat can reach from the last one in the time between
    /// rows, so it gets harder (faster, closer, narrower) but never impossible.
    func spawnRow() {
        let w = size.width
        let d = difficulty
        let seconds = (1.2 - 0.5 * d) * Double.random(in: 0.9...1.15)   // until the next row
        nextSpawn = seconds * speed
        // How far across the boat can surely get in that time (well under its best).
        let reach = 300 * sin(0.9) * seconds * 0.55
        let gap = gapWidth
        gapX = min(max(gapX + Double.random(in: -reach...reach), gap / 2 + Self.bank + 4), w - gap / 2 - Self.bank - 4)
        let clear = (gapX - gap / 2)...(gapX + gap / 2)

        let count = Double.random(in: 0...1) < 0.3 + 0.5 * d ? 2 : 1
        var placed: [ClosedRange<Double>] = [clear]
        for _ in 0..<count {
            let kind: Kind = [.rock, .rock, .buoy, .log].randomElement()!
            let r: Double = switch kind {
            case .rock: Double.random(in: 13...24)
            case .buoy: 9
            case .log: Double.random(in: 24...36)
            case .coin: 8
            }
            for _ in 0..<10 {
                let x = Double.random(in: r...(w - r))
                let span = (x - r - 6)...(x + r + 6)
                guard !placed.contains(where: { $0.overlaps(span) }) else { continue }
                placed.append(span)
                add(kind, x: x, r: r)
                break
            }
        }
        // Now and then a coin, often on the clear way, sometimes a little off it.
        if Double.random(in: 0...1) < 0.3 {
            let x = Double.random(in: 0...1) < 0.7 ? gapX : Double.random(in: 24...(w - 24))
            if !placed.dropFirst().contains(where: { $0.contains(x) }) { add(.coin, x: x, r: 8) }
        }
    }

    private func add(_ kind: Kind, x: Double, r: Double) {
        serial += 1
        things.append(Thing(id: serial, kind: kind, x: x, y: -40, r: r, spin: Double.random(in: -0.6...0.6)))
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

    static func draw(_ game: BoatGameModel, in g: inout GraphicsContext, size: CGSize) {
        drawWater(game, in: &g, size: size, top: 0)

        // The wake: two lines spreading out behind the boat, fading.
        let wake = game.wake
        if wake.count > 2 {
            for side in [-1.0, 1.0] {
                var p = Path()
                for (i, pt) in wake.reversed().prefix(7).enumerated() {
                    let spread = 5 + Double(i) * 0.9
                    let q = CGPoint(x: pt.x + side * spread, y: pt.y)
                    i == 0 ? p.move(to: q) : p.addLine(to: q)
                }
                g.stroke(p, with: .color(foam), style: StrokeStyle(lineWidth: 1.2, lineCap: .round))
            }
        }

        for t in game.things { drawThing(t, in: &g) }
        drawBoat(at: CGPoint(x: game.boatX, y: game.boatY), heading: game.heading, in: &g)
    }

    /// The water: ripples and a shore down each side, drifting down. `top` is
    /// where this picture starts in the game's own coordinates (0 for the game,
    /// the game's height for the strip under the wheel), so the two join up.
    static func drawWater(_ game: BoatGameModel, in g: inout GraphicsContext, size: CGSize, top: Double) {
        let gap = 70.0
        let offset = game.waterPhase.truncatingRemainder(dividingBy: gap)
        var ripples = Path()
        var row = 0
        for y in stride(from: -gap + offset, through: top + size.height + gap, by: gap) {
            defer { row += 1 }
            guard y > top - gap else { continue }
            let shift = Double(row % 3) * 37
            for x in stride(from: -20 + shift * 1.6, through: size.width + 40, by: 170) {
                ripples.move(to: CGPoint(x: x, y: y - top))
                ripples.addQuadCurve(to: CGPoint(x: x + 16, y: y - top), control: CGPoint(x: x + 8, y: y - top - 3))
            }
        }
        g.stroke(ripples, with: .color(foam), style: StrokeStyle(lineWidth: 1.2, lineCap: .round))
        drawBanks(game, in: &g, size: size, top: top)
    }

    /// A shore down each side, a wavering ink line with the land lightly
    /// shaded beyond it, drifting down with the water.
    private static func drawBanks(_ game: BoatGameModel, in g: inout GraphicsContext, size: CGSize, top: Double) {
        let b = BoatGameModel.bank
        let ph = game.waterPhase
        for side in [0.0, 1.0] {
            var line = Path(), land = Path()
            let steps = max(Int(size.height / 8), 10)
            for i in 0...steps {
                let y = Double(i) / Double(steps) * size.height
                let wy = y + top
                let wobble = 2.5 * sin((wy - ph) / 23 + side * 2) + 1.5 * sin((wy - ph) / 9 + side)
                let x = side == 0 ? b + wobble : size.width - b + wobble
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
        case .buoy:
            let c = CGRect(x: t.x - t.r, y: t.y - t.r, width: t.r * 2, height: t.r * 2)
            g.fill(Path(ellipseIn: c), with: .color(Color(red: 0.85, green: 0.25, blue: 0.2)))
            g.fill(Path(ellipseIn: c.insetBy(dx: t.r * 0.45, dy: t.r * 0.45)), with: .color(.white))
        case .log:
            var p = Path()
            let dx = cos(t.spin) * t.r, dy = sin(t.spin) * t.r
            p.move(to: CGPoint(x: t.x - dx, y: t.y - dy))
            p.addLine(to: CGPoint(x: t.x + dx, y: t.y + dy))
            g.stroke(p, with: .color(Theme.textPrimary), style: StrokeStyle(lineWidth: 11, lineCap: .round))
            g.stroke(p, with: .color(wood), style: StrokeStyle(lineWidth: 8.5, lineCap: .round))
        case .coin:
            let c = CGRect(x: t.x - t.r, y: t.y - t.r, width: t.r * 2, height: t.r * 2)
            g.fill(Path(ellipseIn: c), with: .color(Theme.attention))
            g.stroke(Path(ellipseIn: c.insetBy(dx: 2.5, dy: 2.5)), with: .color(.white.opacity(0.7)), lineWidth: 1.2)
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
        b.fill(hull.applying(CGAffineTransform(scaleX: 0.7, y: 0.78)), with: .color(Theme.textPrimary.opacity(0.75)))
        // Sail out to one side, filled by the wind, the boom under it.
        let swing = -0.75 - heading * 0.6
        var sail = Path()
        sail.move(to: CGPoint(x: 0, y: -4))
        let end = CGPoint(x: sin(swing) * 30, y: -4 + cos(swing) * 30)
        sail.addQuadCurve(to: end, control: CGPoint(x: end.x * 0.5 + 14, y: (end.y - 4) * 0.5 - 4))
        sail.closeSubpath()
        b.fill(sail.offsetBy(dx: 1.5, dy: 2), with: .color(.black.opacity(0.15)))
        b.fill(sail, with: .color(.white))
        b.stroke(sail, with: .color(Theme.textPrimary.opacity(0.7)), lineWidth: 1.2)
        b.fill(Path(ellipseIn: CGRect(x: -2.5, y: -6.5, width: 5, height: 5)), with: .color(Theme.attention))
    }
}

/// The ship's wheel you steer with: drag round it to turn it (it turns with your
/// finger, like the real thing), and it shows how far over the helm is.
struct HelmWheel: View {
    let game: BoatGameModel
    @State private var lastTouch: Double?

    private var angle: Double { _ = game.tick; return game.wheel }
    private func turn(_ d: Double) { game.turn(by: d) }
    private func hold(_ on: Bool) { game.holding = on }

    var body: some View {
        GeometryReader { geo in
            let c = CGPoint(x: geo.size.width / 2, y: geo.size.height / 2 + 4)
            let r = min(geo.size.height * 0.42, 70)
            // The app's logo, turned: rim, hub ring, eight spokes with their
            // handles, and the prompt in the middle (its red cursor shows where
            // midships is).
            Canvas { g, _ in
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
            }
            .contentShape(Rectangle())
            .gesture(DragGesture(minimumDistance: 0)
                .onChanged { v in
                    // Near the hub the angle jumps about: ignore it there.
                    guard hypot(v.location.x - c.x, v.location.y - c.y) > r * 0.25 else { return }
                    let a = atan2(v.location.y - c.y, v.location.x - c.x)
                    if let last = lastTouch {
                        var d = a - last
                        if d > .pi { d -= 2 * .pi } else if d < -.pi { d += 2 * .pi }
                        turn(d)
                    } else {
                        hold(true)
                    }
                    lastTouch = a
                }
                .onEnded { _ in lastTouch = nil; hold(false) })
            .accessibilityElement()
            .accessibilityLabel("Ship's wheel")
            .accessibilityValue(angle == 0 ? "Midships" : angle > 0 ? "To starboard" : "To port")
            .accessibilityAdjustableAction { dir in turn(dir == .increment ? .pi / 4 : -.pi / 4) }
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
        if on, link == nil {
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
    @objc private func fire(_ l: CADisplayLink) { game?.frame(Date()) }
    #endif
}

#Preview { BoatGame() }

#if DEBUG
extension BoatGameModel {
    func setElapsedForTesting(_ seconds: Double) { elapsed = seconds }
    func clearThingsForTesting() { things = [] }
}
#endif
