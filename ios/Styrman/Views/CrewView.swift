// Crew view (idea 10):
// 1. CrewStripView: compact web at the top of a session with helpers
//    or an `askedBy` peer — lead in the middle, helpers around it, thin lines
//    with travelling dots for `styr ask` & replies, slow pulse while working,
//    amber glow when waiting for you, dashed line for cross-project `askedBy`.
// 2. FleetView: calm live graph on Mac & iPad showing every machine, its
//    sessions, and their helpers, with waiting-for-you sorted first and
//    finished work settled and faded.

import SwiftUI
import UIKit

// MARK: - Shared Animated Avatar Node

struct CrewNodeAvatar: View {
    let member: CrewMember
    var size: CGFloat = 32
    var phase: Double = 0
    var reduceMotion: Bool = false

    @Environment(\.colorScheme) private var scheme

    private var agentColor: Color {
        Theme.color(for: member.session.agent)
    }

    private var pulseValue: Double {
        guard !reduceMotion else { return 0.5 }
        // Smooth sine wave 0...1 over ~2.4s.
        return 0.5 + 0.5 * sin(phase * .pi * 2)
    }

    var body: some View {
        let radius = max(7, size * 0.27)
        ZStack {
            // Amber glow when waiting for user approval.
            if member.isWaitingForUser {
                RoundedRectangle(cornerRadius: radius + 4, style: .continuous)
                    .fill(Theme.attention.opacity(reduceMotion ? 0.28 : (0.18 + 0.16 * pulseValue)))
                    .frame(width: size + 10, height: size + 10)
                    .blur(radius: reduceMotion ? 0 : 3)
            } else if member.isWorking {
                // Slow calm pulse while working.
                let ringScale: CGFloat = reduceMotion ? 1.0 : CGFloat(1.0 + 0.12 * pulseValue)
                RoundedRectangle(cornerRadius: radius + 3, style: .continuous)
                    .strokeBorder(
                        agentColor.opacity(reduceMotion ? 0.55 : (0.22 + 0.45 * (1 - pulseValue))),
                        lineWidth: 2
                    )
                    .frame(width: size + 6, height: size + 6)
                    .scaleEffect(ringScale)
            }

            AgentSquareAvatar(agent: member.session.agent, size: size, radius: radius)
                .opacity(member.isDone ? 0.52 : 1.0)
                .overlay(
                    RoundedRectangle(cornerRadius: radius, style: .continuous)
                        .strokeBorder(borderColor, lineWidth: borderWidth)
                )
        }
        .overlay(alignment: .topTrailing) {
            statusBadge
                .offset(x: 4, y: -4)
        }
        .frame(width: size + 10, height: size + 10)
    }

    private var borderColor: Color {
        if member.isWaitingForUser { return Theme.attention }
        if member.session.status == .error { return Theme.error }
        if member.isCurrent { return Theme.textPrimary.opacity(scheme == .dark ? 0.85 : 0.7) }
        return .clear
    }

    private var borderWidth: CGFloat {
        if member.isWaitingForUser || member.session.status == .error { return 2 }
        if member.isCurrent { return 1.75 }
        return 0
    }

    @ViewBuilder
    private var statusBadge: some View {
        if member.isWaitingForUser {
            Image(systemName: "hand.raised.fill")
                .font(.system(size: Theme.fixed(9), weight: .bold))
                .foregroundStyle(Theme.onSolid)
                .padding(3)
                .background(Theme.attention, in: Circle())
        } else if member.session.status == .error {
            Image(systemName: "exclamationmark")
                .font(.system(size: Theme.fixed(8), weight: .bold))
                .foregroundStyle(.white)
                .padding(3)
                .background(Theme.error, in: Circle())
        }
    }
}

// MARK: - Connecting Line with Optional Travelling Dot

struct CrewEdgeLine: View {
    let kind: CrewEdgeKind
    let traffic: CrewTraffic
    let color: Color
    /// Normalized 0...1 animation phase.
    let phase: Double
    /// True when the lead sits to the right of the other node (so outbound goes right→left).
    let leadOnRight: Bool
    let reduceMotion: Bool

    var body: some View {
        Canvas { ctx, size in
            let midY = size.height / 2
            var path = Path()
            path.move(to: CGPoint(x: 2, y: midY))
            path.addLine(to: CGPoint(x: max(2, size.width - 2), y: midY))

            let strokeStyle: StrokeStyle = kind == .askedBy
                ? StrokeStyle(lineWidth: 1.5, lineCap: .round, dash: [4, 3])
                : StrokeStyle(lineWidth: 1.5, lineCap: .round)

            let lineColor = traffic == .none ? Color.secondary.opacity(0.35) : color.opacity(0.55)
            ctx.stroke(path, with: .color(lineColor), style: strokeStyle)

            // Travelling dot along the line when a `styr ask` message or reply is in flight.
            if traffic != .none && !reduceMotion && size.width > 12 {
                // Determine travel direction left→right (true) or right→left (false).
                let leftToRight: Bool = switch (leadOnRight, traffic) {
                case (false, .outbound): true   // lead on left, sending to helper on right
                case (false, .inbound): false   // helper on right replying to lead on left
                case (true, .outbound): false   // lead on right, sending to helper on left
                case (true, .inbound): true     // helper on left replying to lead on right
                case (_, .none): true
                }

                let t = phase.truncatingRemainder(dividingBy: 1.0)
                let progress = leftToRight ? t : (1.0 - t)
                let x = 4 + (size.width - 8) * progress

                // Soft halo behind the dot
                let haloRect = CGRect(x: x - 5, y: midY - 5, width: 10, height: 10)
                ctx.fill(Path(ellipseIn: haloRect), with: .color(color.opacity(0.28)))

                let dotRect = CGRect(x: x - 3, y: midY - 3, width: 6, height: 6)
                ctx.fill(Path(ellipseIn: dotRect), with: .color(color))
            }
        }
        .frame(height: 18)
        .accessibilityHidden(true)
    }
}

// MARK: - 1. Crew web

struct CrewStripView: View {
    @Environment(\.textSizing) private var textSizing
    let graph: CrewGraph
    /// Optional fixed phase (0...1) for deterministic snapshot rendering.
    var fixturePhase: Double? = nil

    @Environment(\.horizontalSizeClass) private var sizeClass
    @Environment(\.openInFamily) private var openInFamily
    @State private var expanded = false
    @State private var destination: String?
    @State private var coverTarget: String?
    /// Regular width only (Mac, iPad): show the compact row instead of the web.
    /// Default false (web shown), so nothing changes until someone collapses it.
    @AppStorage("crewWeb.collapsed") private var collapsedWide = false

    var body: some View {
        VStack(spacing: 0) {
            if sizeClass == .compact {
                compactRow
                Divider().overlay(Theme.hairline)
            } else {
                wideStrip
                Divider().overlay(Theme.hairline)
            }
        }
        .frame(maxWidth: Theme.readingWidth)
        .frame(maxWidth: .infinity)
        .background(Theme.canvas)
        .fullScreenCover(isPresented: $expanded, onDismiss: {
            if let target = coverTarget {
                coverTarget = nil
                if let openInFamily { openInFamily(target) } else { destination = target }
            }
        }) {
            ExpandedCrewWeb(graph: graph, fixturePhase: fixturePhase) { target in
                coverTarget = target
                expanded = false
            } onClose: {
                expanded = false
            }
            .carryingTextSize(textSizing)
            .waitingPresentation(presented: true)
        }
        // The standalone detail uses the same destination as the original strip.
        .navigationDestination(item: $destination) { id in
            FamilyHost(start: id, elsewhere: { destination = $0 })
        }
    }

    /// Regular width: the full web, or the phone's compact row, with a chevron at the trailing edge.
    private var wideStrip: some View {
        HStack(spacing: 0) {
            if collapsedWide {
                compactRow
            } else {
                CrewWeb(graph: graph, fixturePhase: fixturePhase, onExpand: { expanded = true })
                    .frame(height: 132)
            }
            Button { collapsedWide.toggle() } label: {
                Image(systemName: collapsedWide ? "chevron.down" : "chevron.up")
                    .font(.system(size: Theme.fixed(12), weight: .semibold))
                    .foregroundStyle(Theme.textSecondary)
                    .frame(width: 28, height: 36)
                    .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .help(collapsedWide ? "Show the crew web" : "Collapse the crew to a row")
            .accessibilityLabel(collapsedWide ? "Show crew web" : "Collapse crew")
            .accessibilityHint(collapsedWide ? "Shows the crew as a web" : "Shows the crew as a compact row")
            .padding(.trailing, 4)
        }
    }

    private var compactRow: some View {
        HStack(spacing: 6) {
            // On a helper: one tap back to the agent that started it.
            if !graph.lead.isCurrent {
                Button { open(graph.lead.id) } label: {
                    HStack(spacing: 3) {
                        Image(systemName: "chevron.left")
                            .font(.system(size: Theme.fixed(12), weight: .semibold))
                            .foregroundStyle(Theme.textSecondary)
                        CrewNodeAvatar(member: graph.lead, size: 22, reduceMotion: true)
                    }
                    .frame(height: 36)
                    .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
                .accessibilityLabel("Back to \(graph.lead.shortLabel)")
                .accessibilityHint("Switch to the session that started this one")
            }
            CrewNodeAvatar(member: graph.currentMember, size: 22, reduceMotion: true)
                .accessibilityLabel("Current session, \(graph.currentMember.shortLabel)")
            HStack(spacing: 8) {
                count(graph.waitingHelperCount, icon: "hand.raised.fill", label: "Needs you", color: Theme.attention)
                count(graph.workingHelperCount, icon: "bolt.fill", label: "Working", color: Theme.textPrimary)
                count(graph.doneHelperCount, icon: "checkmark", label: "Done", color: Theme.textSecondary)
            }
            Spacer(minLength: 2)
            ViewThatFits(in: .horizontal) {
                compactAvatars(limit: 5)
                compactAvatars(limit: 3)
                compactAvatars(limit: 1)
                Color.clear.frame(width: 0, height: 0)
            }
            Button { expanded = true } label: {
                Image(systemName: "arrow.up.left.and.arrow.down.right")
                    .font(.system(size: Theme.fixed(14), weight: .medium))
                    .foregroundStyle(Theme.textSecondary)
                    .frame(width: 32, height: 36)
                    .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .accessibilityLabel("Expand crew")
        }
        .padding(.horizontal, 8)
        .frame(height: 36)
    }

    private func open(_ id: String) {
        if let openInFamily { openInFamily(id) } else { destination = id }
    }

    private func compactAvatars(limit: Int) -> some View {
        HStack(spacing: 0) {
            ForEach(graph.compactHelpers.prefix(limit)) { member in
                Button { open(member.id) } label: {
                    CrewNodeAvatar(member: member, size: 16, reduceMotion: true)
                }
                .buttonStyle(.plain)
                .accessibilityLabel(member.shortLabel)
                .accessibilityHint(member.isWaitingForUser ? "Needs you; switch to session" : "Switch to session")
            }
        }
        .fixedSize()
    }

    private func count(_ number: Int, icon: String, label: String, color: Color) -> some View {
        Label("\(number)", systemImage: icon)
            .font(.caption2.monospacedDigit())
            .foregroundStyle(color)
            .lineLimit(1)
            .minimumScaleFactor(0.7)
            .accessibilityLabel("\(number) helpers: \(label)")
    }

}

/// Both sizes use the same geometry, ink threads, and accessible, real buttons.
/// Only the single clock drives the ink and the node halos.
private struct CrewWeb: View {
    @Environment(\.textSizing) private var textSizing
    let graph: CrewGraph
    var fixturePhase: Double? = nil
    var expanded = false
    var helpers: [CrewMember]? = nil
    var onSelect: ((String) -> Void)? = nil
    var onExpand: (() -> Void)? = nil

    @Environment(\.openInFamily) private var openInFamily
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @State private var inspected: CrewMember?

    var body: some View {
        GeometryReader { geometry in
            let layout = CrewWebLayout(graph: graph, size: geometry.size, expanded: expanded, helpers: helpers)
            Group {
                if let fixturePhase {
                    content(layout, phase: fixturePhase)
                } else if reduceMotion || !layout.nodes.contains(where: {
                    $0.member.isWaitingForUser || $0.member.isWorking || $0.member.traffic != .none
                }) {
                    content(layout, phase: 0.5)
                } else {
                    TimelineView(.animation(minimumInterval: 1.0 / 24.0)) { tick in
                        let phase = (tick.date.timeIntervalSinceReferenceDate / 2.2)
                            .truncatingRemainder(dividingBy: 1)
                        content(layout, phase: phase)
                    }
                }
            }
            .overlay(alignment: .trailing) {
                if let onExpand {
                    Button(action: onExpand) {
                        VStack(spacing: 3) {
                            Image(systemName: "arrow.up.left.and.arrow.down.right")
                                .font(.system(size: Theme.fixed(13), weight: .medium))
                            if graph.hiddenHelperCount > 0 {
                                Text("+\(graph.hiddenHelperCount)")
                                    .font(.caption2.monospacedDigit())
                            }
                        }
                        .foregroundStyle(Theme.textSecondary)
                        .frame(width: 36, height: 44)
                        .contentShape(Rectangle())
                    }
                    .buttonStyle(.plain)
                    .accessibilityLabel(graph.hiddenHelperCount > 0
                        ? "Expand crew, \(graph.hiddenHelperCount) more helpers" : "Expand crew")
                }
            }
        }
        .popover(item: $inspected) { member in
            VStack(alignment: .leading, spacing: 8) {
                Text(member.shortLabel).font(.headline)
                Text(statusDescription(member.session.status))
                    .foregroundStyle(member.isWaitingForUser ? Theme.attention : Theme.textSecondary)
                Text(member.session.activity ?? member.session.title ?? "No task reported")
                    .font(.subheadline)
                    .foregroundStyle(Theme.textPrimary)
            }
            .padding(20)
            .frame(idealWidth: 260)
            .carryingTextSize(textSizing)
            .presentationCompactAdaptation(.popover)
        }
    }

    private func content(_ layout: CrewWebLayout, phase: Double) -> some View {
        ZStack(alignment: .topLeading) {
            CrewWebInk(layout: layout, phase: phase, reduceMotion: reduceMotion)
                .accessibilityHidden(true)
                .allowsHitTesting(false)

            if !expanded, let current = layout.nodes.first(where: { $0.member.isCurrent }) {
                let label = current.member.shortLabel
                let width = min(CGFloat(100), max(44, CGFloat(label.count) * 6 + 12))
                let size = CGSize(width: width, height: 17)
                Text(label)
                    .font(.system(size: Theme.fixed(10), weight: .semibold))
                    .lineLimit(1)
                    .padding(.horizontal, 5)
                    .frame(width: size.width, height: size.height)
                    .foregroundStyle(Theme.textPrimary)
                    .background {
                        Capsule().fill(Theme.canvas)
                        Capsule().fill(Theme.color(for: current.member.session.agent).opacity(0.12))
                        Capsule().strokeBorder(Theme.color(for: current.member.session.agent).opacity(0.45), lineWidth: 0.75)
                    }
                    .position(layout.markerCenter(for: current, size: size))
                    .animation(reduceMotion ? nil : .smooth(duration: 0.3), value: current.id)
                    .accessibilityHidden(true)
                    .allowsHitTesting(false)
            }

            ForEach(layout.nodes) { node in
                nodeButton(node, phase: phase)
                    .position(node.center)
                    .accessibilitySortPriority(node.member.role == .lead ? 3 : node.member.role == .helper ? 2 : 1)

                if expanded || node.member.role == .askedBy {
                    Text(node.member.role == .askedBy
                         ? "Asked by" + (expanded ? " · \(node.member.shortLabel)" : "")
                         : node.member.shortLabel)
                        .font(.system(size: expanded ? 12 : 9, weight: node.member.isCurrent ? .semibold : .regular))
                        .foregroundStyle(node.member.isWaitingForUser ? Theme.attention : Theme.textSecondary)
                        .lineLimit(1)
                        .frame(width: expanded ? 82 : 48)
                        .padding(.vertical, 2)
                        .background(Theme.canvas, in: Capsule())
                        .position(x: node.center.x, y: node.center.y + node.frame.height / 2 + 8)
                        .accessibilityHidden(true)
                        .allowsHitTesting(false)
                }
            }
        }
    }

    @ViewBuilder
    private func nodeButton(_ node: CrewWebLayout.Node, phase: Double) -> some View {
        let member = node.member
        let content = CrewNodeAvatar(member: member, size: node.avatarSize,
                                     phase: phase, reduceMotion: reduceMotion)
            .dynamicTypeSize(.large)
            .background(Theme.canvas, in: RoundedRectangle(cornerRadius: 8))
            .contentShape(Rectangle())
        let label = "\(member.shortLabel), \(statusDescription(member.session.status))"
            + (member.isCurrent ? ", current session" : "")
            + (member.role == .askedBy ? ", asked by" : "")

        Group {
            if member.isCurrent {
                Button {
                    if member.role == .lead, let onExpand { onExpand() }
                    else { inspected = member }
                } label: { content }
                .accessibilityHint(member.role == .lead && onExpand != nil ? "Expand crew" : "Show details")
            } else if let select = onSelect ?? openInFamily {
                Button { select(member.id) } label: { content }
                    .accessibilityHint("Switch to \(member.shortLabel)")
            } else {
                NavigationLink(value: member.id) { content }
                    .accessibilityHint("Switch to \(member.shortLabel)")
            }
        }
        .buttonStyle(.plain)
        .simultaneousGesture(LongPressGesture(minimumDuration: 0.45).onEnded { _ in
            inspected = member
        })
        .accessibilityLabel(label)
        .accessibilityAction(named: Text("Show details")) { inspected = member }
    }

    private func statusDescription(_ status: SessionStatus) -> String {
        switch status {
        case .needsApproval: "Waiting for your approval"
        case .working: "Working"
        case .waiting: "Waiting"
        case .error: "Stopped with an error"
        case .done: "Finished"
        default: "Idle"
        }
    }
}

private struct CrewWebInk: View {
    let layout: CrewWebLayout
    let phase: Double
    let reduceMotion: Bool

    var body: some View {
        Canvas { ctx, _ in
            let c = layout.center
            let rx = layout.radii.width
            let ry = layout.radii.height
            // Three subtly asymmetric loops, like silk caught in an ink sketch.
            for (index, scale) in [0.38, 0.68, 1.0].enumerated() {
                var ring = Path()
                for i in 0...96 {
                    let angle = Double(i) * 2 * .pi / 96
                    let irregularity = 1 + 0.026 * sin(5 * angle + Double(index)) + 0.02 * cos(3 * angle)
                    let p = CGPoint(x: c.x + rx * scale * irregularity * cos(angle),
                                    y: c.y + ry * scale * irregularity * sin(angle))
                    if i == 0 { ring.move(to: p) } else { ring.addLine(to: p) }
                }
                ring.closeSubpath()
                ctx.stroke(ring, with: .color(Theme.textSecondary.opacity(0.20)),
                           style: StrokeStyle(lineWidth: 0.65, lineCap: .round, lineJoin: .round))
            }
            for node in layout.nodes where node.member.role != .lead {
                let m = node.member
                let end = node.center
                let start = m.role == .askedBy ? CGPoint(x: c.x - rx, y: c.y) : c
                let dx = end.x - start.x, dy = end.y - start.y
                let length = max(1, hypot(dx, dy))
                let wobble = m.isWorking && !reduceMotion ? 2.2 * sin(phase * 4 * .pi) : 0.5
                func point(_ t: CGFloat) -> CGPoint {
                    let bend = wobble * sin(t * .pi)
                    return CGPoint(x: start.x + dx * t - dy / length * bend,
                                   y: start.y + dy * t + dx / length * bend)
                }
                var thread = Path()
                thread.move(to: start)
                for i in 1...16 { thread.addLine(to: point(CGFloat(i) / 16)) }
                let color = m.isWaitingForUser ? Theme.attention : Theme.color(for: m.session.agent)
                let opacity: Double = m.isDone ? 0.18 : m.isWaitingForUser ? 0.85 : 0.48
                ctx.stroke(thread, with: .color((m.isWaitingForUser ? color : Theme.textSecondary).opacity(opacity)),
                           style: StrokeStyle(lineWidth: m.isWaitingForUser ? 1.3 : 0.85, lineCap: .round,
                                              dash: m.role == .askedBy ? [4, 3] : []))
                if m.traffic != .none {
                    // Asked-by traffic is measured from the external asker, so reverse it.
                    let outward = (m.traffic == .outbound) != (m.role == .askedBy)
                    let progress = reduceMotion ? 0.5 : (outward ? phase : 1 - phase)
                    let p = point(0.14 + 0.72 * progress)
                    ctx.fill(Path(ellipseIn: CGRect(x: p.x - 3.5, y: p.y - 3.5, width: 7, height: 7)),
                             with: .color(color.opacity(0.2)))
                    ctx.fill(Path(ellipseIn: CGRect(x: p.x - 1.8, y: p.y - 1.8, width: 3.6, height: 3.6)),
                             with: .color(color))
                }
            }
        }
    }
}

private struct ExpandedCrewWeb: View {
    let graph: CrewGraph
    var fixturePhase: Double?
    let onSelect: (String) -> Void
    let onClose: () -> Void
    @State private var page = 0

    private let pageSize = 8
    private var pageCount: Int { max(1, (graph.helpers.count + pageSize - 1) / pageSize) }

    var body: some View {
        VStack(spacing: 12) {
            HStack {
                VStack(alignment: .leading, spacing: 4) {
                    Text("Crew").font(.title2.weight(.semibold))
                    Text("\(graph.helpers.count) helpers · \(graph.lead.shortLabel)")
                        .font(.subheadline).foregroundStyle(Theme.textSecondary)
                }
                Spacer()
                Button("Close", action: onClose)
                    .keyboardShortcut(.cancelAction)
            }
            .padding()
            CrewWeb(graph: graph, fixturePhase: fixturePhase, expanded: true,
                    helpers: Array(graph.helpers.dropFirst(page * pageSize).prefix(pageSize)),
                    onSelect: onSelect)
                .frame(maxWidth: 900, maxHeight: 560)
            if pageCount > 1 {
                HStack(spacing: 20) {
                    Button("Previous", systemImage: "chevron.left") { page -= 1 }
                        .disabled(page == 0)
                    Text("\(page + 1) / \(pageCount)").monospacedDigit()
                    Button("Next", systemImage: "chevron.right") { page += 1 }
                        .disabled(page + 1 == pageCount)
                }
                .font(.subheadline)
            }
            Text("Tap an agent to switch · Hold for details")
                .font(.footnote).foregroundStyle(Theme.textSecondary)
                .padding(.bottom, 16)
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .background(Theme.canvas)
        .onAppear {
            if let index = graph.helpers.firstIndex(where: \.isCurrent) { page = index / pageSize }
        }
    }
}

// MARK: - 2. Fleet View (Mac & iPad)

struct FleetView: View {
    @Environment(Machines.self) private var machines
    @Environment(\.dismiss) private var dismiss
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @Environment(\.dynamicTypeSize) private var dynamicTypeSize

    let onOpenSession: (String) -> Void
    /// Optional fixture machines and fixed animation phase for deterministic snapshots.
    var fixtureMachines: [FleetMachine]? = nil
    var fixturePhase: Double? = nil

    private var fleet: [FleetMachine] {
        fixtureMachines ?? FleetModel.build(connections: machines.all)
    }

    private var totalWaiting: Int { fleet.reduce(0) { $0 + $1.waitingCount } }
    private var totalWorking: Int { fleet.reduce(0) { $0 + $1.workingCount } }
    private var totalAgents: Int { fleet.reduce(0) { $0 + $1.totalAgentCount } }

    var body: some View {
        NavigationStack {
            Group {
                if fleet.allSatisfy({ $0.families.isEmpty }) {
                    ContentUnavailableView(
                        "No active agents",
                        systemImage: "point.3.connected.trianglepath.dotted",
                        description: Text("Shared sessions and their helpers appear here as a live crew graph.")
                    )
                    .frame(maxWidth: .infinity, maxHeight: .infinity)
                    .background(Theme.canvas)
                } else if let fixturePhase {
                    fleetScroll(phase: fixturePhase)
                } else if reduceMotion {
                    fleetScroll(phase: 0.5)
                } else {
                    TimelineView(.animation(minimumInterval: 1.0 / 30.0)) { timeline in
                        let t = timeline.date.timeIntervalSinceReferenceDate
                        let phase = (t / 2.2).truncatingRemainder(dividingBy: 1.0)
                        fleetScroll(phase: phase)
                    }
                }
            }
            .background(Theme.canvas)
            .navigationTitle("Fleet")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button("Close") { dismiss() }
                        .keyboardShortcut(.cancelAction)
                }
            }
        }
    }

    private func fleetScroll(phase: Double) -> some View {
        ScrollView {
            VStack(alignment: .leading, spacing: Theme.Spacing.lg) {
                summaryStrip

                ForEach(fleet) { machine in
                    machineSection(machine, phase: phase)
                }
            }
            .padding(Theme.Spacing.lg)
            .frame(maxWidth: 960, alignment: .leading)
            .frame(maxWidth: .infinity)
        }
    }

    private var summaryStrip: some View {
        HStack(spacing: Theme.Spacing.sm) {
            if totalWaiting > 0 {
                fleetPill(
                    "\(totalWaiting) waiting for you",
                    symbol: "hand.raised.fill",
                    tint: Theme.attention
                )
            }
            if totalWorking > 0 {
                fleetPill(
                    "\(totalWorking) working",
                    symbol: "circle.fill",
                    tint: Theme.live
                )
            }
            fleetPill(
                "\(totalAgents) \(totalAgents == 1 ? "agent" : "agents")",
                symbol: "person.2",
                tint: Theme.textSecondary
            )
            Spacer()
        }
    }

    private func fleetPill(_ text: String, symbol: String, tint: Color) -> some View {
        HStack(spacing: 5) {
            Image(systemName: symbol)
                .font(.caption2)
                .foregroundStyle(tint)
            Text(text)
                .font(.caption.weight(.semibold))
                .foregroundStyle(tint == Theme.textSecondary ? Theme.textSecondary : tint)
                .lineLimit(1)
        }
        .padding(.horizontal, 10)
        .padding(.vertical, 5)
        .background(tint.opacity(0.12), in: Capsule())
    }

    private func machineSection(_ machine: FleetMachine, phase: Double) -> some View {
        VStack(alignment: .leading, spacing: Theme.Spacing.md) {
            // Machine header
            HStack(spacing: Theme.Spacing.sm) {
                Image(systemName: "desktopcomputer")
                    .font(.subheadline.weight(.semibold))
                    .foregroundStyle(Theme.textSecondary)
                Text(machine.host)
                    .font(.headline.weight(.semibold))
                    .foregroundStyle(Theme.textPrimary)
                Circle()
                    .fill(machine.isConnected ? Theme.live : Theme.textSecondary.opacity(0.4))
                    .frame(width: 7, height: 7)
                Spacer()
                if machine.waitingCount > 0 {
                    Text("\(machine.waitingCount) waiting")
                        .font(.caption.weight(.semibold))
                        .foregroundStyle(Theme.attention)
                }
            }

            if machine.families.isEmpty {
                Text("No shared sessions on \(machine.host).")
                    .font(.footnote)
                    .foregroundStyle(Theme.textSecondary)
                    .padding(Theme.Spacing.md)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .styrmanCard()
            } else {
                let columns = dynamicTypeSize.isAccessibilitySize
                    ? [GridItem(.flexible(), alignment: .top)]
                    : [GridItem(.adaptive(minimum: 320), spacing: Theme.Spacing.md, alignment: .top)]

                LazyVGrid(columns: columns, alignment: .leading, spacing: Theme.Spacing.md) {
                    ForEach(machine.families) { family in
                        FleetFamilyCard(
                            family: family,
                            phase: phase,
                            reduceMotion: reduceMotion,
                            onOpen: { id in
                                dismiss()
                                onOpenSession(id)
                            }
                        )
                    }
                }
            }
        }
    }
}

private struct FleetFamilyCard: View {
    let family: FleetFamily
    let phase: Double
    let reduceMotion: Bool
    let onOpen: (String) -> Void

    var body: some View {
        VStack(alignment: .leading, spacing: Theme.Spacing.md) {
            // Lead row (tappable)
            Button { onOpen(family.lead.id) } label: {
                HStack(spacing: Theme.Spacing.md) {
                    CrewNodeAvatar(
                        member: family.lead,
                        size: 36,
                        phase: phase,
                        reduceMotion: reduceMotion
                    )
                    VStack(alignment: .leading, spacing: 2) {
                        HStack(spacing: 6) {
                            Text(family.lead.session.repoName)
                                .font(.subheadline.weight(.semibold))
                                .foregroundStyle(Theme.textPrimary)
                                .lineLimit(1)
                            if let name = family.lead.session.name, !name.isEmpty,
                               name.caseInsensitiveCompare(family.lead.session.repoName) != .orderedSame {
                                Text("· \(name)")
                                    .font(.caption)
                                    .foregroundStyle(Theme.textSecondary)
                                    .lineLimit(1)
                            }
                        }
                        Text(activityLine(family.lead.session))
                            .font(.caption)
                            .foregroundStyle(family.lead.isWaitingForUser ? Theme.attention : Theme.textSecondary)
                            .lineLimit(1)
                    }
                    Spacer(minLength: 4)
                    SessionStatusPill(status: family.lead.session.status, agent: family.lead.session.agent)
                }
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain)

            // Cross-project `askedBy` link on a dashed line, if present.
            if let askedBy = family.askedBy {
                helperGraphRow(askedBy, edgeKind: .askedBy, labelPrefix: "Asked by ")
            }

            // Helpers connected by thin lines with animated travelling dots.
            if !family.helpers.isEmpty {
                VStack(alignment: .leading, spacing: Theme.Spacing.sm) {
                    ForEach(family.helpers) { helper in
                        helperGraphRow(helper, edgeKind: .helper, labelPrefix: "")
                    }
                }
                .padding(.leading, 18)
            }
        }
        .padding(Theme.Spacing.md)
        .frame(maxWidth: .infinity, alignment: .leading)
        .styrmanCard(accentBar: family.hasWaitingForUser ? Theme.attention : nil)
        .opacity(family.isAllDone ? 0.62 : 1.0)
    }

    private func helperGraphRow(_ member: CrewMember, edgeKind: CrewEdgeKind, labelPrefix: String) -> some View {
        Button { onOpen(member.id) } label: {
            HStack(spacing: Theme.Spacing.sm) {
                CrewEdgeLine(
                    kind: edgeKind,
                    traffic: member.traffic,
                    color: member.isWaitingForUser ? Theme.attention : Theme.color(for: member.session.agent),
                    phase: phase,
                    leadOnRight: false,
                    reduceMotion: reduceMotion
                )
                .frame(width: 44)

                CrewNodeAvatar(
                    member: member,
                    size: 28,
                    phase: phase,
                    reduceMotion: reduceMotion
                )

                VStack(alignment: .leading, spacing: 1) {
                    Text("\(labelPrefix)\(member.shortLabel)")
                        .font(.caption.weight(.semibold))
                        .foregroundStyle(member.isWaitingForUser ? Theme.attention : Theme.textPrimary)
                        .lineLimit(1)
                    Text(activityLine(member.session))
                        .font(.caption2)
                        .foregroundStyle(Theme.textSecondary)
                        .lineLimit(1)
                }

                Spacer(minLength: 4)

                if member.isWaitingForUser {
                    Text("Approve")
                        .font(.caption2.weight(.semibold))
                        .foregroundStyle(Theme.attention)
                        .padding(.horizontal, 7)
                        .padding(.vertical, 3)
                        .background(Theme.attention.opacity(0.14), in: Capsule())
                } else if member.traffic != .none {
                    Image(systemName: member.traffic == .outbound ? "arrow.right" : "arrow.left")
                        .font(.caption2.weight(.semibold))
                        .foregroundStyle(Theme.color(for: member.session.agent))
                }
            }
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
    }

    private func activityLine(_ s: SessionSummary) -> String {
        if s.status == .needsApproval {
            return s.activity ?? "Waiting for your approval"
        }
        if let act = s.activity, !act.isEmpty { return act }
        switch s.status {
        case .working: return "\(s.agent.displayName) working"
        case .waiting: return "\(s.agent.displayName) waiting"
        case .error: return "Stopped with an error"
        case .done: return "Finished"
        case .needsApproval: return "Waiting for approval"
        default: return s.agent.displayName
        }
    }
}
