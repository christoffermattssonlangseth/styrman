import SwiftUI

// Settings › Usage › All Macs: one row per repo across every paired Mac, Claude and Codex totals
// apart, and a tap through to the costliest sessions. Reads only each Mac's usage report (no
// timelines, no session list), so nothing here redraws while agents stream.

extension DaemonConnection {
    /// Tells this Mac's connection apart from the others (the host name may repeat).
    var spendKey: String { "\(credentials?.deviceId ?? "")@\(host)" }
}

struct AllMacsSpendSections: View {
    let machines: Machines
    @State private var period: SpendPeriod = .today

    private var inputs: [MacSpendInput] {
        machines.all.map { c in
            MacSpendInput(machineID: c.spendKey, machine: c.host.isEmpty ? "A Mac" : c.host,
                          online: c.state == .connected, report: c.usageReport, unsupported: c.costReportUnsupported,
                          fresh: c.usageReportFresh, today: Self.todayText())
        }
    }

    /// The phone's date as the Macs print it, so a report from another day is recognised.
    static func todayText(_ now: Date = Date(), timeZone: TimeZone = .current) -> String {
        var cal = Calendar(identifier: .gregorian)
        cal.timeZone = timeZone
        let c = cal.dateComponents([.year, .month, .day], from: now)
        return String(format: "%04d-%02d-%02d", c.year ?? 0, c.month ?? 0, c.day ?? 0)
    }

    private func refreshAll() { for c in machines.all { c.getUsageReport() } }

    var body: some View {
        let spend = AllMacsSpend(inputs, period: period)
        Group { content(spend) }
            // Ask again whenever a Mac connects or drops, and once a minute while this is open
            // (which also moves it over midnight), so a reconnect never shows old numbers as current.
            .task(id: machines.all.map { $0.state == .connected }) {
                while !Task.isCancelled {
                    refreshAll()
                    try? await Task.sleep(for: .seconds(60))
                }
            }
    }

    @ViewBuilder
    private func content(_ spend: AllMacsSpend) -> some View {
        Section {
            Picker("Period", selection: $period) {
                ForEach(SpendPeriod.allCases) { Text($0.rawValue).tag($0) }
            }
            .pickerStyle(.segmented)
            LabeledContent("Claude", value: CostFormat.estimate(spend.claudeUsd, partial: spend.partial))
            LabeledContent("Codex", value: CostFormat.estimate(spend.codexUsd, partial: spend.partial))
            LabeledContent("All repos", value: CostFormat.estimate(spend.totalUsd, partial: spend.partial))
        } header: {
            Text("All Macs · estimated spend")
        }
        if !spend.gaps.isEmpty {
            Section {
                ForEach(spend.gaps, id: \.self) { Text($0).font(.footnote).foregroundStyle(.secondary) }
            } header: {
                Text("Partial: numbers missing")
            }
        }
        Section("By repo") {
            if spend.repos.isEmpty {
                Text("None yet").foregroundStyle(.secondary)
            }
            ForEach(spend.repos) { repo in
                RepoSpendRow(repo: repo, machines: machines)
            }
        }
        quota
    }

    @ViewBuilder
    private var quota: some View {
        let readings = machines.all.compactMap { c in c.usage.map { (machine: c.host, providers: $0) } }
        let fresh = AllMacsSpend.freshestQuota(readings)
        if !fresh.isEmpty {
            Section {
                ForEach(fresh, id: \.provider.id) { item in
                    VStack(alignment: .leading, spacing: 2) {
                        Text(item.provider.name)
                        ForEach(Array(item.provider.windows.enumerated()), id: \.offset) { _, w in
                            Text("\(w.title): \(Int((w.usedFraction * 100).rounded()))% used")
                                .font(.footnote).foregroundStyle(.secondary)
                        }
                        Text("Freshest reading, from \(item.machine.isEmpty ? "a Mac" : item.machine)")
                            .font(.caption2).foregroundStyle(.secondary)
                    }
                    .accessibilityElement(children: .combine)
                }
            } header: {
                Text("Quota")
            } footer: {
                Text("A plan shared by several Macs is shown once.")
            }
        }
    }
}

private struct RepoSpendRow: View {
    let repo: MergedRepo
    let machines: Machines
    @State private var open = false

    var body: some View {
        DisclosureGroup(isExpanded: $open) {
            ForEach(repo.sessions) { s in
                Button {
                    if let c = machines.all.first(where: { $0.spendKey == s.machineID }) { machines.request(s.cost.session, on: c) }
                } label: {
                    VStack(alignment: .leading, spacing: 2) {
                        HStack(alignment: .firstTextBaseline) {
                            Text(s.cost.title ?? "Untitled session").lineLimit(1)
                            Spacer(minLength: 8)
                            Text(s.cost.usage.estimateLabel ?? "—").monospacedDigit()
                        }
                        Text(([s.cost.agent.displayName, s.cost.model] + (repo.combined ? [s.machine] : [])).compactMap { $0 }.joined(separator: " · "))
                            .font(.caption).foregroundStyle(.secondary).lineLimit(1)
                    }
                }
                .buttonStyle(.plain)
            }
        } label: {
            VStack(alignment: .leading, spacing: 3) {
                HStack(alignment: .firstTextBaseline) {
                    Text(repo.name).lineLimit(1)
                    Spacer(minLength: 8)
                    Text(CostFormat.estimate(repo.totalUsd, partial: repo.unpriced)).monospacedDigit()
                }
                Text(detail).font(.caption).foregroundStyle(.secondary).lineLimit(2)
            }
        }
        .accessibilityElement(children: .contain)
    }

    private var detail: String {
        var parts: [String] = []
        if let c = repo.claude.estimateLabel { parts.append("Claude \(c)") }
        if let c = repo.codex.estimateLabel { parts.append("Codex \(c)") }
        if let c = repo.other.estimateLabel { parts.append("Other \(c)") }
        if repo.checkouts > 1 { parts.append("\(repo.checkouts) checkouts") }
        parts.append(repo.machines.joined(separator: " + "))
        return parts.joined(separator: " · ")
    }
}
