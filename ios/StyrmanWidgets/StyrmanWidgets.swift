// The Live Activity (Lock Screen + Dynamic Island) and the "Agents" widget.

import ActivityKit
import SwiftUI
import WidgetKit

@main
struct StyrmanWidgets: WidgetBundle {
    var body: some Widget {
        AgentsWidget()
        StyrmanLiveActivity()
    }
}

// MARK: - Pieces

/// The app's amber: bright on dark, deeper on light.
private let amber = Color(UIColor { $0.userInterfaceStyle == .dark ? UIColor(red: 1, green: 0.81, blue: 0.51, alpha: 1)
                                                                 : UIColor(red: 0.66, green: 0.39, blue: 0, alpha: 1) })

/// A solid circle in the agent's colour with its glyph in white.
private struct AgentDot: View {
    let agent: String
    var size: CGFloat = 20
    var fullColor = true
    var body: some View {
        Image(systemName: AgentStyle.symbol(agent))
            .font(.system(size: size * 0.48, weight: .bold))
            .foregroundStyle(fullColor ? Color.white : Color.primary)
            .frame(width: size, height: size)
            .background(fullColor ? AgentStyle.color(agent) : Color.clear, in: Circle())
    }
}

/// "Approve", "Your turn", "Working": what each row wants, in a word.
private func shortStatus(_ status: String) -> String {
    switch status {
    case "needs_approval": "Approve"
    case "waiting": "Your turn"
    case "error": "Error"
    default: "Working"
    }
}

/// One session: agent · folder, what it wants and for how long, and what it's about.
private struct RowView: View {
    let row: LiveRow
    var showLine = true
    /// False in tinted/clear home-screen styles: no agent colours, the system tints.
    var fullColor = true

    var body: some View {
        let needs = AgentStyle.needsYou(row.status)
        HStack(alignment: .top, spacing: 10) {
            AgentDot(agent: row.agent, size: 24, fullColor: fullColor)
            VStack(alignment: .leading, spacing: 1) {
                HStack(alignment: .firstTextBaseline, spacing: 4) {
                    // The folder names it, as in the app; the dot says which agent.
                    Text(row.repo).fontWeight(.semibold).lineLimit(1)
                        .accessibilityLabel("\(row.agent), \(row.repo)")
                    Spacer(minLength: 6)
                    Text(shortStatus(row.status)).fontWeight(.semibold)
                        .foregroundStyle(needs && fullColor ? amber : Color.secondary)
                        .widgetAccentable(needs)
                        .lineLimit(1).fixedSize()
                    // Counts up on the Lock Screen by itself, for the first hour.
                    if needs, let since = row.since, Date.now.timeIntervalSince(since) < 3600 {
                        Text(since, style: .timer)
                            .monospacedDigit()
                            .foregroundStyle(.secondary)
                            .lineLimit(1)
                            .frame(width: 44, alignment: .trailing)
                    }
                }
                .font(.footnote)
                if showLine, let line = row.line {
                    Text(line)
                        .font(row.status == "needs_approval" ? .system(.caption, design: .monospaced) : .caption)
                        .foregroundStyle(.secondary)
                        .lineLimit(1)
                }
            }
        }
    }
}

/// Rows open their session when tapped.
private struct Rows: View {
    let rows: [LiveRow]
    var body: some View {
        ForEach(Array(rows.enumerated()), id: \.offset) { i, row in
            if let url = row.url {
                Link(destination: url) { RowView(row: row, showLine: i < 2 || rows.count < 3) }
            } else {
                RowView(row: row)
            }
        }
    }
}

private func summary(_ s: LiveState) -> String {
    switch (s.needs, s.working) {
    case (0, 0): "All quiet"
    case (0, let w): w == 1 ? "1 agent working" : "\(w) agents working"
    case (let n, 0): n == 1 ? "1 needs you" : "\(n) need you"
    case (let n, let w): "\(n) need\(n == 1 ? "s" : "") you · \(w) working"
    }
}

// MARK: - Live Activity

struct StyrmanLiveActivity: Widget {
    var body: some WidgetConfiguration {
        ActivityConfiguration(for: StyrmanActivityAttributes.self) { context in
            let s = context.state
            VStack(alignment: .leading, spacing: 8) {
                HStack(spacing: 6) {
                    Image("Wheel").resizable().frame(width: 16, height: 16)
                    Text("Styrman").font(.footnote.weight(.semibold))
                    Spacer()
                    Text(summary(s)).font(.footnote.weight(.semibold))
                        .foregroundStyle(s.needs > 0 ? amber : Color.secondary)
                }
                Rows(rows: s.rows)
            }
            .padding(.horizontal, 16).padding(.vertical, 14)
            // See-through, like the other activities on the Lock Screen.
            .activityBackgroundTint(Color.black.opacity(0.3))
            .activitySystemActionForegroundColor(.white)
        } dynamicIsland: { context in
            let s = context.state
            return DynamicIsland {
                DynamicIslandExpandedRegion(.leading) {
                    HStack(spacing: 6) {
                        Image("Wheel").resizable().frame(width: 20, height: 20)
                        Text("Styrman").font(.caption.weight(.semibold))
                    }
                }
                DynamicIslandExpandedRegion(.trailing) {
                    Text(summary(s)).font(.caption.weight(.medium))
                        .foregroundStyle(s.needs > 0 ? amber : Color.secondary)
                }
                DynamicIslandExpandedRegion(.bottom) {
                    VStack(spacing: 8) {
                        Rows(rows: s.rows)
                    }
                    .padding(.top, 4)
                }
            } compactLeading: {
                if let r = s.rows.first {
                    AgentDot(agent: r.agent, size: 20)
                } else {
                    Image("Wheel").resizable().frame(width: 18, height: 18)
                }
            } compactTrailing: {
                if s.needs > 0 {
                    Text("\(s.needs)").font(.caption.weight(.bold)).foregroundStyle(amber)
                } else {
                    Image(systemName: "circle.fill").font(.system(size: 7)).foregroundStyle(.red)
                        .symbolEffect(.pulse, options: .repeating)
                }
            } minimal: {
                if s.needs > 0 {
                    Text("\(s.needs)").font(.caption.weight(.bold)).foregroundStyle(amber)
                } else {
                    Image("Wheel").resizable().frame(width: 16, height: 16)
                }
            }
            .keylineTint(s.needs > 0 ? amber : .red)
        }
    }
}

// MARK: - Home and Lock Screen widget

struct AgentsEntry: TimelineEntry {
    let date: Date
    let snapshot: WidgetSnapshot?
}

struct AgentsProvider: TimelineProvider {
    static let sample = WidgetSnapshot(
        state: LiveState(working: 1, needs: 1, rows: [
            LiveRow(agent: "Claude", repo: "harbor", status: "needs_approval"),
            LiveRow(agent: "agy", repo: "beacon", status: "working"),
        ]),
        updated: .now, host: "Mac")

    func placeholder(in context: Context) -> AgentsEntry { AgentsEntry(date: .now, snapshot: Self.sample) }

    func getSnapshot(in context: Context, completion: @escaping (AgentsEntry) -> Void) {
        completion(AgentsEntry(date: .now, snapshot: context.isPreview ? Self.sample : WidgetSnapshot.load()))
    }

    func getTimeline(in context: Context, completion: @escaping (Timeline<AgentsEntry>) -> Void) {
        let now = Date.now
        let snapshot = WidgetSnapshot.load()
        var entries = [AgentsEntry(date: now, snapshot: snapshot)]
        if let snapshot, snapshot.staleAt > now {
            entries.append(AgentsEntry(date: snapshot.staleAt, snapshot: snapshot))
        }
        completion(Timeline(entries: entries, policy: .never))
    }
}

struct AgentsWidgetView: View {
    @Environment(\.widgetFamily) private var family
    @Environment(\.widgetRenderingMode) private var renderingMode
    let entry: AgentsEntry

    var body: some View {
        let s = entry.snapshot?.state ?? .idle
        let stale = entry.snapshot.map { entry.date >= $0.staleAt } ?? true
        // Every family needs it: without it the Lock Screen shows "Please adopt
        // containerBackground API" instead of the widget.
        content(s, stale: stale).containerBackground(.background, for: .widget)
    }

    @ViewBuilder
    private func content(_ s: LiveState, stale: Bool) -> some View {
        switch family {
        case .accessoryRectangular:
            VStack(alignment: .leading, spacing: 2) {
                Text("Styrman").font(.caption2.weight(.semibold))
                Text(stale ? "Open to refresh" : summary(s)).font(.headline).widgetAccentable(!stale)
                if !stale, let r = s.rows.first { Text("\(r.agent) · \(r.repo)").font(.caption2).lineLimit(1) }
            }
        case .accessoryCircular:
            ZStack {
                AccessoryWidgetBackground()
                VStack(spacing: 0) {
                    if stale {
                        Image(systemName: "clock").accessibilityLabel("Status out of date")
                    } else {
                        Text("\(s.needs)").font(.title3.weight(.bold))
                        Text("need you").font(.system(size: 8))
                    }
                }
            }
        default:
            let fullColor = renderingMode == .fullColor
            VStack(alignment: .leading, spacing: 8) {
                HStack(spacing: 6) {
                    Image("Wheel").resizable()
                        .widgetAccentedRenderingMode(.accentedDesaturated)
                        .frame(width: 18, height: 18)
                    Text("Styrman").font(.caption.weight(.semibold))
                    Spacer()
                }
                Text(stale ? (entry.snapshot == nil ? "Open Styrman to refresh" : "Status out of date") : summary(s))
                    .font(.headline)
                    .foregroundStyle(!stale && s.needs > 0 && fullColor ? amber : Color.primary)
                    .widgetAccentable(!stale && s.needs > 0)
                ForEach((stale ? [] : s.rows).prefix(family == .systemSmall ? 2 : 3), id: \.self) { r in
                    if family == .systemSmall {
                        HStack(spacing: 6) {
                            AgentDot(agent: r.agent, size: 18, fullColor: fullColor)
                            Text(r.repo).font(.caption.weight(.medium)).lineLimit(1)
                        }
                    } else {
                        RowView(row: r, showLine: false, fullColor: fullColor)
                    }
                }
                Spacer(minLength: 0)
                if let u = entry.snapshot?.updated {
                    Text("Updated \(u, style: .relative) ago").font(.caption2).foregroundStyle(.tertiary)
                }
            }
        }
    }
}

struct AgentsWidget: Widget {
    var body: some WidgetConfiguration {
        StaticConfiguration(kind: "Agents", provider: AgentsProvider()) { entry in
            AgentsWidgetView(entry: entry)
        }
        .configurationDisplayName("Agents")
        .description("Which agents are working and which need you.")
        .supportedFamilies([.systemSmall, .systemMedium, .accessoryRectangular, .accessoryCircular])
    }
}
