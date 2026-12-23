import SwiftUI

struct UsageView: View {
    @Environment(DaemonConnection.self) private var connection
    @Environment(\.dismiss) private var dismiss

    var body: some View {
        NavigationStack {
            TimelineView(.periodic(from: .now, by: 30)) { context in
                ScrollView {
                    VStack(spacing: Theme.Spacing.md) {
                        if !connection.usageStarts.isEmpty {
                            VStack(alignment: .leading, spacing: 12) {
                                Text("Queued starts and decisions").font(.headline)
                                ForEach(connection.usageStarts) { start in
                                    UsageStartRow(start: start) { connection.decideUsageStart(start.id, choice: $0) }
                                }
                            }
                            .padding(Theme.Spacing.lg)
                            .styrmanCard()
                        }
                        if connection.state != .connected {
                            ContentUnavailableView(
                                "Disconnected from Mac",
                                systemImage: "wifi.slash",
                                description: Text("Reconnect to view usage headroom.")
                            )
                            .padding(.top, 40)
                        } else if let budget = connection.budget {
                            BudgetCard(budget: budget, now: context.date)
                            if let pace = budget.pace {
                                PaceCard(pace: pace, now: context.date)
                            }
                            if let providers = connection.usage, !providers.isEmpty {
                                HeadroomCard(providers: providers, now: context.date)
                                ForEach(providers) { ProviderCard(provider: $0, now: context.date) }
                            }
                            Text("From Karv, Codex's logs and the limit messages agents show, on your Mac.")
                                .font(.caption).foregroundStyle(.tertiary)
                        } else if let providers = connection.usage, !providers.isEmpty {
                            HeadroomCard(providers: providers, now: context.date)
                            ForEach(providers) { ProviderCard(provider: $0, now: context.date) }
                            Text("From Karv on your Mac.")
                                .font(.caption).foregroundStyle(.tertiary)
                        } else if !connection.usageSupported {
                            ContentUnavailableView(
                                "Usage unavailable",
                                systemImage: "chart.bar",
                                description: Text("Update Styrman on your Mac to view usage.")
                            )
                            .padding(.top, 40)
                        } else if connection.usage == nil {
                            ProgressView("Loading usage…")
                                .foregroundStyle(Theme.textSecondary)
                                .padding(.top, 60)
                        } else {
                            ContentUnavailableView(
                                "No usage available",
                                systemImage: "chart.bar",
                                description: Text("Open Karv on your Mac and sync it.")
                            )
                            .padding(.top, 40)
                        }
                    }
                    .padding(Theme.Spacing.lg)
                    .frame(maxWidth: 720)
                    .frame(maxWidth: .infinity)
                }
                .background(Theme.canvas)
                .refreshable { connection.refreshUsage() }
            }
            .navigationTitle("Usage")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .confirmationAction) {
                    Button("Done") { dismiss() }
                        .keyboardShortcut(.cancelAction)
                }
            }
        }
        .task(id: connection.state) {
            guard connection.state == .connected else { return }
            while !Task.isCancelled {
                connection.refreshUsage()
                do { try await Task.sleep(for: .seconds(60)) } catch { return }
            }
        }
    }
}

extension UsageProvider {
    /// The agent whose colour it wears.
    var agent: AgentKind {
        switch id {
        case "claude": .claude
        case "codex": .codex
        default: .antigravity
        }
    }

    /// Room left in its first (shortest) window, as Karv's headroom counts it.
    var headroom: Double { max(0, 1 - (windows.first?.usedFraction ?? 0)) }
}

/// "Overall headroom": the average room left across the agents, the soonest reset,
/// and a bar for each.
struct HeadroomCard: View {
    let providers: [UsageProvider]
    let now: Date
    @Environment(\.dynamicTypeSize) private var dynamicTypeSize

    var body: some View {
        let overall = providers.map(\.headroom).reduce(0, +) / Double(max(providers.count, 1))
        let next = providers.compactMap { p in p.windows.first.map { (p, $0.resetsAt) } }
            .filter { $0.1 > now }.min { $0.1 < $1.1 }
        let stacked = dynamicTypeSize.isAccessibilitySize
        VStack(alignment: .leading, spacing: 10) {
            let headerLayout = stacked
                ? AnyLayout(VStackLayout(alignment: .leading, spacing: Theme.Spacing.sm))
                : AnyLayout(HStackLayout(alignment: .top))
            headerLayout {
                VStack(alignment: .leading, spacing: 2) {
                    Text("OVERALL HEADROOM").font(.caption.weight(.semibold)).tracking(1.2).foregroundStyle(.secondary)
                    Text(UsageText.percent(overall))
                        .font(.largeTitle.weight(.bold)).monospacedDigit()
                }
                if !stacked { Spacer() }
                if let (p, at) = next {
                    VStack(alignment: stacked ? .leading : .trailing, spacing: 6) {
                        Text("NEXT RESET").font(.caption.weight(.semibold)).tracking(1.2).foregroundStyle(.secondary)
                        HStack(spacing: 6) {
                            Circle().fill(Theme.color(for: p.agent)).frame(width: 7, height: 7)
                            Text("\(p.shortName) · \(UsageText.compact(at.timeIntervalSince(now)))")
                                .font(.caption.monospaced()).lineLimit(1)
                        }
                        .padding(.horizontal, 8).padding(.vertical, 4)
                        .overlay(Capsule().strokeBorder(Theme.hairline))
                    }
                }
            }
            let barsLayout = stacked
                ? AnyLayout(VStackLayout(alignment: .leading, spacing: Theme.Spacing.sm))
                : AnyLayout(HStackLayout(spacing: 14))
            barsLayout {
                ForEach(providers) { p in
                    VStack(alignment: .leading, spacing: 6) {
                        HStack {
                            Text(p.shortName).font(.caption)
                            Spacer(minLength: 2)
                            Text(UsageText.percent(p.headroom))
                                .font(.caption.weight(.semibold)).monospacedDigit()
                        }
                        Bar(fraction: p.headroom, color: Theme.color(for: p.agent))
                    }
                }
            }
        }
        .padding(Theme.Spacing.lg)
        .styrmanCard()
    }
}

extension UsageProvider {
    var shortName: String {
        switch id {
        case "claude": "Claude"
        case "codex": "Codex"
        case "gemini": "Gemini"
        default: id
        }
    }
}

/// One agent: its plan, where the numbers come from, its week as a sparkline, and
/// a tile for each window.
struct ProviderCard: View {
    let provider: UsageProvider
    let now: Date
    @Environment(\.dynamicTypeSize) private var dynamicTypeSize

    var body: some View {
        let c = Theme.color(for: provider.agent)
        let observed = Date(timeIntervalSince1970: Double(provider.observedAtMs) / 1_000)
        let stale = now.timeIntervalSince(observed) > 180
        VStack(alignment: .leading, spacing: 10) {
            HStack(alignment: .center, spacing: Theme.Spacing.md) {
                AgentSquareAvatar(agent: provider.agent, size: 34, radius: 10)
                VStack(alignment: .leading, spacing: 2) {
                    HStack(spacing: Theme.Spacing.sm) {
                        Text(provider.shortName).font(.headline.weight(.semibold)).lineLimit(1).layoutPriority(1)
                        if let plan = provider.planName, !plan.isEmpty {
                            Text(plan.uppercased())
                                .font(.caption2.weight(.semibold).monospaced()).foregroundStyle(Theme.textSecondary)
                                .lineLimit(1)
                                .padding(.horizontal, 7).padding(.vertical, 2)
                                .background(Theme.bubble, in: Capsule())
                        }
                    }
                    Text([provider.statusNote ?? (provider.estimated ? "Estimated from activity" : nil),
                          (stale ? "stale · " : "") + "\(UsageText.compact(now.timeIntervalSince(observed))) ago"]
                            .compactMap { $0 }.joined(separator: " · "))
                        .font(.caption).foregroundStyle(stale ? AnyShapeStyle(Theme.attention) : AnyShapeStyle(Theme.textSecondary))
                        .lineLimit(1)
                }
                Spacer(minLength: 4)
                if let history = provider.history, history.count > 1 {
                    Sparkline(values: history.map(\.usedFraction), color: c)
                        .frame(width: 48, height: 20)
                        .accessibilityHidden(true)
                }
            }
            let columns = dynamicTypeSize.isAccessibilitySize
                ? [GridItem(.flexible())]
                : [GridItem(.flexible(), spacing: Theme.Spacing.sm), GridItem(.flexible())]
            LazyVGrid(columns: columns, spacing: Theme.Spacing.sm) {
                ForEach(Array(provider.windows.enumerated()), id: \.offset) { _, w in
                    WindowTile(window: w, color: c, now: now)
                }
            }
        }
        .padding(Theme.Spacing.lg)
        .styrmanCard()
    }
}

/// A window: room left, how it's pacing, when it resets.
struct WindowTile: View {
    let window: UsageWindow
    let color: Color
    let now: Date

    var body: some View {
        let left = max(0, 1 - window.usedFraction)
        VStack(alignment: .leading, spacing: 5) {
            // The window and when it resets, on one line.
            HStack(spacing: 4) {
                Text(window.title).font(.caption.weight(.medium)).foregroundStyle(.secondary).lineLimit(1)
                Spacer(minLength: 2)
                if !window.rolling, window.resetsAt > now {
                    Label(UsageText.compact(window.resetsAt.timeIntervalSince(now)), systemImage: "clock")
                        .labelStyle(.titleAndIcon).font(.caption2.monospaced()).foregroundStyle(.tertiary)
                        .lineLimit(1).fixedSize()
                        .accessibilityLabel("Resets in \(UsageText.compact(window.resetsAt.timeIntervalSince(now)))")
                }
            }
            HStack(alignment: .firstTextBaseline, spacing: 3) {
                Text(UsageText.percent(left))
                    .font(.system(.title2, design: .rounded).weight(.bold)).monospacedDigit()
                    .foregroundStyle(left < 0.1 ? AnyShapeStyle(.orange) : AnyShapeStyle(.primary))
                Text("left").font(.caption2).foregroundStyle(.secondary)
            }
            Bar(fraction: left, color: color)
            let pace = UsageText.pace(window, now: now)
            if !pace.text.isEmpty {
                Label {
                    Text(pace.text).fixedSize(horizontal: false, vertical: true)
                } icon: {
                    Image(systemName: pace.symbol)
                }
                .font(.caption2.monospaced())
                .foregroundStyle(pace.tone == .good ? AnyShapeStyle(Color.green)
                                 : pace.tone == .bad ? AnyShapeStyle(Color.red) : AnyShapeStyle(.secondary))
            }
            if let detail = window.detailText, window.rolling {
                Text(detail).font(.caption2).foregroundStyle(.tertiary).lineLimit(1)
            }
        }
        .padding(10)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(Theme.bubble, in: RoundedRectangle(cornerRadius: Theme.Radius.control, style: .continuous))
        .accessibilityElement(children: .combine)
    }
}

/// A thin rounded progress bar.
struct Bar: View {
    let fraction: Double
    let color: Color
    var body: some View {
        GeometryReader { g in
            ZStack(alignment: .leading) {
                Capsule().fill(Color.primary.opacity(0.08))
                Capsule().fill(color).frame(width: max(6, g.size.width * min(max(fraction, 0), 1)))
            }
        }
        .frame(height: 6)
    }
}

/// The week's activity as a line.
struct Sparkline: View {
    let values: [Double]
    let color: Color
    var body: some View {
        GeometryReader { g in
            let top = max(values.max() ?? 1, 0.0001)
            Path { p in
                for (i, v) in values.enumerated() {
                    let x = g.size.width * Double(i) / Double(max(values.count - 1, 1))
                    let y = g.size.height * (1 - v / top)
                    if i == 0 { p.move(to: CGPoint(x: x, y: y)) } else { p.addLine(to: CGPoint(x: x, y: y)) }
                }
            }
            .stroke(color, style: StrokeStyle(lineWidth: 2, lineCap: .round, lineJoin: .round))
        }
    }
}

enum UsageText {
    enum Tone { case good, neutral, bad }

    /// Karv's one-line pace, e.g. "15% reserve · 45m", "8% over · out in 1h 10m",
    /// "Rolling · frees up in 23m". Nothing to say without Karv's pace.
    static func pace(_ w: UsageWindow, now: Date) -> (text: String, symbol: String, tone: Tone) {
        if w.rolling {
            if w.usedFraction > 0, w.resetsAt > now {
                return ("Rolling · frees up in \(compact(w.resetsAt.timeIntervalSince(now)))", "arrow.triangle.2.circlepath", .neutral)
            }
            return ("Rolling · no recent use", "arrow.triangle.2.circlepath", .neutral)
        }
        guard let p = w.pace else { return ("", "", .neutral) }
        let pct = "\(Int((abs(p.reserve) * 100).rounded()))%"
        switch p.state {
        case "under": return ("\(pct) reserve · \(compact(p.reserveSeconds))", "arrow.up.right", .good)
        case "over":
            if let ms = p.exhaustsAtMs {
                let at = Date(timeIntervalSince1970: Double(ms) / 1_000)
                if at > now { return ("\(pct) over · out in \(compact(at.timeIntervalSince(now)))", "arrow.down.right", .bad) }
            }
            return ("\(pct) over pace", "arrow.down.right", .bad)
        default: return ("On pace", "equal", .neutral)
        }
    }

    /// "92%", as Karv writes it (no space, whatever the region).
    static func percent(_ f: Double) -> String { "\(Int((f * 100).rounded()))%" }

    /// Karv's compact durations: "45m", "2h 10m", "3d 4h", "<1m".
    static func compact(_ seconds: TimeInterval) -> String {
        let s = Int(abs(seconds))
        let (d, h, m) = (s / 86_400, s % 86_400 / 3_600, s % 3_600 / 60)
        if d > 0 { return h > 0 ? "\(d)d \(h)h" : "\(d)d" }
        if h > 0 { return m > 0 ? "\(h)h \(m)m" : "\(h)h" }
        return m > 0 ? "\(m)m" : "<1m"
    }

    /// "45 s", "58 min", "1 h 58 min", "5 d 9 h".
    static func short(_ seconds: TimeInterval) -> String {
        let s = Int(max(0, seconds))
        let (d, h, m) = (s / 86_400, s % 86_400 / 3_600, s % 3_600 / 60)
        if d > 0 { return h > 0 ? "\(d) d \(h) h" : "\(d) d" }
        if h > 0 { return m > 0 ? "\(h) h \(m) min" : "\(h) h" }
        if m > 0 { return "\(m) min" }
        return "\(s) s"
    }
}

/// An agent's room left in its first two windows, in one quiet line: "5h 62% · Weekly 80%",
/// each with a short bar. Fits the message box's bottom row.
struct UsageLine: View {
    let provider: UsageProvider

    var body: some View {
        let c = Theme.color(for: provider.agent)
        HStack(spacing: 10) {
            ForEach(Array(provider.windows.prefix(2).enumerated()), id: \.offset) { _, w in
                let left = min(max(1 - w.usedFraction, 0), 1)
                HStack(spacing: 5) {
                    Text(Self.short(w.title)).foregroundStyle(.tertiary)
                    Text(UsageText.percent(left)).monospacedDigit()
                        .foregroundStyle(left < 0.1 ? AnyShapeStyle(.orange) : AnyShapeStyle(Theme.textSecondary))
                        .layoutPriority(1)
                    Bar(fraction: left, color: left < 0.1 ? .orange : c.opacity(0.8))
                        .frame(width: 22)
                }
            }
        }
        .font(.caption2.weight(.medium))
        .lineLimit(1)
        .padding(.vertical, 8)
        .contentShape(Rectangle())
        .accessibilityElement()
        .accessibilityLabel("\(provider.shortName) usage")
        .accessibilityValue(provider.windows.prefix(2).map { "\($0.title): \(UsageText.percent(max(0, 1 - $0.usedFraction))) left" }
            .joined(separator: ", "))
    }

    /// "5h Window" → "5h", "Weekly Cap" → "Weekly".
    static func short(_ title: String) -> String {
        title.split(separator: " ").first.map(String.init) ?? title
    }
}

/// One sentence per agent on where the week is heading, the gear, and the keep-free rule.
/// Nothing for an agent until there is enough data to say.
struct PaceCard: View {
    let pace: PacePlan
    let now: Date

    private static let clock: DateFormatter = {
        let f = DateFormatter()
        f.setLocalizedDateFormatFromTemplate("EEEHHmm")
        return f
    }()

    private var gearText: String {
        switch (pace.gear, pace.effective) {
        case ("auto", let eff): "Auto, now \(eff == "eco" ? "Eco" : "Normal")"
        case ("eco", _): "Eco"
        default: "Normal"
        }
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            Text("WEEKLY PACE").font(.caption.weight(.semibold)).tracking(1.2).foregroundStyle(.secondary)
            if pace.forecasts.isEmpty {
                Text("Not enough readings yet to say where the week is heading.")
                    .font(.caption).foregroundStyle(.secondary)
            }
            ForEach(pace.forecasts) { f in
                Text(f.sentence { Self.clock.string(from: Date(timeIntervalSince1970: Double($0) / 1000)) })
                    .font(.subheadline)
            }
            Text("Helper gear: \(gearText)" + (pace.effective == "eco" ? " · smaller helper models, more room preferred" : ""))
                .font(.caption).foregroundStyle(.secondary)
            if let rule = pace.free, rule.untilMs > Int64(now.timeIntervalSince1970 * 1000) {
                Text("Keeping \(rule.claudePercent)% of Claude and \(rule.codexPercent)% of Codex free until \(Self.clock.string(from: Date(timeIntervalSince1970: Double(rule.untilMs) / 1000)))")
                    .font(.caption).foregroundStyle(.secondary)
            }
            Text("Change with styr config usage gear eco|normal|auto, or keep 25 15 18:00 on your Mac.")
                .font(.caption2).foregroundStyle(.tertiary)
        }
        .frame(maxWidth: .infinity, alignment: .leading)
        .padding(Theme.Spacing.lg)
        .styrmanCard()
    }
}
