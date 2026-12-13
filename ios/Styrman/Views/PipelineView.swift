// Task pipeline: pause switch, running tasks with their worker, queued tasks per
// folder (drag to reorder, swipe to cancel), and finished tasks with results.

import SwiftUI

struct PipelineView: View {
    @Environment(Machines.self) private var machines
    @Environment(\.dismiss) private var dismiss
    @State private var machine: DaemonConnection?
    @State private var showAdd = false
    @State private var editing: PipelineTask?

    private var connection: DaemonConnection { machine ?? machines.current }

    private var machineSelection: Binding<ObjectIdentifier> {
        Binding(
            get: { ObjectIdentifier(connection) },
            set: { id in
                guard let picked = machines.all.first(where: { ObjectIdentifier($0) == id }),
                      picked !== connection else { return }
                machine = picked
                picked.listTasks()
            }
        )
    }

    private var running: [PipelineTask] {
        connection.tasks
            .filter { $0.state == .assigned }
            .sorted { ($0.assignedMs ?? $0.createdMs) > ($1.assignedMs ?? $1.createdMs) }
    }

    /// Queued tasks grouped by folder, each folder ordered by `position`.
    private var queuedByFolder: [(folder: String, tasks: [PipelineTask])] {
        let queued = connection.tasks.filter { $0.state == .queued }
        let grouped = Dictionary(grouping: queued, by: \.folder)
        return grouped.keys.sorted().map { folder in
            let list = (grouped[folder] ?? []).sorted { a, b in
                if a.position != b.position { return a.position < b.position }
                return a.createdMs < b.createdMs
            }
            return (folder: folder, tasks: list)
        }
    }

    private var finished: [PipelineTask] {
        connection.tasks
            .filter(\.isFinished)
            .sorted { ($0.finishedMs ?? $0.createdMs) > ($1.finishedMs ?? $1.createdMs) }
    }

    private var workers: [SessionSummary] {
        connection.sessions.filter { $0.worker && $0.status != .done }
    }

    var body: some View {
        NavigationStack {
            List {
                if machines.several {
                    Section("Machine") {
                        if machines.all.count > 3 {
                            Picker("Machine", selection: machineSelection) { machineOptions }
                                .pickerStyle(.menu)
                        } else {
                            Picker("Machine", selection: machineSelection) { machineOptions }
                                .pickerStyle(.segmented)
                                .listRowBackground(Color.clear)
                        }
                    }
                }

                Section {
                    Toggle("Paused", isOn: Binding(
                        get: { connection.pipelinePaused },
                        set: { connection.setPipelinePaused($0) }
                    ))
                    .disabled(connection.state != .connected)
                } footer: {
                    VStack(alignment: .leading, spacing: 4) {
                        if connection.pipelinePaused {
                            Text("Dispatch is paused on \(machines.several ? connection.host : "your Mac"). Queued tasks wait until you turn this off.")
                        } else if workers.isEmpty {
                            Text("No sessions are marked as workers yet. Turn on “Takes tasks from the pipeline” in a session's ⋯ menu.")
                        } else {
                            Text("\(workers.count) \(workers.count == 1 ? "worker" : "workers") taking queued tasks when free.")
                        }
                        if !connection.usageSupported || connection.usage == nil {
                            Text("Usage limits aren't available here; tasks will run without a quota guard.")
                        }
                    }
                }

                if !running.isEmpty {
                    Section("Running") {
                        ForEach(running) { task in
                            runningRow(task)
                        }
                    }
                }

                if queuedByFolder.isEmpty {
                    if !connection.tasksLoaded && connection.state == .connected {
                        Section("Queue") { ProgressView() }
                    } else {
                        Section("Queue") {
                            Text("No queued tasks")
                                .font(.footnote)
                                .foregroundStyle(.secondary)
                        }
                    }
                } else {
                    ForEach(queuedByFolder, id: \.folder) { group in
                        Section {
                            ForEach(group.tasks) { task in
                                Button {
                                    editing = task
                                } label: {
                                    VStack(alignment: .leading, spacing: 3) {
                                        Text(task.text)
                                            .font(.subheadline)
                                            .foregroundStyle(.primary)
                                            .lineLimit(3)
                                        if machines.several {
                                            Text(connection.host)
                                                .font(.caption2)
                                                .foregroundStyle(.tertiary)
                                        }
                                    }
                                    .padding(.vertical, 2)
                                }
                                .swipeActions(edge: .trailing) {
                                    Button(role: .destructive) {
                                        connection.cancelTask(id: task.id)
                                    } label: {
                                        Label("Cancel", systemImage: "xmark.circle")
                                    }
                                    .tint(.red)
                                }
                            }
                            .onMove { source, destination in
                                reorder(group.tasks, from: source, to: destination)
                            }
                        } header: {
                            HStack(spacing: 6) {
                                Text(group.folder.isEmpty ? "~" : URL(fileURLWithPath: group.folder).lastPathComponent)
                                if machines.several {
                                    Text("· \(connection.host)")
                                        .foregroundStyle(.tertiary)
                                }
                            }
                        }
                    }
                }

                if !finished.isEmpty {
                    Section("Finished") {
                        ForEach(finished) { task in
                            finishedRow(task)
                        }
                    }
                }
            }
            .navigationTitle("Pipeline")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button("Done") { dismiss() }
                        .keyboardShortcut(.cancelAction)
                }
                ToolbarItem(placement: .primaryAction) {
                    Button {
                        showAdd = true
                    } label: {
                        Image(systemName: "plus")
                    }
                    .accessibilityLabel("Add task")
                    .disabled(connection.state != .connected)
                }
            }
            .refreshable { connection.listTasks() }
            .onAppear {
                for c in machines.all where c.state == .connected { c.listTasks() }
            }
            .waitingSheet(isPresented: $showAdd) {
                AddTaskSheet(connection: connection)
            }
            .waitingSheet(item: $editing) { task in
                EditTaskSheet(connection: connection, task: task)
            }
        }
    }

    @ViewBuilder
    private var machineOptions: some View {
        ForEach(machines.all.indices, id: \.self) { i in
            let m = machines.all[i]
            let count = m.tasks.filter { $0.state == .queued || $0.state == .assigned }.count
            Text(count > 0 ? "\(m.host) (\(count))" : m.host).tag(ObjectIdentifier(m))
        }
    }

    @ViewBuilder
    private func runningRow(_ task: PipelineTask) -> some View {
        let worker = task.assignee.flatMap { connection.session($0) }
        Button {
            if let assignee = task.assignee {
                machines.open(session: assignee, machine: connection.credentials?.deviceId)
                dismiss()
            }
        } label: {
            VStack(alignment: .leading, spacing: 4) {
                HStack(spacing: 6) {
                    Text(task.folderName)
                        .font(.caption.weight(.semibold))
                        .foregroundStyle(.secondary)
                    if let worker {
                        Text("·")
                            .foregroundStyle(.tertiary)
                        Label(worker.name ?? worker.agent.displayName, systemImage: Theme.symbol(for: worker.agent))
                            .font(.caption.weight(.medium))
                            .foregroundStyle(Theme.color(for: worker.agent))
                    } else if task.assignee != nil {
                        Text("· Worker")
                            .font(.caption)
                            .foregroundStyle(.secondary)
                    }
                    Spacer()
                    if task.assignee != nil {
                        Image(systemName: "chevron.right")
                            .font(.caption2.weight(.semibold))
                            .foregroundStyle(.tertiary)
                    }
                }
                Text(task.text)
                    .font(.subheadline)
                    .foregroundStyle(.primary)
                    .lineLimit(3)
            }
            .padding(.vertical, 2)
        }
        .disabled(task.assignee == nil)
        .swipeActions(edge: .trailing) {
            Button(role: .destructive) {
                connection.cancelTask(id: task.id)
            } label: {
                Label("Cancel", systemImage: "xmark.circle")
            }
            .tint(.red)
        }
    }

    @ViewBuilder
    private func finishedRow(_ task: PipelineTask) -> some View {
        VStack(alignment: .leading, spacing: 4) {
            HStack(spacing: 6) {
                stateBadge(task.state)
                Text(task.folderName)
                    .font(.caption.weight(.medium))
                    .foregroundStyle(.secondary)
                Spacer()
                if let assignee = task.assignee {
                    Button("Open") {
                        machines.open(session: assignee, machine: connection.credentials?.deviceId)
                        dismiss()
                    }
                    .font(.caption.weight(.medium))
                    .buttonStyle(.borderless)
                }
            }
            Text(task.text)
                .font(.subheadline)
                .lineLimit(2)
            if let result = task.result, !result.isEmpty {
                Text(result)
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .lineLimit(4)
            }
        }
        .padding(.vertical, 2)
        .swipeActions(edge: .trailing) {
            Button {
                connection.requeueTask(id: task.id)
            } label: {
                Label("Requeue", systemImage: "arrow.uturn.backward")
            }
            .tint(Theme.accent)
        }
    }

    @ViewBuilder
    private func stateBadge(_ state: PipelineTask.State) -> some View {
        let (label, color): (String, Color) = switch state {
        case .done: ("Done", Theme.live)
        case .failed: ("Failed", .red)
        case .cancelled: ("Cancelled", .secondary)
        case .assigned: ("Running", Theme.accent)
        case .queued: ("Queued", .secondary)
        case .unknown: ("Unknown", .secondary)
        }
        Text(label)
            .font(.caption2.weight(.semibold))
            .foregroundStyle(color)
            .padding(.horizontal, 6).padding(.vertical, 1)
            .background(color.opacity(0.14), in: Capsule())
    }

    private func reorder(_ tasks: [PipelineTask], from source: IndexSet, to destination: Int) {
        var moved = tasks
        moved.move(fromOffsets: source, toOffset: destination)
        for (index, task) in moved.enumerated() where task.position != index {
            connection.updateTask(id: task.id, position: index)
        }
    }
}

private struct AddTaskSheet: View {
    let connection: DaemonConnection
    @Environment(\.dismiss) private var dismiss
    @State private var folder: String?
    @State private var browsing: String?
    @State private var text = ""

    var body: some View {
        NavigationStack {
            Form {
                FolderPickerSections(connection: connection, folder: $folder, browsing: $browsing)
                Section("Task") {
                    TextField("What should the agent do?", text: $text, axis: .vertical)
                        .lineLimit(3...8)
                }
            }
            #if targetEnvironment(macCatalyst)
            .formStyle(.grouped)
            #endif
            .navigationTitle("Add task")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) { Button("Cancel") { dismiss() } }
                ToolbarItem(placement: .confirmationAction) {
                    Button("Add") {
                        let trimmed = text.trimmingCharacters(in: .whitespacesAndNewlines)
                        guard let folder, !trimmed.isEmpty else { return }
                        connection.addTask(folder: folder, text: trimmed)
                        dismiss()
                    }
                    .disabled(folder == nil || text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty || connection.state != .connected)
                }
            }
            .onAppear { connection.listFolders(nil) }
        }
    }
}

private struct EditTaskSheet: View {
    let connection: DaemonConnection
    let task: PipelineTask
    @Environment(\.dismiss) private var dismiss
    @State private var text: String

    init(connection: DaemonConnection, task: PipelineTask) {
        self.connection = connection
        self.task = task
        _text = State(initialValue: task.text)
    }

    var body: some View {
        NavigationStack {
            Form {
                Section("Folder") {
                    Text(task.folder)
                        .font(.footnote)
                        .foregroundStyle(.secondary)
                }
                Section("Task") {
                    TextEditor(text: $text)
                        .frame(minHeight: 140)
                }
            }
            #if targetEnvironment(macCatalyst)
            .formStyle(.grouped)
            #endif
            .navigationTitle("Edit task")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) { Button("Cancel") { dismiss() } }
                ToolbarItem(placement: .confirmationAction) {
                    Button("Save") {
                        let trimmed = text.trimmingCharacters(in: .whitespacesAndNewlines)
                        guard !trimmed.isEmpty else { return }
                        connection.updateTask(id: task.id, text: trimmed)
                        dismiss()
                    }
                    .disabled(text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty || connection.state != .connected)
                }
            }
        }
    }
}
