import SwiftUI

/// A small sailboat riding the swell, for calm moments: nothing waiting in the
/// Inbox, a conversation loading, no session open. Two rows of waves roll under it
/// and it rises, falls and rocks with the water where it sits. Drawn, so it takes
/// the theme's ink in light and dark; still when Reduce Motion is on.
struct SailingBoat: View {
    var width: CGFloat = 120
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    /// The water's height at `x` (in the view's units, 0...1 across) at time `t`:
    /// two swells of different lengths and speeds, so the motion never quite repeats.
    nonisolated static func swell(_ x: Double, _ t: Double) -> Double {
        0.6 * sin(2 * .pi * (x * 1.3 - t / 2.8)) + 0.4 * sin(2 * .pi * (x * 2.1 - t / 1.9) + 1.1)
    }

    var body: some View {
        TimelineView(.animation(minimumInterval: 1 / 30, paused: reduceMotion)) { ctx in
            let t = reduceMotion ? 0 : ctx.date.timeIntervalSinceReferenceDate
            Canvas { g, size in
                let w = size.width, h = size.height
                let sea = h * 0.68          // the water line
                let amp = h * 0.045         // how high the swell runs

                func water(offset: Double, phase: Double, amp a: Double) -> Path {
                    var p = Path()
                    let steps = 48
                    for i in 0...steps {
                        let x = Double(i) / Double(steps)
                        let y = sea + offset + a * Self.swell(x + phase, t)
                        let pt = CGPoint(x: x * w, y: y)
                        i == 0 ? p.move(to: pt) : p.addLine(to: pt)
                    }
                    return p
                }

                // The far swell, faint, behind the boat.
                g.stroke(water(offset: -h * 0.06, phase: 0.37, amp: amp * 0.6),
                         with: .color(Theme.textSecondary.opacity(0.35)),
                         style: StrokeStyle(lineWidth: 1.5, lineCap: .round))

                // The near swell: the boat rides on it.
                g.stroke(water(offset: 0, phase: 0, amp: amp), with: .color(Theme.textSecondary.opacity(0.8)),
                         style: StrokeStyle(lineWidth: 2, lineCap: .round))

                // The boat sits mid-way and follows the near water: up and down with
                // its height, tilted with its slope.
                let bx = 0.5
                let y = sea + amp * Self.swell(bx, t)
                let slope = (Self.swell(bx + 0.01, t) - Self.swell(bx - 0.01, t)) / 0.02
                let tilt = atan(slope * amp / w) * 0.9
                Self.drawBoat(in: g, at: CGPoint(x: bx * w, y: y - 2 * w / 120), // floats: the keel just under
                              tilt: tilt, unit: w / 120, flutter: reduceMotion ? 0 : sin(t * 7) * 1.2)

                // A low swell in front.
                let front = water(offset: h * 0.09, phase: 0.61, amp: amp * 0.5)
                g.stroke(front, with: .color(Theme.textSecondary.opacity(0.3)),
                         style: StrokeStyle(lineWidth: 1.2, lineCap: .round))
            }
        }
        .frame(width: width, height: width * 0.62)
        .accessibilityHidden(true)
    }
    /// The boat on a 120-wide drawing (`unit` scales it), its waterline at `at`.
    /// Lines keep a visible width when it's drawn small.
    static func drawBoat(in g: GraphicsContext, at point: CGPoint, tilt: Double, unit u: Double, flutter: Double) {
        var boat = g
        boat.translateBy(x: point.x, y: point.y)
        boat.rotate(by: .radians(tilt))

        var hull = Path()
        hull.move(to: CGPoint(x: -22 * u, y: -4 * u))
        hull.addLine(to: CGPoint(x: 24 * u, y: -5 * u))
        hull.addQuadCurve(to: CGPoint(x: 13 * u, y: 3 * u), control: CGPoint(x: 21 * u, y: 2 * u))
        hull.addLine(to: CGPoint(x: -14 * u, y: 3 * u))
        hull.addQuadCurve(to: CGPoint(x: -22 * u, y: -4 * u), control: CGPoint(x: -20 * u, y: 2 * u))
        hull.closeSubpath()

        var mast = Path()
        mast.move(to: CGPoint(x: 0, y: -5 * u))
        mast.addLine(to: CGPoint(x: 0, y: -46 * u))

        var main = Path() // behind the mast, to the boom
        main.move(to: CGPoint(x: -2 * u, y: -44 * u))
        main.addQuadCurve(to: CGPoint(x: -21 * u, y: -9 * u), control: CGPoint(x: -15 * u, y: -24 * u))
        main.addLine(to: CGPoint(x: -2 * u, y: -9 * u))
        main.closeSubpath()

        var jib = Path() // ahead of the mast, to the bow
        jib.move(to: CGPoint(x: 2 * u, y: -40 * u))
        jib.addQuadCurve(to: CGPoint(x: 20 * u, y: -8 * u), control: CGPoint(x: 14 * u, y: -20 * u))
        jib.addLine(to: CGPoint(x: 2 * u, y: -8 * u))
        jib.closeSubpath()

        var flag = Path()
        flag.move(to: CGPoint(x: 0, y: -46 * u))
        flag.addLine(to: CGPoint(x: -8 * u, y: (-44 + flutter) * u))
        flag.addLine(to: CGPoint(x: 0, y: -42 * u))
        flag.closeSubpath()

        let ink = Theme.textPrimary
        let line = max(0.9, 1.2 * u)
        boat.fill(main, with: .color(ink.opacity(0.14)))
        boat.fill(jib, with: .color(ink.opacity(0.08)))
        boat.stroke(main, with: .color(ink), style: StrokeStyle(lineWidth: line, lineJoin: .round))
        boat.stroke(jib, with: .color(ink), style: StrokeStyle(lineWidth: line, lineJoin: .round))
        boat.stroke(mast, with: .color(ink), style: StrokeStyle(lineWidth: max(1, 1.6 * u), lineCap: .round))
        boat.fill(flag, with: .color(Theme.attention))
        boat.fill(hull, with: .color(ink))
    }
}

/// A strip of water over the message box, with the boat on it. While the agent
/// works the boat sails across (and comes round again from the left); between
/// turns it drifts on slowly (a sixth of the speed), rocking on the swell, drawn less
/// often (15 a second, against 30 under way) to spare the battery. The strip is
/// always there, so the conversation doesn't jump as turns start and end. With
/// Reduce Motion it stays put.
struct SailingStrip: View {
    let working: Bool
    /// The chat's session: the game's runs go to its workspace's board.
    var session: String? = nil
    var height: CGFloat = 26
    /// One crossing, in seconds of work.
    var crossing: Double = 45
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    /// Between turns it drifts at this share of its working speed.
    static let drift = 1.0 / 6
    @State private var sailed: Double = 0.12 * 45 // starts a little way in
    @State private var since = Date.now
    @State private var playing = false

    var body: some View {
        TimelineView(.animation(minimumInterval: working ? 1 / 30 : 1 / 15, paused: reduceMotion || playing)) { ctx in
            let now = ctx.date
            let t = reduceMotion ? 0 : now.timeIntervalSinceReferenceDate
            let run = reduceMotion ? sailed
                : sailed + max(0, now.timeIntervalSince(since)) * (working ? 1 : Self.drift)
            Canvas { g, size in
                let w = size.width, h = size.height
                let sea = h - 6
                let amp = 2.4
                // Swell of a fixed length in points, however wide the strip.
                func swell(_ x: Double) -> Double { SailingBoat.swell(x / 320, t) }
                var water = Path()
                let steps = max(Int(w / 6), 12)
                for i in 0...steps {
                    let x = Double(i) / Double(steps) * w
                    let pt = CGPoint(x: x, y: sea + amp * swell(x))
                    i == 0 ? water.move(to: pt) : water.addLine(to: pt)
                }
                // The water fades out at both ends.
                g.stroke(water, with: .linearGradient(
                    Gradient(stops: [.init(color: Theme.textSecondary.opacity(0), location: 0),
                                     .init(color: Theme.textSecondary.opacity(0.45), location: 0.12),
                                     .init(color: Theme.textSecondary.opacity(0.45), location: 0.88),
                                     .init(color: Theme.textSecondary.opacity(0), location: 1)]),
                    startPoint: .zero, endPoint: CGPoint(x: w, y: 0)),
                    style: StrokeStyle(lineWidth: 1.2, lineCap: .round))

                let unit = (h - 4) / 52
                let margin = 26 * unit
                let along = (run / crossing).truncatingRemainder(dividingBy: 1)
                let x = margin + along * (w - 2 * margin)
                let slope = (swell(x + 1) - swell(x - 1)) / 2
                // Fades in from the left and out at the right as it comes round.
                let edge = min(along, 1 - along)
                var boat = g
                boat.opacity = min(1, edge / 0.04)
                SailingBoat.drawBoat(in: boat, at: CGPoint(x: x, y: sea + amp * swell(x) - 2 * unit),
                                     // Its own roll on top of the water's slope (the
                                     // swell is long next to the boat): a few degrees.
                                     tilt: atan(slope * amp) * 0.9 + 0.07 * sin(t * 1.4) + 0.03 * sin(t * 2.3 + 1),
                                     unit: unit,
                                     flutter: reduceMotion ? 0 : sin(t * 7) * 1.2)
            }
        }
        .frame(height: height)
        // The distance so far is banked at the old speed whenever the speed changes.
        .onChange(of: working) { was, _ in
            sailed += max(0, Date.now.timeIntervalSince(since)) * (was ? 1 : Self.drift)
            since = .now
        }
        // Tap the boat: a game of sailing it yourself.
        .contentShape(Rectangle())
        .onTapGesture { playing = true }
        .waitingSheet(isPresented: $playing, waitingBar: false) { BoatGame(session: session).macSheet(width: 460, height: 760).presentationBackground(Theme.canvas) }
        .accessibilityElement()
        .accessibilityLabel("Boat")
        .accessibilityHint("Opens a sailing game")
        .accessibilityAddTraits(.isButton)
    }
}

#Preview {
    VStack(spacing: 40) {
        SailingBoat()
        SailingBoat(width: 200)
        SailingStrip(working: true)
    }
    .padding()
}
