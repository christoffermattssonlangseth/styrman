// Team mode workspace approval-level UI:
// - AlwaysAllowWorkspaceSheet: prefix editor shown when an owner/approver taps
//   "Always allow in <workspace>" on an approval card.
// - WorkspaceRulesListView: per-workspace approval rules list with audit trail
//   (embedded in RulesView and snapshottable standalone).

import SwiftUI

struct AlwaysAllowWorkspaceSheet: View {
    let workspace: TeamWorkspace
    let tool: ToolInfo
    let command: String?
    let onAllowAndSave: (_ toolKind: String, _ prefix: String?) async throws -> Void

    @Environment(\.dismiss) private var dismiss
    @State private var prefix: String
    @State private var saving = false
    @State private var error: String?

    init(
        workspace: TeamWorkspace,
        tool: ToolInfo,
        command: String?,
        onAllowAndSave: @escaping (_ toolKind: String, _ prefix: String?) async throws -> Void
    ) {
        self.workspace = workspace
        self.tool = tool
        self.command = command
        self.onAllowAndSave = onAllowAndSave
        if tool.kind == .execute, let command {
            self._prefix = State(initialValue: WorkspaceRuleHelper.suggestedPrefix(for: command))
        } else {
            self._prefix = State(initialValue: tool.name)
        }
    }

    private var trimmedPrefix: String {
        prefix.trimmingCharacters(in: .whitespacesAndNewlines)
    }

    private var hasChaining: Bool {
        tool.kind == .execute && WorkspaceRuleHelper.hasShellChaining(trimmedPrefix)
    }

    private var isDangerous: Bool {
        tool.kind == .execute && WorkspaceRuleHelper.isDangerousPrefix(trimmedPrefix)
    }

    private var canSave: Bool {
        !saving && !trimmedPrefix.isEmpty && !hasChaining
    }

    var body: some View {
        NavigationStack {
            ScrollView {
                VStack(alignment: .leading, spacing: Theme.Spacing.md) {
                    VStack(alignment: .leading, spacing: Theme.Spacing.xs) {
                        Text("Always allow in \(workspace.name)")
                            .font(.title3.weight(.semibold))
                            .foregroundStyle(Theme.textPrimary)
                        Text("Allows this request now and submits an auto-allow rule for future matching requests in \(workspace.name).")
                            .font(.footnote)
                            .foregroundStyle(Theme.textSecondary)
                            .fixedSize(horizontal: false, vertical: true)
                    }

                    if let command, !command.isEmpty {
                        VStack(alignment: .leading, spacing: 6) {
                            Text("CURRENT COMMAND")
                                .font(.caption2.weight(.semibold))
                                .foregroundStyle(Theme.textSecondary)
                            Text(command)
                                .font(.system(.footnote, design: .monospaced))
                                .foregroundStyle(Theme.textPrimary)
                                .fixedSize(horizontal: false, vertical: true)
                                .padding(10)
                                .frame(maxWidth: .infinity, alignment: .leading)
                                .background(Theme.codeFill, in: RoundedRectangle(cornerRadius: Theme.Radius.control, style: .continuous))
                        }
                    }

                    VStack(alignment: .leading, spacing: Theme.Spacing.xs) {
                        Text(tool.kind == .execute ? "Command prefix to auto-allow" : "Tool to auto-allow")
                            .font(.subheadline.weight(.semibold))
                            .foregroundStyle(Theme.textPrimary)
                        TextField(tool.kind == .execute ? "e.g. cargo test" : tool.name, text: $prefix)
                            .textInputAutocapitalization(.never)
                            .autocorrectionDisabled()
                            .font(.system(.callout, design: .monospaced))
                            .padding(Theme.Spacing.md)
                            .background(Theme.bubble, in: RoundedRectangle(cornerRadius: Theme.Radius.control, style: .continuous))
                        Text("Commands chained with `;`, `&&`, `||`, `|`, backticks, or `$(…)` are never auto-allowed.")
                            .font(.caption)
                            .foregroundStyle(Theme.textSecondary)
                            .fixedSize(horizontal: false, vertical: true)
                    }
                    .padding(Theme.Spacing.md)
                    .styrmanCard()

                    if hasChaining {
                        HStack(alignment: .top, spacing: Theme.Spacing.sm) {
                            Image(systemName: "exclamationmark.triangle.fill")
                                .foregroundStyle(Theme.error)
                            Text("Remove shell chaining operators (`;`, `&&`, `||`, `|`, backticks, `$(`) from the prefix.")
                                .font(.footnote)
                                .foregroundStyle(Theme.textPrimary)
                            Spacer(minLength: 0)
                        }
                        .padding(Theme.Spacing.md)
                        .styrmanCard(accentBar: Theme.error)
                    } else if isDangerous {
                        HStack(alignment: .top, spacing: Theme.Spacing.sm) {
                            Image(systemName: "exclamationmark.triangle.fill")
                                .foregroundStyle(Theme.attention)
                            Text("This command can modify or transmit files. Narrow the prefix before saving.")
                                .font(.footnote)
                                .foregroundStyle(Theme.textPrimary)
                            Spacer(minLength: 0)
                        }
                        .padding(Theme.Spacing.md)
                        .styrmanCard(accentBar: Theme.attention)
                    }

                    if let error {
                        Text(error)
                            .font(.footnote)
                            .foregroundStyle(Theme.error)
                    }

                    Button {
                        Task { await save() }
                    } label: {
                        if saving {
                            ProgressView().tint(Theme.onSolid)
                        } else {
                            Label("Allow & save rule", systemImage: "checkmark.seal.fill")
                        }
                    }
                    .buttonStyle(StyrmanPrimaryButtonStyle(fullWidth: true))
                    .disabled(!canSave)
                    .keyboardShortcut(.defaultAction)
                }
                .padding(Theme.Spacing.lg)
                .frame(maxWidth: 540)
                .frame(maxWidth: .infinity)
            }
            .background(Theme.canvas)
            .navigationTitle("Workspace rule")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button("Cancel") { dismiss() }
                        .keyboardShortcut(.cancelAction)
                }
            }
        }
        .presentationDetents([.medium, .large])
    }

    private func save() async {
        saving = true
        error = nil
        defer { saving = false }
        do {
            let kind = tool.kind.rawValue
            let value = trimmedPrefix.isEmpty ? nil : trimmedPrefix
            try await onAllowAndSave(kind, value)
            dismiss()
        } catch {
            self.error = error.localizedDescription
        }
    }
}

/// Standalone / embedded per-workspace approval rules view with audit trail.
struct WorkspaceRulesView: View {
    let connection: DaemonConnection
    var workspaceID: String? = nil
    @State private var addingFor: TeamWorkspace?
    @State private var notice: String?
    @State private var error: String?

    private var workspaces: [TeamWorkspace] {
        guard let workspaceID else { return connection.teamWorkspaces }
        return connection.teamWorkspaces.filter { $0.id == workspaceID }
    }

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: Theme.Spacing.md) {
                if let notice {
                    HStack(alignment: .top, spacing: Theme.Spacing.sm) {
                        Image(systemName: "clock.badge.checkmark")
                            .foregroundStyle(Theme.attention)
                        Text(notice)
                            .font(.footnote)
                            .foregroundStyle(Theme.textPrimary)
                        Spacer(minLength: 0)
                    }
                    .padding(Theme.Spacing.md)
                    .styrmanCard(accentBar: Theme.attention)
                }
                if let error {
                    HStack(alignment: .top, spacing: Theme.Spacing.sm) {
                        Image(systemName: "exclamationmark.triangle.fill")
                            .foregroundStyle(Theme.error)
                        Text(error)
                            .font(.footnote)
                            .foregroundStyle(Theme.textPrimary)
                        Spacer(minLength: 0)
                    }
                    .padding(Theme.Spacing.md)
                    .styrmanCard(accentBar: Theme.error)
                }

                if workspaces.isEmpty {
                    ContentUnavailableView(
                        "No workspaces",
                        systemImage: "folder.badge.gearshape",
                        description: Text("Add a workspace in Team mode to configure approval levels.")
                    )
                    .padding(.top, 32)
                } else {
                    ForEach(workspaces) { ws in
                        workspaceCard(ws)
                    }
                }
            }
            .padding(.horizontal, Theme.Spacing.lg)
            .padding(.vertical, Theme.Spacing.md)
            .frame(maxWidth: 720)
            .frame(maxWidth: .infinity)
        }
        .background(Theme.canvas)
        .navigationTitle("Approval rules")
        .navigationBarTitleDisplayMode(.inline)
        .waitingSheet(item: $addingFor) { ws in
            AddWorkspaceRuleSheet(workspace: ws) { kind, prefix, level in
                await submit(.addWorkspaceRule(
                    workspace: ws.id,
                    toolKind: kind,
                    prefix: prefix,
                    level: level,
                    allowShellChaining: false
                ))
            }
        }
    }

    private func workspaceCard(_ ws: TeamWorkspace) -> some View {
        VStack(alignment: .leading, spacing: Theme.Spacing.sm) {
            HStack {
                VStack(alignment: .leading, spacing: 2) {
                    Text(ws.name)
                        .font(.headline.weight(.semibold))
                        .foregroundStyle(Theme.textPrimary)
                    Text(ws.path)
                        .font(.caption)
                        .foregroundStyle(Theme.textSecondary)
                        .lineLimit(1)
                        .truncationMode(.middle)
                }
                Spacer(minLength: 8)
                if connection.isTeamOwner {
                    Button {
                        addingFor = ws
                    } label: {
                        Label("Add", systemImage: "plus")
                    }
                    .buttonStyle(StyrmanSecondaryButtonStyle())
                    .fixedSize()
                }
            }

            if ws.rules.isEmpty {
                Text("No approval-level rules yet. Requests follow default workspace policy.")
                    .font(.footnote)
                    .foregroundStyle(Theme.textSecondary)
                    .padding(.top, 2)
            } else {
                Divider().overlay(Theme.hairline)
                ForEach(Array(ws.rules.enumerated()), id: \.element.id) { idx, rule in
                    if idx > 0 {
                        Divider().overlay(Theme.hairline)
                    }
                    ruleRow(rule, workspace: ws)
                }
            }
        }
        .padding(Theme.Spacing.lg)
        .frame(maxWidth: .infinity, alignment: .leading)
        .styrmanCard()
    }

    private func ruleRow(_ rule: WorkspaceApprovalRule, workspace: TeamWorkspace) -> some View {
        HStack(alignment: .top, spacing: Theme.Spacing.sm) {
            VStack(alignment: .leading, spacing: 4) {
                HStack(spacing: Theme.Spacing.sm) {
                    Text(rule.patternLabel)
                        .font(.system(.callout, design: .monospaced).weight(.medium))
                        .foregroundStyle(Theme.textPrimary)
                    levelBadge(rule.level)
                }
                HStack(spacing: 4) {
                    Text("Added by \(rule.addedBy ?? "CLI")")
                    Text("·")
                    Text(rule.addedAt, format: .relative(presentation: .named))
                }
                .font(.caption)
                .foregroundStyle(Theme.textSecondary)
            }
            Spacer(minLength: 4)
            if connection.isTeamOwner {
                Button(role: .destructive) {
                    Task {
                        await submit(.removeWorkspaceRule(workspace: workspace.id, ruleId: rule.id))
                    }
                } label: {
                    Image(systemName: "trash")
                        .font(.footnote)
                        .foregroundStyle(Theme.error)
                        .frame(minWidth: 44, minHeight: 44)
                        .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
                .accessibilityLabel("Remove rule \(rule.patternLabel)")
            }
        }
        .padding(.vertical, 2)
    }

    private func levelBadge(_ level: ApprovalLevel) -> some View {
        let fg: Color = switch level {
        case .autoAllow: Theme.live
        case .member: Theme.textSecondary
        case .approver: Theme.attention
        case .deny: Theme.error
        }
        let bg: Color = switch level {
        case .autoAllow: Theme.live.opacity(0.14)
        case .member: Theme.bubble
        case .approver: Theme.attention.opacity(0.16)
        case .deny: Theme.error.opacity(0.14)
        }
        return Text(level.label)
            .font(.caption2.weight(.semibold))
            .foregroundStyle(fg)
            .padding(.horizontal, 7)
            .padding(.vertical, 2)
            .background(bg, in: Capsule())
    }

    private func submit(_ change: AdminChange) async {
        error = nil
        do {
            _ = try await connection.submitAdminRequest(change)
            notice = "Submitted “\(change.summary)”. Waiting for an owner to approve."
        } catch {
            self.error = error.localizedDescription
        }
    }
}

private struct AddWorkspaceRuleSheet: View {
    let workspace: TeamWorkspace
    let onSubmit: (_ toolKind: String, _ prefix: String?, _ level: ApprovalLevel) async -> Void
    @Environment(\.dismiss) private var dismiss
    @State private var target = ""
    @State private var level: ApprovalLevel = .autoAllow
    @State private var submitting = false

    private var trimmed: String { target.trimmingCharacters(in: .whitespacesAndNewlines) }
    private var validated: Result<(toolKind: String, prefix: String?), RuleInputError> {
        WorkspaceRuleValidation.rule(target: target, level: level)
    }
    private var problem: String? {
        guard !trimmed.isEmpty, case .failure(let error) = validated else { return nil }
        return error.message
    }

    var body: some View {
        NavigationStack {
            Form {
                Section {
                    TextField("Command prefix or tool kind (e.g. cargo test, edit)", text: $target)
                        .textInputAutocapitalization(.never)
                        .autocorrectionDisabled()
                        .font(Theme.mono)
                    Picker("Level", selection: $level) {
                        ForEach(ApprovalLevel.allCases) { Text($0.label).tag($0) }
                    }
                } header: {
                    Text(workspace.name)
                } footer: {
                    if let problem {
                        Text(problem).foregroundStyle(.red)
                    } else {
                        Text("Submits an admin request for owner approval.")
                    }
                }
            }
            .scrollContentBackground(.hidden)
            .background(Theme.canvas)
            .navigationTitle("Add approval rule")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) { Button("Cancel") { dismiss() } }
                ToolbarItem(placement: .confirmationAction) {
                    Button("Request") {
                        guard case .success(let rule) = validated else { return }
                        submitting = true
                        Task {
                            await onSubmit(rule.toolKind, rule.prefix, level)
                            dismiss()
                        }
                    }
                    .disabled(trimmed.isEmpty || problem != nil || submitting)
                }
            }
        }
    }
}
