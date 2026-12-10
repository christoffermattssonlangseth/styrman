// Crew view (idea 10):
// 1. CrewStripView: compact ~64 pt strip at the top of a session with helpers
//    or an `askedBy` peer — lead in the middle, helpers around it, thin lines
//    with travelling dots for `styr ask` & replies, slow pulse while working,
//    amber glow when waiting for you, dashed line for cross-project `askedBy`.
// 2. FleetView: calm live graph on Mac & iPad showing every machine, its
//    sessions, and their helpers, with waiting-for-you sorted first and
//    finished work settled and faded.

import SwiftUI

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
                .font(.system(size: 9, weight: .bold))
                .foregroundStyle(Theme.onSolid)
                .padding(3)
                .background(Theme.attention, in: Circle())
        } else if member.session.status == .error {
            Image(systemName: "exclamationmark")
                .font(.system(size: 8, weight: .bold))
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

// MARK: - 1. Compact Crew Strip (Top of Session)

struct CrewStripView: View {
    let graph: CrewGraph
    /// Optional fixed phase (0...1) for deterministic snapshot rendering.
    var fixturePhase: Double? = nil

    @Environment(\.openInFamily) private var openInFamily
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @Environment(\.dynamicTypeSize) private var dynamicTypeSize
    /// The "you are here" pill glides from one agent to the next when you switch.
    @Namespace private var here

    var body: some View {
        VStack(spacing: 0) {
            if let fixturePhase {
                stripContent(phase: fixturePhase)
            } else if reduceMotion {
                stripContent(phase: 0.5)
            } else {
                TimelineView(.animation(minimumInterval: 1.0 / 30.0)) { timeline in
                    let t = timeline.date.timeIntervalSinceReferenceDate
                    let phase = (t / 2.2).truncatingRemainder(dividingBy: 1.0)
                    stripContent(phase: phase)
                }
            }
            Divider().overlay(Theme.hairline)
        }
        // Never wider than the screen: a wide row pushed the whole conversation
        // sideways (cut off at the left edge).
        .frame(maxWidth: .infinity)
        .clipped()
        .background(Theme.canvas)
    }

    private func stripContent(phase: Double) -> some View {
        let edgeWidth: CGFloat = dynamicTypeSize.isAccessibilitySize ? 16 : 18

        // A fixed row (not a scroller), so long names shorten and every agent stays in view.
        return Group {
            HStack(spacing: 0) {
                // Cross-project "Asked by" peer hanging off a dashed line on the left.
                if let askedBy = graph.askedBy {
                    nodeButton(askedBy, subtitle: askedBy.session.repoName, phase: phase)
                    CrewEdgeLine(
                        kind: .askedBy,
                        traffic: askedBy.traffic,
                        color: Theme.color(for: askedBy.session.agent),
                        phase: phase,
                        leadOnRight: true,
                        reduceMotion: reduceMotion
                    )
                    .frame(width: edgeWidth)
                }

                // Helpers on the left of the centred lead.
                ForEach(graph.leftHelpers) { helper in
                    nodeButton(helper, subtitle: helper.shortLabel, phase: phase)
                    CrewEdgeLine(
                        kind: .helper,
                        traffic: helper.traffic,
                        color: helper.isWaitingForUser ? Theme.attention : Theme.color(for: helper.session.agent),
                        phase: phase,
                        leadOnRight: true,
                        reduceMotion: reduceMotion
                    )
                    .frame(width: edgeWidth)
                }

                // Lead avatar in the middle.
                nodeButton(graph.lead, subtitle: graph.lead.shortLabel, isLead: true, phase: phase)

                // Helpers on the right of the centred lead.
                ForEach(graph.rightHelpers) { helper in
                    CrewEdgeLine(
                        kind: .helper,
                        traffic: helper.traffic,
                        color: helper.isWaitingForUser ? Theme.attention : Theme.color(for: helper.session.agent),
                        phase: phase,
                        leadOnRight: false,
                        reduceMotion: reduceMotion
                    )
                    .frame(width: edgeWidth)
                    nodeButton(helper, subtitle: helper.shortLabel, phase: phase)
                }

                // More helpers than fit: a count, never a wider strip.
                if graph.hiddenHelperCount > 0 {
                    Text("+\(graph.hiddenHelperCount)")
                        .font(.caption2.weight(.semibold).monospacedDigit())
                        .foregroundStyle(Theme.textSecondary)
                        .padding(.leading, 6)
                        .fixedSize()
                        .accessibilityLabel("\(graph.hiddenHelperCount) more helpers")
                }
            }
            .padding(.horizontal, Theme.Spacing.lg)
            .frame(minHeight: dynamicTypeSize.isAccessibilitySize ? 30 : 24)
            .frame(maxWidth: .infinity, alignment: .center)
        }
        .frame(maxWidth: .infinity, alignment: .center)
        .clipped()
    }

    @ViewBuilder
    private func nodeButton(_ member: CrewMember, subtitle: String, isLead: Bool = false, phase: Double) -> some View {
        // The one you're in is plain to see: its name beside it, on a pill in its
        // agent's colour. The others are icons, a little faded (one waiting for
        // you keeps its full amber).
        let color = Theme.color(for: member.session.agent)
        let content = HStack(spacing: 4) {
            CrewNodeAvatar(
                member: member,
                size: isLead ? 18 : 15,
                phase: phase,
                reduceMotion: reduceMotion
            )
            if member.isCurrent {
                // Short, so the pill hugs it: a long session name is cut.
                Text(subtitle.count > 16 ? subtitle.prefix(15) + "…" : subtitle)
                    .font(.caption2.weight(.semibold))
                    .foregroundStyle(Theme.textPrimary)
                    .lineLimit(1)
                    .fixedSize()
            }
        }
        .padding(.vertical, member.isCurrent ? 1 : 2)
        .padding(.leading, member.isCurrent ? 3 : 4)
        .padding(.trailing, member.isCurrent ? 7 : 4)
        .background {
            if member.isCurrent {
                Capsule().fill(color.opacity(0.12))
                    .overlay(Capsule().strokeBorder(color.opacity(0.4), lineWidth: 0.75))
                    .matchedGeometryEffect(id: "here", in: here)
            }
        }
        .opacity(member.isCurrent || member.isWaitingForUser ? 1 : 0.55)
        .contentShape(Rectangle())

        if member.isCurrent {
            content
                .accessibilityElement(children: .combine)
                .accessibilityLabel("\(subtitle), current session, \(statusDescription(member.session.status))")
        } else if let openInFamily {
            Button { openInFamily(member.id) } label: { content }
                .buttonStyle(.plain)
                .accessibilityLabel("Open \(subtitle), \(statusDescription(member.session.status))")
        } else {
            NavigationLink(value: member.id) { content }
                .buttonStyle(.plain)
                .accessibilityLabel("Open \(subtitle), \(statusDescription(member.session.status))")
        }
    }

    private func statusDescription(_ status: SessionStatus) -> String {
        switch status {
        case .needsApproval: "waiting for approval"
        case .working: "working"
        case .waiting: "waiting"
        case .error: "stopped with an error"
        case .done: "finished"
        default: "idle"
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
