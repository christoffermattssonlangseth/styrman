import SwiftUI

struct GoalSpendRow: View {
    let brief: Brief
    let connection: DaemonConnection

    var body: some View {
        let members = BriefModel.members(lead: brief.session, in: connection.sessions, brief: brief)
        Label(GoalSpend(lead: brief.session, members: members, priorLeads: brief.priorLeads ?? []).line, systemImage: "dollarsign.circle")
    }
}

struct GoalBudgetEditor: View {
    @Environment(DaemonConnection.self) private var connection
    let session: String
    let budget: GoalBudget

    @State private var editing = false
    @State private var limit = ""
    @State private var reserve = ""

    private var canEdit: Bool {
        connection.state == .connected && (!connection.teamModeSupported || connection.isTeamOwner)
    }

    private var localLimit: String {
        limit.trimmingCharacters(in: .whitespacesAndNewlines)
    }

    private var limitCents: Int64? {
        let value = localLimit.replacingOccurrences(of: Locale.current.decimalSeparator ?? ".", with: ".")
        guard value.range(of: #"^[0-9]+(\.[0-9]{1,2})?$"#, options: .regularExpression) != nil,
              let dollars = Decimal(string: value, locale: Locale(identifier: "en_US_POSIX")) else { return nil }
        let cents = dollars * 100
        guard cents > 0, cents <= Decimal(Int64.max) else { return nil }
        return NSDecimalNumber(decimal: cents).int64Value
    }

    private var reservePercent: Int? {
        guard let value = Int(reserve.trimmingCharacters(in: .whitespacesAndNewlines)),
              (0...100).contains(value) else { return nil }
        return value
    }

    var body: some View {
        VStack(alignment: .leading, spacing: Theme.Spacing.sm) {
            HStack {
                Text(budget.summary)
                    .font(.caption)
                    .foregroundStyle(Theme.textSecondary)
                if canEdit && !editing {
                    Button("Edit budget") {
                        limit = budget.limitCents.map {
                            (Decimal($0) / 100).formatted(.number.grouping(.never))
                        } ?? ""
                        reserve = String(budget.reservePercent)
                        editing = true
                    }
                    .font(.caption.weight(.semibold))
                }
            }
            if editing {
                TextField("Goal limit in USD (blank for no limit)", text: $limit)
                    .textFieldStyle(.roundedBorder)
                if !localLimit.isEmpty {
                    TextField("Review reserve (%)", text: $reserve)
                        .textFieldStyle(.roundedBorder)
                }
                HStack {
                    Button("Cancel") { editing = false }
                    Button("Save budget") {
                        guard localLimit.isEmpty || (limitCents != nil && reservePercent != nil) else { return }
                        connection.setGoalBudget(session: session, limitCents: limitCents,
                                                 reservePercent: reservePercent ?? budget.reservePercent)
                        editing = false
                    }
                    .disabled(!canEdit || (!localLimit.isEmpty && (limitCents == nil || reservePercent == nil)))
                }
                .font(.footnote.weight(.semibold))
            }
        }
    }
}

/// The goal's permit: what its helpers may do without asking, and the owner's one answer.
struct GoalPermitCard: View {
    @Environment(DaemonConnection.self) private var connection
    let session: String
    let permit: GoalPermit
    let leadEnded: Bool

    private var canAnswer: Bool {
        connection.state == .connected && (!connection.teamModeSupported || connection.isTeamOwner)
    }

    var body: some View {
        let state = permit.state(leadEnded: leadEnded)
        VStack(alignment: .leading, spacing: Theme.Spacing.sm) {
            Text("Goal permit")
                .font(.caption.weight(.semibold))
                .foregroundStyle(state == .proposed ? Theme.attention : Theme.textSecondary)
            Text(GoalPermit.statusLine(state, answered: permit.answered))
                .font(.subheadline.weight(.medium))
            if state == .proposed || state == .granted {
                VStack(alignment: .leading, spacing: 2) {
                    Text("Claude helpers may do this without asking:")
                    ForEach(permit.allowances, id: \.self) { Text("• \($0)") }
                    Text("Anything else still asks you, and so do agy helpers. Codex helpers work in their own sandbox, without network.")
                }
                .font(.caption)
                .foregroundStyle(Theme.textSecondary)
                .fixedSize(horizontal: false, vertical: true)
            }
            if !permit.recent.isEmpty {
                DisclosureGroup("Latest answers") {
                    VStack(alignment: .leading, spacing: 2) {
                        ForEach(Array(permit.recent.enumerated()), id: \.offset) { _, answer in
                            Text(answer.action)
                                .font(.caption.monospaced())
                                .lineLimit(2)
                        }
                    }
                    .frame(maxWidth: .infinity, alignment: .leading)
                }
                .font(.caption)
                .foregroundStyle(Theme.textSecondary)
            }
            if state == .proposed {
                HStack {
                    Button("Decline") { answer(false) }
                    Button("Allow for this goal") { answer(true) }
                }
                .font(.footnote.weight(.semibold))
                .buttonStyle(.bordered)
                .disabled(!canAnswer)
            } else if state == .granted {
                Button("Revoke") { answer(false) }
                    .font(.footnote.weight(.semibold))
                    .buttonStyle(.bordered)
                    .disabled(!canAnswer)
            }
        }
    }

    private func answer(_ allow: Bool) {
        connection.setGoalPermit(session: session, permit: permit.id, allow: allow)
    }
}

// Settings › Usage (estimated spend) and Settings › Routing (which model each kind of work gets).
// Both load on appear and read only their own machine's report/rules: no timelines, no session
// list, so nothing here redraws while agents stream.

// MARK: - Usage

/// Estimated spend: the last 14 days, per model, and the dearest sessions today and this week.
struct CostUsageContent: View {
    let connection: DaemonConnection
    /// "All Macs" is offered when more than one Mac is paired.
    @State private var allMacs = false

    var body: some View {
        Form {
            if let machines = connection.machines, machines.several {
                Section {
                    Picker("Scope", selection: $allMacs) {
                        Text("This Mac").tag(false)
                        Text("All Macs").tag(true)
                    }
                    .pickerStyle(.segmented)
                }
            }
            if allMacs, let machines = connection.machines, machines.several {
                AllMacsSpendSections(machines: machines)
            } else if connection.costReportUnsupported {
                Section {
                    Text("Update Styrman on \(connection.host.isEmpty ? "the Mac" : connection.host) to see estimated spend here.")
                        .foregroundStyle(.secondary)
                }
            } else if let report = connection.usageReport {
                CostReportSections(report: report)
            } else {
                Section { ProgressView("Asking \(connection.host.isEmpty ? "the Mac" : connection.host)…") }
            }
            Section {
            } footer: {
                Text(CostFormat.note + " A trailing + means some tokens had no price configured, so the real figure is higher.")
            }
        }
        .onAppear {
            connection.getUsageReport()
            if let machines = connection.machines, machines.several {
                for c in machines.all where c !== connection { c.getUsageReport() }
            }
        }
    }
}

private struct CostReportSections: View {
    let report: UsageReport

    var body: some View {
        let summary = UsageReportSummary(report)
        Section {
            LabeledContent("Today", value: CostFormat.estimate(summary.todayUsd, partial: summary.partial))
            LabeledContent("Last 14 days", value: CostFormat.estimate(summary.totalUsd, partial: summary.partial))
        } header: {
            Text("Estimated spend")
        }
        Section("By day") {
            // Newest first, as a list reads.
            ForEach(summary.days.reversed()) { day in
                HStack(spacing: 10) {
                    Text(day.shortLabel)
                        .font(.footnote).foregroundStyle(.secondary)
                        .frame(width: 54, alignment: .leading)
                    GeometryReader { g in
                        Capsule()
                            .fill(Theme.accent.opacity(0.55))
                            .frame(width: max(summary.fraction(day) > 0 ? 3 : 0, g.size.width * summary.fraction(day)))
                            .frame(maxHeight: .infinity, alignment: .center)
                    }
                    .frame(height: 6)
                    Text(day.usage.estimateLabel ?? "—")
                        .font(.footnote).monospacedDigit()
                        .frame(width: 84, alignment: .trailing)
                }
                .accessibilityElement(children: .combine)
            }
        }
        if !report.models.isEmpty {
            Section("By model · 14 days") {
                ForEach(report.models) { m in
                    LabeledContent {
                        VStack(alignment: .trailing, spacing: 1) {
                            Text(m.usage.estimateLabel ?? "No price")
                            Text("\(CostFormat.tokens(m.usage.totalTokens)) tokens")
                                .font(.caption2).foregroundStyle(.secondary)
                        }
                    } label: {
                        Text(m.name).lineLimit(1).truncationMode(.middle)
                    }
                }
            }
        }
        sessions("Top sessions today", report.today)
        sessions("Top sessions this week", report.week)
    }

    @ViewBuilder
    private func sessions(_ title: String, _ rows: [SessionCost]) -> some View {
        Section(title) {
            if rows.isEmpty {
                Text("None yet").foregroundStyle(.secondary)
            }
            ForEach(rows) { row in
                VStack(alignment: .leading, spacing: 3) {
                    HStack(alignment: .firstTextBaseline) {
                        Text(row.title ?? "Untitled session").lineLimit(1)
                        Spacer(minLength: 8)
                        Text(row.usage.estimateLabel ?? "—").monospacedDigit()
                    }
                    Text([row.agent.displayName, row.model].compactMap { $0 }.joined(separator: " · "))
                        .font(.caption).foregroundStyle(.secondary).lineLimit(1)
                    if let why = row.routingReason, !why.isEmpty {
                        Text(why).font(.caption).foregroundStyle(.secondary)
                    }
                }
                .accessibilityElement(children: .combine)
            }
        }
    }
}

// MARK: - Routing

/// The work-kind rules (kind → agent, model, effort) and the bias. Only an owner may change
/// them; the Mac's reason for refusing an edit is shown as it is.
struct RoutingContent: View {
    @Environment(\.textSizing) private var textSizing
    let connection: DaemonConnection
    @State private var editing: RoutingRow?
    @State private var confirmReset = false

    var body: some View {
        Form {
            if connection.routingUnsupported {
                Section {
                    Text("Update Styrman on \(connection.host.isEmpty ? "the Mac" : connection.host) to edit routing here.")
                        .foregroundStyle(.secondary)
                }
            } else if let routing = connection.routing {
                if let error = connection.routingError {
                    Section {
                        Label(error, systemImage: "exclamationmark.triangle.fill")
                            .font(.footnote).foregroundStyle(Theme.error)
                    }
                }
                Section {
                    Picker("Bias", selection: Binding(
                        get: { routing.bias },
                        set: { connection.setRoutingBias($0) }
                    )) {
                        ForEach(RoutingBias.allCases) { Text($0.label).tag($0) }
                    }
                    .pickerStyle(.segmented)
                } footer: {
                    Text(routing.bias.explanation + " Design, review and judgment work keeps its own rule.")
                }
                Section {
                    ForEach(routing.rules) { row in
                        Button { editing = row } label: {
                            LabeledContent {
                                VStack(alignment: .trailing, spacing: 1) {
                                    Text(row.choiceLabel)
                                    Text(row.agent.displayName + (row.overridden ? " · edited" : ""))
                                        .font(.caption2).foregroundStyle(.secondary)
                                }
                                .multilineTextAlignment(.trailing)
                            } label: {
                                Text(row.kind.label)
                            }
                            .foregroundStyle(.primary)
                        }
                    }
                    if routing.hasOverrides {
                        Button("Back to the defaults", role: .destructive) { confirmReset = true }
                            .font(.footnote)
                    }
                } header: {
                    Text("Work kind → model")
                } footer: {
                    Text("A session started with a named agent keeps that agent: a rule's model and effort apply only if the rule names the same agent. Unedited rules show Claude as an example; Auto picks by usage room.")
                }
            } else {
                Section { ProgressView("Asking \(connection.host.isEmpty ? "the Mac" : connection.host)…") }
            }
        }
        .onAppear {
            connection.clearRoutingError()
            connection.getRouting()
        }
        .sheet(item: $editing) { row in
            RoutingRuleEditor(connection: connection, row: row)
                .carryingTextSize(textSizing)
        }
        .confirmationDialog("Put every rule back to its default?", isPresented: $confirmReset, titleVisibility: .visible) {
            Button("Reset rules", role: .destructive) { connection.resetRouting() }
        } message: {
            Text("The bias stays as it is.")
        }
    }
}

/// One rule: agent, model (empty: the agent's own) and effort. The Mac validates; its message
/// stays on screen if it refuses.
struct RoutingRuleEditor: View {
    let connection: DaemonConnection
    let row: RoutingRow
    @Environment(\.dismiss) private var dismiss
    @State private var draft: RoutingDraft
    @State private var saved = false

    init(connection: DaemonConnection, row: RoutingRow) {
        self.connection = connection
        self.row = row
        _draft = State(initialValue: RoutingDraft(row: row))
    }

    var body: some View {
        NavigationStack {
            Form {
                if let error = connection.routingError {
                    Section {
                        Label(error, systemImage: "exclamationmark.triangle.fill")
                            .font(.footnote).foregroundStyle(Theme.error)
                    }
                }
                Section("Agent") {
                    Picker("Agent", selection: Binding(
                        get: { draft.agent },
                        set: { draft.changeAgent($0) }
                    )) {
                        ForEach(RoutingDraft.agents, id: \.self) { Text($0.displayName).tag($0) }
                    }
                    .pickerStyle(.segmented)
                }
                Section {
                    TextField("Default model", text: $draft.model)
                        #if os(iOS)
                        .textInputAutocapitalization(.never)
                        #endif
                        .autocorrectionDisabled()
                } header: {
                    Text("Model")
                } footer: {
                    Text(draft.agent == .claude
                         ? "An alias (haiku, sonnet, opus, fable) or a full model name. Empty: Claude's default."
                         : "A model \(draft.agent.displayName) lists, by its id. Empty: its default.")
                }
                Section("Effort") {
                    Picker("Effort", selection: $draft.effort) {
                        Text("Default").tag(String?.none)
                        ForEach(RoutingDraft.efforts(draft.agent), id: \.self) { Text($0.capitalized).tag(Optional($0)) }
                    }
                    .pickerStyle(.menu)
                }
            }
            .navigationTitle(row.kind.label)
            #if os(iOS)
            .navigationBarTitleDisplayMode(.inline)
            #endif
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button("Cancel") { dismiss() }
                }
                ToolbarItem(placement: .confirmationAction) {
                    Button("Save") {
                        saved = true
                        connection.setRoutingRule(kind: row.kind, agent: draft.agent,
                                                  model: draft.wireModel, effort: draft.wireEffort)
                    }
                    .disabled(connection.routingEditing)
                }
            }
            // The Mac answered with the new rules and no error: this edit went through.
            .onChange(of: connection.routingEditing) { _, editing in
                if saved, !editing, connection.routingError == nil { dismiss() }
            }
            .onAppear { connection.clearRoutingError() }
        }
        #if os(macOS)
        .frame(minWidth: 380, minHeight: 360)
        #endif
    }
}

#if os(iOS)
// MARK: - Sheets for the iPhone, iPad and Mac Catalyst Settings

struct CostUsageSheet: View {
    let connection: DaemonConnection
    @Environment(\.dismiss) private var dismiss

    var body: some View {
        NavigationStack {
            CostUsageContent(connection: connection)
                .navigationTitle("Usage")
                .navigationBarTitleDisplayMode(.inline)
                .toolbar {
                    ToolbarItem(placement: .confirmationAction) {
                        Button("Done") { dismiss() }.keyboardShortcut(.defaultAction)
                    }
                }
        }
    }
}

struct RoutingSheet: View {
    let connection: DaemonConnection
    @Environment(\.dismiss) private var dismiss

    var body: some View {
        NavigationStack {
            RoutingContent(connection: connection)
                .navigationTitle("Routing")
                .navigationBarTitleDisplayMode(.inline)
                .toolbar {
                    ToolbarItem(placement: .confirmationAction) {
                        Button("Done") { dismiss() }.keyboardShortcut(.defaultAction)
                    }
                }
        }
    }
}
#endif
