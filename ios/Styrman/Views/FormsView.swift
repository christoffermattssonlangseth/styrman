import SwiftUI

struct FormsView: View {
    @Environment(Machines.self) private var machines
    @Environment(\.dismiss) private var dismiss
    var openSession: (String, DaemonConnection) -> Void

    var body: some View {
        NavigationStack {
            List {
                ForEach(machines.all, id: \.credentials?.deviceId) { connection in
                    Section(machines.several ? connection.host : "Available forms") {
                        MachineForms(connection: connection, openSession: { openSession($0, connection) })
                    }
                }
            }
            .scrollContentBackground(.hidden)
            .background(Theme.canvas)
            .navigationTitle("Forms")
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button("Done") { dismiss() }
                }
            }
        }
        .macRunSheetSize()
    }
}

private struct MachineForms: View {
    let connection: DaemonConnection
    let openSession: (String) -> Void
    @State private var forms: [SavedRunForm]?
    @State private var error: String?
    @State private var loading = false

    var body: some View {
        Group {
            if connection.state != .connected {
                Text("Not connected").foregroundStyle(Theme.textSecondary)
            } else if let error {
                Text(error).foregroundStyle(Theme.error)
            } else if let forms {
                if forms.isEmpty { Text("No forms available").foregroundStyle(Theme.textSecondary) }
                ForEach(forms) { form in
                    NavigationLink {
                        SavedRunFormView(form: form, connection: connection, openSession: openSession)
                    } label: {
                        VStack(alignment: .leading, spacing: Theme.Spacing.xs) {
                            Text(form.title).font(.system(.headline, design: .serif))
                            Text(form.repoName).font(.subheadline).foregroundStyle(Theme.textSecondary)
                            if !form.description.isEmpty {
                                Text(form.description).font(.footnote).foregroundStyle(Theme.textSecondary)
                            }
                        }
                    }
                }
            } else {
                ProgressView("Loading forms")
            }
            Button("Refresh", systemImage: "arrow.clockwise") {
                Task { await load() }
            }
            .disabled(loading || connection.state != .connected)
        }
        .task(id: connection.state == .connected) {
            if connection.state == .connected { await load() }
        }
    }

    private func load() async {
        loading = true
        defer { loading = false }
        do {
            guard case .list(let forms) = try await connection.formRequest(.list) else {
                throw RunFormError(message: "The Mac returned an unexpected forms response.")
            }
            self.forms = forms
            error = nil
        } catch is CancellationError {
            return
        } catch {
            self.error = error.localizedDescription
        }
    }
}

struct SavedRunFormView: View {
    let form: SavedRunForm
    let connection: DaemonConnection
    let openSession: (String) -> Void
    /// Set when opened from a `styrman://form/…` link: the values it carried.
    var prefill: AppLinkPrefill?
    @State private var values: [String: String]
    @State private var preview: String?
    @State private var draft = ""
    @State private var folderField: RunFormField?
    @State private var busy = false
    @State private var error: String?

    init(form: SavedRunForm, connection: DaemonConnection, prefill: AppLinkPrefill? = nil,
         openSession: @escaping (String) -> Void) {
        self.form = form
        self.connection = connection
        self.openSession = openSession
        self.prefill = prefill
        var initial = form.initialValues
        // Only the form's own fields; the form's own rules check them as usual.
        for field in form.fields { if let v = prefill?.values[field.name] { initial[field.name] = v } }
        _values = State(initialValue: initial)
    }

    var body: some View {
        Form {
            if let prefill {
                Section {
                    Label("Opened from a link", systemImage: "link")
                    LabeledContent("Folder", value: prefill.checkout)
                } footer: {
                    Text("Nothing has run. Check the inputs below, then press Run.")
                }
            }
            Section {
                if !form.description.isEmpty { Text(form.description) }
                LabeledContent("Repository", value: form.repoName)
                LabeledContent("Agent", value: form.agent.displayName)
                LabeledContent("Size", value: form.size.capitalized)
                if form.worktree { Label("Runs in its own worktree", systemImage: "arrow.triangle.branch") }
            }
            if !form.fields.isEmpty {
                Section("Inputs") {
                    ForEach(form.fields) { field in control(field) }
                }
                .disabled(busy)
            }
            Section("Instructions") {
                if let preview {
                    if form.allowEdit {
                        TextEditor(text: $draft)
                            .font(Theme.mono)
                            .frame(minHeight: 140)
                            .accessibilityLabel("Instructions")
                    } else {
                        Text(preview).font(Theme.mono).textSelection(.enabled)
                    }
                } else {
                    if let problem = form.validationError(values) {
                        Text(problem).font(.footnote).foregroundStyle(Theme.textSecondary)
                    }
                    Button("Preview instructions") { perform(.preview(form.reference, inputs: submittedValues)) }
                        .disabled(form.validationError(values) != nil || busy || connection.state != .connected)
                }
                if let error { Text(error).foregroundStyle(Theme.error) }
                Button("Run", systemImage: "play.fill") {
                    let edits = form.allowEdit && draft != preview ? draft : nil
                    perform(.run(form.reference, inputs: submittedValues, instructions: edits))
                }
                .buttonStyle(.borderedProminent)
                .disabled(preview == nil || draft.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
                          || busy || connection.state != .connected)
                if busy { ProgressView() }
            }
            Section {
                NavigationLink("Runs of this form") {
                    FormRunHistory(form: form, connection: connection, openSession: openSession)
                }
            }
        }
        .scrollContentBackground(.hidden)
        .background(Theme.canvas)
        .navigationTitle(form.title)
        .onChange(of: values) { _, _ in
            preview = nil
            draft = ""
            error = nil
        }
        .waitingSheet(item: $folderField) { field in
            NavigationStack {
                List(field.roots ?? [], id: \.self) { path in
                    NavigationLink {
                        FormFolderBrowser(form: form.reference, field: field, path: path, connection: connection) {
                            values[field.name] = $0
                            folderField = nil
                        }
                    } label: {
                        Label(path, systemImage: "folder")
                    }
                }
                .navigationTitle(field.label)
                .toolbar {
                    ToolbarItem(placement: .cancellationAction) {
                        Button("Cancel") { folderField = nil }
                    }
                }
            }
            .macRunSheetSize()
        }
    }

    private var submittedValues: [String: String] {
        values.filter { !$0.value.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty }
    }

    @ViewBuilder private func control(_ field: RunFormField) -> some View {
        let binding = Binding(get: { values[field.name] ?? "" }, set: { values[field.name] = $0 })
        switch field.kind {
        case .text:
            VStack(alignment: .leading) {
                Text(field.label)
                TextField(field.defaultValue ?? "Enter text", text: binding, axis: .vertical)
                    .accessibilityLabel(field.label)
            }
        case .number:
            LabeledContent(field.label) {
                TextField(field.defaultValue ?? "Number", text: binding)
                    .accessibilityLabel(field.label)
            }
        case .choice:
            Picker(field.label, selection: binding) {
                Text(field.defaultValue.map { "Default: \($0)" } ?? "Choose").tag("")
                ForEach(field.choices ?? [], id: \.self) { Text($0).tag($0) }
            }
        case .boolean:
            Toggle(field.label, isOn: Binding(
                get: { (values[field.name] ?? field.defaultValue ?? "false") == "true" },
                set: { binding.wrappedValue = $0 ? "true" : "false" }
            ))
        case .folder:
            Button {
                folderField = field
            } label: {
                LabeledContent(field.label, value: values[field.name] ?? field.defaultValue ?? "Choose folder")
            }
            if (!field.isRequired || field.defaultValue != nil) && values[field.name] != nil {
                Button("Clear \(field.label)") { values.removeValue(forKey: field.name) }
            }
        }
    }

    private func perform(_ request: RunFormRequest) {
        busy = true
        error = nil
        Task {
            defer { busy = false }
            do {
                switch try await connection.formRequest(request) {
                case .preview(let instructions):
                    preview = instructions
                    draft = instructions
                case .started(let session):
                    openSession(session)
                default:
                    throw RunFormError(message: "The Mac returned an unexpected forms response.")
                }
            } catch {
                self.error = error.localizedDescription
            }
        }
    }
}

private struct FormFolderBrowser: View {
    let form: RunFormRef
    let field: RunFormField
    let path: String
    let connection: DaemonConnection
    let choose: (String) -> Void
    @State private var current: String?
    @State private var entries: [FolderEntry] = []
    @State private var error: String?

    var body: some View {
        List {
            if let current {
                Button("Use this folder", systemImage: "checkmark") { choose(current) }
                ForEach(entries) { entry in
                    NavigationLink {
                        FormFolderBrowser(form: form, field: field, path: entry.path, connection: connection, choose: choose)
                    } label: {
                        Label(entry.name, systemImage: "folder")
                    }
                }
            } else if let error {
                Text(error).foregroundStyle(Theme.error)
            } else {
                ProgressView("Loading folders")
            }
        }
        .navigationTitle(URL(fileURLWithPath: path).lastPathComponent)
        .task {
            do {
                guard case .browse(let path, let entries) = try await connection.formRequest(
                    .browse(form, field: field.name, path: path)
                ) else { throw RunFormError(message: "The Mac returned an unexpected folder response.") }
                current = path
                self.entries = entries
            } catch {
                self.error = error.localizedDescription
            }
        }
    }
}

private struct FormRunHistory: View {
    let form: SavedRunForm
    let connection: DaemonConnection
    let openSession: (String) -> Void
    @State private var runs: [SavedFormRun] = []
    @State private var before: UInt64?
    @State private var loading = true
    @State private var error: String?

    var body: some View {
        List {
            if runs.isEmpty && !loading && error == nil { Text("No runs yet").foregroundStyle(Theme.textSecondary) }
            ForEach(runs) { run in
                NavigationLink {
                    Form {
                        FormRunSections(run: run)
                        if connection.session(run.session) != nil {
                            Button("Open session", systemImage: "arrow.up.right") { openSession(run.session) }
                        }
                    }
                    .navigationTitle(run.title)
                } label: {
                    LabeledContent(run.runner, value: run.date.formatted(date: .abbreviated, time: .shortened))
                }
            }
            if let error { Text(error).foregroundStyle(Theme.error) }
            if loading { ProgressView() }
            if let before {
                Button("Load earlier runs") { Task { await load(before) } }.disabled(loading)
            }
        }
        .scrollContentBackground(.hidden)
        .background(Theme.canvas)
        .navigationTitle("Runs of this form")
        .task { if runs.isEmpty { await load(nil) } }
    }

    private func load(_ before: UInt64?) async {
        loading = true
        defer { loading = false }
        do {
            guard case .history(let runs, let cursor) = try await connection.formRequest(
                .history(form.reference, before: before)
            ) else { throw RunFormError(message: "The Mac returned an unexpected history response.") }
            self.runs.append(contentsOf: runs)
            self.before = cursor
            error = nil
        } catch {
            self.error = error.localizedDescription
        }
    }
}

private struct FormRunSections: View {
    let run: SavedFormRun

    var body: some View {
        Section {
            LabeledContent("Run by", value: run.runner)
            LabeledContent("Started", value: run.date.formatted(date: .abbreviated, time: .shortened))
        }
        if !run.inputs.isEmpty {
            Section("Inputs") {
                ForEach(run.inputs.keys.sorted(), id: \.self) { name in
                    LabeledContent(name) { Text(run.inputs[name, default: ""]).textSelection(.enabled) }
                }
            }
        }
        Section("Instructions") {
            Text(run.instructions).font(Theme.mono).textSelection(.enabled)
        }
    }
}

struct SessionFormBanner: View {
    let title: String
    let session: String
    let connection: DaemonConnection
    @State private var showing = false
    @State private var run: SavedFormRun?
    @State private var error: String?

    var body: some View {
        Button {
            showing = true
        } label: {
            Label("Started from form \(title)", systemImage: "list.bullet.rectangle")
                .font(.footnote)
                .frame(maxWidth: .infinity, alignment: .leading)
                .padding(.horizontal, Theme.Spacing.lg)
                .padding(.vertical, Theme.Spacing.sm)
        }
        .buttonStyle(.plain)
        .background(.bar)
        .waitingSheet(isPresented: $showing) {
            NavigationStack {
                Form {
                    if let run {
                        FormRunSections(run: run)
                    } else if let error {
                        Text(error).foregroundStyle(Theme.error)
                    } else {
                        ProgressView("Loading form run")
                    }
                }
                .navigationTitle(title)
                .toolbar {
                    ToolbarItem(placement: .cancellationAction) {
                        Button("Done") { showing = false }
                    }
                }
            }
            .macRunSheetSize()
            .task {
                do {
                    guard case .fromSession(let run?) = try await connection.formRequest(.fromSession(session)) else {
                        throw RunFormError(message: "Form run details are unavailable.")
                    }
                    self.run = run
                    error = nil
                } catch {
                    self.error = error.localizedDescription
                }
            }
        }
    }
}
