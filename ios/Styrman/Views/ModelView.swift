// Switch a session's model and reasoning effort. The agent restarts in its terminal
// and resumes the same conversation; the choice holds only for this session (the
// agent's own /model would make it the default everywhere).

import SwiftUI

enum ModelText {
    /// "Sonnet · low", "claude-opus-5-5", "Default".
    static func current(_ s: SessionSummary, in models: [ModelChoice]) -> String {
        let model = models.first { $0.matches(s.model) }?.label ?? s.model.map(short) ?? "Default"
        return [model, s.effort].compactMap { $0 }.joined(separator: " · ")
    }

    /// "claude-haiku-5-5" → "Haiku 5.5"; anything else as it is.
    static func short(_ model: String) -> String {
        let parts = model.split(separator: "-")
        guard parts.first == "claude", parts.count >= 2 else { return model }
        let version = parts.dropFirst(2).joined(separator: ".")
        return parts[1].capitalized + (version.isEmpty ? "" : " " + version)
    }
}

struct ModelSheet: View {
    @Environment(DaemonConnection.self) private var connection
    @Environment(\.dismiss) private var dismiss
    let sessionId: String
    let agent: AgentKind
    @State private var model: String?
    @State private var effort: String?

    private var summary: SessionSummary? { connection.session(sessionId) }
    private var models: [ModelChoice]? { connection.models[sessionId] }
    private var chosen: ModelChoice? { models?.first { $0.id == model } }
    private var busy: Bool { summary?.status == .working || summary?.status == .needsApproval }

    var body: some View {
        NavigationStack {
            Group {
                if let models, !models.isEmpty {
                    form(models)
                } else if models != nil {
                    ContentUnavailableView("No models", systemImage: "cpu",
                                           description: Text("\(agent.displayName) didn't list any models on the Mac."))
                } else {
                    ProgressView("Asking \(agent.displayName)…")
                }
            }
            .navigationTitle("Model")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button("Cancel") { dismiss() }
                        .keyboardShortcut(.cancelAction)
                }
                ToolbarItem(placement: .confirmationAction) {
                    Button("Switch") {
                        connection.setModel(sessionId, model: model, effort: effort)
                        dismiss()
                    }
                    .disabled(model == nil || busy || !changed)
                    .keyboardShortcut(.defaultAction)
                }
            }
        }
        .tint(Theme.color(for: agent))
        .onAppear {
            connection.getModels(sessionId)
            effort = summary?.effort
        }
        .onChange(of: models) { _, list in
            if model == nil { model = list?.first { $0.matches(summary?.model) }?.id }
        }
    }

    private var changed: Bool {
        guard let summary else { return false }
        return !(chosen?.matches(summary.model) ?? false) || effort != summary.effort
    }

    private func form(_ models: [ModelChoice]) -> some View {
        Form {
            Section {
                Picker("Model", selection: $model) {
                    ForEach(models) { m in
                        Text(m.label).tag(Optional(m.id))
                    }
                }
                .pickerStyle(.inline)
                .labelsHidden()
            }
            if let efforts = chosen?.efforts, !efforts.isEmpty {
                Section("Effort") {
                    Picker("Effort", selection: $effort) {
                        Text("Default").tag(String?.none)
                        ForEach(efforts, id: \.self) { e in
                            Text(e.capitalized).tag(Optional(e))
                        }
                    }
                    .pickerStyle(.menu)
                }
            }
            Section {
            } footer: {
                VStack(alignment: .leading, spacing: 6) {
                    if let why = summary?.size?.why, !why.isEmpty {
                        Text("Started as: \(why).")
                    }
                    if let escalation = summary?.ladder?.label {
                        Text(escalation)
                    }
                    if busy {
                        Text("\(agent.displayName) is working. Switch once it's done, or stop it first.")
                    } else {
                        Text("\(agent.displayName) restarts in its terminal and picks up this conversation. Only this session changes, not your default.")
                    }
                }
            }
        }
        .onChange(of: model) { _, _ in
            // An effort the new model doesn't take goes back to its default.
            if let e = effort, !(chosen?.efforts.contains(e) ?? false) { effort = nil }
        }
    }
}

// MARK: - Model by task size

/// The Mac's size → model table: which model and effort each agent starts with for a
/// small, medium or large task (`styr config sizes` on the Mac shows the same).
struct SizeTableView: View {
    let connection: DaemonConnection
    @Environment(\.dismiss) private var dismiss
    @State private var editing: SizeCell?

    struct SizeCell: Identifiable, Hashable {
        let agent: AgentKind
        let size: TaskSize
        var id: String { "\(agent.rawValue)-\(size.rawValue)" }
    }

    var body: some View {
        NavigationStack {
            Group {
                if let table = connection.sizeTable {
                    form(table)
                } else {
                    ProgressView("Asking \(connection.host.isEmpty ? "the Mac" : connection.host)…")
                }
            }
            .navigationTitle("Model by task size")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .confirmationAction) {
                    Button("Done") { dismiss() }.keyboardShortcut(.defaultAction)
                }
            }
            .navigationDestination(item: $editing) { cell in
                SizeEntryEditor(connection: connection, cell: cell,
                                entry: connection.sizeTable?.agents.first { $0.agent == cell.agent }?.entry(cell.size)
                                    ?? SizeEntry())
            }
        }
        .onAppear { connection.getSizes() }
    }

    private func form(_ table: SizeTable) -> some View {
        Form {
            ForEach(table.agents) { a in
                Section {
                    ForEach(TaskSize.allCases) { size in
                        Button {
                            editing = SizeCell(agent: a.agent, size: size)
                        } label: {
                            LabeledContent(size.label, value: a.entry(size).label)
                                .foregroundStyle(.primary)
                        }
                    }
                    Button("Back to the defaults") { connection.resetSizes(agent: a.agent) }
                        .font(.footnote)
                } header: {
                    Text(a.agent.displayName)
                }
            }
            Section {
            } footer: {
                Text("Whoever starts an agent (you in New session, an agent starting a helper, a job) says how big the task is, and the agent starts with this model and effort through its own launch options. Small: a lookup, a rename, a one-file fix. Medium: a feature in a few files. Large: design, a tricky bug, a wide refactor. Your agents' own default model doesn't change.")
            }
        }
    }
}

/// One cell of the size table: a model by name (empty: the agent's default) and an effort.
struct SizeEntryEditor: View {
    let connection: DaemonConnection
    let cell: SizeTableView.SizeCell
    let entry: SizeEntry
    @Environment(\.dismiss) private var dismiss
    @State private var model = ""
    @State private var effort: String?

    /// The efforts each agent's launch option takes.
    static func efforts(_ agent: AgentKind) -> [String] {
        switch agent {
        case .claude: ["low", "medium", "high", "xhigh", "max"]
        case .codex: ["minimal", "low", "medium", "high", "xhigh"]
        default: ["low", "medium", "high", "xhigh", "max"]
        }
    }

    var body: some View {
        Form {
            Section {
                TextField("Default model", text: $model)
                    .textInputAutocapitalization(.never)
                    .autocorrectionDisabled()
            } header: {
                Text("Model")
            } footer: {
                Text(cell.agent == .claude
                     ? "An alias (haiku, sonnet, opus, fable) or a full model name. Empty: Claude's default."
                     : "A model \(cell.agent.displayName) lists, by its id. Empty: its default.")
            }
            Section("Effort") {
                Picker("Effort", selection: $effort) {
                    Text("Default").tag(String?.none)
                    ForEach(Self.efforts(cell.agent), id: \.self) { e in Text(e.capitalized).tag(Optional(e)) }
                }
                .pickerStyle(.menu)
            }
        }
        .navigationTitle("\(cell.agent.displayName) · \(cell.size.label)")
        .navigationBarTitleDisplayMode(.inline)
        .toolbar {
            ToolbarItem(placement: .confirmationAction) {
                Button("Save") {
                    let m = model.trimmingCharacters(in: .whitespacesAndNewlines)
                    connection.setSize(agent: cell.agent, size: cell.size,
                                       model: m.isEmpty ? "default" : m, effort: effort ?? "default")
                    dismiss()
                }
            }
        }
        .onAppear {
            model = entry.model ?? ""
            effort = entry.effort
        }
    }
}
