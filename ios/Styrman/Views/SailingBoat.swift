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
                var boat = g
                boat.translateBy(x: bx * w, y: y - 2 * w / 120) // floats: the keel just under
                boat.rotate(by: .radians(tilt))
                let u = w / 120 // drawn on a 120-wide boat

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
                let flutter = reduceMotion ? 0 : sin(t * 7) * 1.2
                flag.move(to: CGPoint(x: 0, y: -46 * u))
                flag.addLine(to: CGPoint(x: -8 * u, y: (-44 + flutter) * u))
                flag.addLine(to: CGPoint(x: 0, y: -42 * u))
                flag.closeSubpath()

                let ink = Theme.textPrimary
                boat.fill(main, with: .color(ink.opacity(0.14)))
                boat.fill(jib, with: .color(ink.opacity(0.08)))
                boat.stroke(main, with: .color(ink), style: StrokeStyle(lineWidth: 1.2 * u, lineJoin: .round))
                boat.stroke(jib, with: .color(ink), style: StrokeStyle(lineWidth: 1.2 * u, lineJoin: .round))
                boat.stroke(mast, with: .color(ink), style: StrokeStyle(lineWidth: 1.6 * u, lineCap: .round))
                boat.fill(flag, with: .color(Theme.attention))
                boat.fill(hull, with: .color(ink))

                // A low swell in front.
                let front = water(offset: h * 0.09, phase: 0.61, amp: amp * 0.5)
                g.stroke(front, with: .color(Theme.textSecondary.opacity(0.3)),
                         style: StrokeStyle(lineWidth: 1.2, lineCap: .round))
            }
        }
        .frame(width: width, height: width * 0.62)
        .accessibilityHidden(true)
    }
}

#Preview {
    VStack(spacing: 40) {
        SailingBoat()
        SailingBoat(width: 200)
    }
    .padding()
}
