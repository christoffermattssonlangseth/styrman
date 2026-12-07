import SwiftUI

struct ResumeSheet: View {
    @Environment(DaemonConnection.self) private var source
    @Environment(Machines.self) private var machines
    @Environment(\.dismiss) private var dismiss
    let session: String
    let agent: AgentKind
    let canStop: Bool

    @State private var sourcePreview: ResumeSourcePreview?
    @State private var targetPreview: ResumeTargetPreview?
    @State private var targetID = ""
    @State private var selectedAgent: AgentKind = .claude
    @State private var path = ""
    @State private var notes = ResumeNotes()
    @State private var error: String?
    @State private var preparing = true
    @State private var checking = false
    @State private var transferring = false
    @State private var result: ResumedSession?
    @State private var sourceNoticeMissing = false
    @State private var stopped = false
    @State private var previewGeneration = UUID()

    private var targets: [DaemonConnection] {
        machines.all.filter { $0 !== source && $0.state == .connected && $0.resumeSupported && $0.credentials != nil }
    }

    private var target: DaemonConnection? { targets.first { $0.credentials?.deviceId == targetID } }
    private var enteredPath: String? {
        let value = path.trimmingCharacters(in: .whitespacesAndNewlines)
        return value.isEmpty ? nil : value
    }

    var body: some View {
        NavigationStack {
            ScrollView {
                VStack(alignment: .leading, spacing: Theme.Spacing.lg) {
                    if let result {
                        finished(result)
                    } else {
                        destination
                        if let sourcePreview {
                            ResumePreviewContent(source: sourcePreview, target: targetPreview, notes: $notes)
                                .disabled(transferring)
                            Button {
                                Task { await transfer() }
                            } label: {
                                Label(transferring ? "Continuing…" : "Continue on \(target?.host ?? "target Mac")",
                                      systemImage: "arrow.right")
                                    .frame(maxWidth: .infinity)
                            }
                            .buttonStyle(StyrmanPrimaryButtonStyle())
                            .disabled(transferring || checking || targetPreview?.path == nil || target == nil || !sourcePreview.canTransfer)
                        } else if preparing {
                            ProgressView("Preparing the checkpoint…")
                        } else {
                            Button("Try again") { Task { await prepare() } }
                                .buttonStyle(StyrmanPrimaryButtonStyle())
                        }
                    }
                    if let error {
                        Label(error, systemImage: "exclamationmark.triangle")
                            .font(.footnote).foregroundStyle(Theme.error)
                            .accessibilityAddTraits(.updatesFrequently)
                    }
                }
                .padding(Theme.Spacing.lg)
                .frame(maxWidth: 700)
                .frame(maxWidth: .infinity)
            }
            .background(Theme.canvas)
            .navigationTitle(result == nil ? "Continue on another Mac" : "Continued")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button(result == nil ? "Cancel" : "Close") { dismiss() }
                        .disabled(transferring)
                }
            }
        }
        .interactiveDismissDisabled(transferring)
        .task {
            selectedAgent = agent == .pty || agent == .unknown ? .claude : agent
            targetID = targets.first?.credentials?.deviceId ?? ""
            await prepare()
        }
        .onChange(of: targetID) {
            targetPreview = nil
            path = ""
            if sourcePreview != nil { Task { await checkTarget() } }
        }
        .onChange(of: path) {
            targetPreview = nil
            previewGeneration = UUID()
            checking = false
        }
    }

    private var destination: some View {
        VStack(alignment: .leading, spacing: Theme.Spacing.md) {
            Text("Destination").font(.headline)
            if targets.isEmpty {
                Text("Connect another Mac that supports continuation.").font(.subheadline)
            } else {
                Picker("Mac", selection: $targetID) {
                    ForEach(targets, id: \.credentials?.deviceId) { mac in
                        Text(mac.host).tag(mac.credentials?.deviceId ?? "")
                    }
                }
                Picker("Agent", selection: $selectedAgent) {
                    ForEach([AgentKind.claude, .codex, .antigravity], id: \.self) { agent in
                        Label(agent.displayName, systemImage: Theme.symbol(for: agent)).tag(agent)
                    }
                }
                .tint(Theme.color(for: selectedAgent))
                TextField("Repository path on the target Mac", text: $path)
                    .textInputAutocapitalization(.never).autocorrectionDisabled()
                    .textFieldStyle(.roundedBorder)
                    .submitLabel(.go)
                    .onSubmit { Task { await checkTarget() } }
                if checking {
                    ProgressView("Checking the target…").font(.footnote)
                } else if sourcePreview != nil && targetPreview == nil {
                    Button("Check target") { Task { await checkTarget() } }
                }
            }
        }
        .padding(Theme.Spacing.md)
        .frame(maxWidth: .infinity, alignment: .leading)
        .styrmanCard()
        .disabled(transferring)
    }

    private func finished(_ result: ResumedSession) -> some View {
        VStack(alignment: .leading, spacing: Theme.Spacing.md) {
            Label("Continued on \(result.host)", systemImage: "checkmark.circle.fill")
                .font(.headline).foregroundStyle(Theme.live)
            Text(result.path).font(Theme.mono).textSelection(.enabled)
            Button("Open new session") {
                machines.open(session: result.session, machine: targetID)
                dismiss()
            }
            .buttonStyle(StyrmanPrimaryButtonStyle())
            if canStop && !stopped && source.state == .connected {
                Button("Stop it on this Mac", role: .destructive) {
                    source.endSession(session)
                    stopped = true
                }
            }
            if sourceNoticeMissing {
                Button("Retry saving the source link") {
                    Task { await recordSource(result) }
                }
            }
        }
        .padding(Theme.Spacing.md)
        .frame(maxWidth: .infinity, alignment: .leading)
        .styrmanCard()
    }

    private func prepare() async {
        preparing = true
        error = nil
        defer { preparing = false }
        do {
            let data = try await source.resumeHTTP(["source", session], method: "POST")
            let preview = try ResumeWire.decode(ResumeSourcePreview.self, data)
            sourcePreview = preview
            notes = preview.manifest.notes
            await checkTarget()
        } catch { self.error = error.localizedDescription }
    }

    private func checkTarget() async {
        guard let sourcePreview, let target else { return }
        let generation = UUID()
        previewGeneration = generation
        checking = true
        error = nil
        defer { if previewGeneration == generation { checking = false } }
        do {
            let body = try ResumeWire.encode(ResumeTargetRequest(manifest: sourcePreview.manifest, path: enteredPath))
            let data = try await target.resumeHTTP(["preview"], method: "POST", body: body)
            guard previewGeneration == generation else { return }
            targetPreview = try ResumeWire.decode(ResumeTargetPreview.self, data)
        } catch {
            if previewGeneration == generation { self.error = error.localizedDescription }
        }
    }

    private func transfer() async {
        guard !transferring, let preview = sourcePreview, preview.canTransfer, let target,
              let path = targetPreview?.path else { return }
        transferring = true
        error = nil
        defer { transferring = false }
        do {
            let data = try await source.resumeHTTP(["checkpoint", preview.manifest.id])
            let checkpoint = try ResumeWire.decode(ResumeCheckpoint.self, data)
            guard checkpoint.payload.manifest.id == preview.manifest.id else {
                throw QuickAnswer.Failure.status(409, "The checkpoint changed. Prepare it again.")
            }
            let body = try ResumeWire.encode(ResumeImport(checkpoint: checkpoint, path: path,
                                                         agent: selectedAgent, notes: notes))
            let response = try await target.resumeHTTP(["import"], method: "POST", body: body)
            let resumed = try ResumeWire.decode(ResumedSession.self, response)
            result = resumed
            await recordSource(resumed)
        } catch { self.error = error.localizedDescription }
    }

    private func recordSource(_ result: ResumedSession) async {
        do {
            let body = try ResumeWire.encode(RecordContinuation(session: session, remoteSession: result.session, host: result.host))
            _ = try await source.resumeHTTP(["continued"], method: "POST", body: body)
            sourceNoticeMissing = false
            error = nil
        } catch {
            sourceNoticeMissing = true
            self.error = "The new session started, but the link could not be saved on this Mac."
        }
    }
}

struct ResumePreviewContent: View {
    let source: ResumeSourcePreview
    let target: ResumeTargetPreview?
    @Binding var notes: ResumeNotes
    @State private var showFiles = true
    @Environment(\.dynamicTypeSize) private var typeSize

    var body: some View {
        VStack(alignment: .leading, spacing: Theme.Spacing.lg) {
            VStack(alignment: .leading, spacing: Theme.Spacing.md) {
                HStack(alignment: .top, spacing: Theme.Spacing.md) {
                    AgentSquareAvatar(agent: source.manifest.agent, size: 40, radius: 11)
                    VStack(alignment: .leading, spacing: 3) {
                        Text(source.manifest.repo).font(.headline)
                        Text(source.manifest.host).font(.subheadline).foregroundStyle(Theme.textSecondary)
                    }
                }
                if let path = target?.path {
                    metadata("Target folder", value: path)
                }
                metadata("New branch", value: target?.branch ?? "styrman/resume-\(source.manifest.id)")
                metadata("Git base", value: String(source.manifest.base.prefix(12)))
                if let branch = source.manifest.branch {
                    metadata("Source branch", value: branch)
                }
                if source.overLimit {
                    Label("This checkpoint exceeds the transfer limit. Reduce the patch or push large commits first.",
                          systemImage: "exclamationmark.triangle")
                        .foregroundStyle(Theme.error)
                }
                ForEach(source.warnings + (target?.warnings ?? []), id: \.self) { warning in
                    Label(warning, systemImage: "exclamationmark.triangle")
                        .font(.footnote).foregroundStyle(Theme.attention)
                }
            }
            .padding(Theme.Spacing.md)
            .frame(maxWidth: .infinity, alignment: .leading)
            .styrmanCard()

            VStack(alignment: .leading, spacing: Theme.Spacing.md) {
                edit("Goal", text: $notes.goal)
                edit("Findings", text: $notes.findings)
                edit("Next step", text: $notes.nextStep)
            }
            .padding(Theme.Spacing.md)
            .styrmanCard()

            VStack(alignment: .leading, spacing: Theme.Spacing.sm) {
                Text("What moves").font(.headline)
                Text("\(source.manifest.files.count) changed · \(source.manifest.unpushed.count) unpushed")
                    .font(.subheadline)
                if !source.manifest.files.isEmpty {
                    DisclosureGroup("Files in the patch", isExpanded: $showFiles) {
                        ForEach(Array(source.manifest.files.enumerated()), id: \.offset) { _, file in
                            VStack(alignment: .leading, spacing: 3) {
                                Text(file.path).font(Theme.mono)
                                if let added = file.added, let removed = file.removed {
                                    HStack {
                                        Text("+\(added)").foregroundStyle(Theme.diffAdded)
                                        Text("−\(removed)").foregroundStyle(Theme.diffRemoved)
                                    }
                                    .font(.caption.monospacedDigit())
                                } else {
                                    Text("Binary change").font(.caption).foregroundStyle(Theme.textSecondary)
                                }
                            }
                            .frame(maxWidth: .infinity, alignment: .leading)
                            .padding(.vertical, 4)
                        }
                    }
                }
                if !source.manifest.unpushed.isEmpty {
                    DisclosureGroup("Unpushed commits") {
                        ForEach(Array(source.manifest.unpushed.enumerated()), id: \.offset) { _, commit in
                            Text(commit).font(Theme.mono).frame(maxWidth: .infinity, alignment: .leading)
                        }
                    }
                }
            }
            .padding(Theme.Spacing.md)
            .frame(maxWidth: .infinity, alignment: .leading)
            .styrmanCard()

            VStack(alignment: .leading, spacing: 6) {
                Text("Stays on the source Mac").font(.headline)
                Text("Conversation history beyond this summary, ignored files and .env, running processes, approvals, and permission rules.")
                    .font(.subheadline).foregroundStyle(Theme.textSecondary)
            }
            .padding(Theme.Spacing.md)
            .frame(maxWidth: .infinity, alignment: .leading)
            .styrmanCard()
        }
    }

    @ViewBuilder private func metadata(_ label: String, value: String) -> some View {
        if typeSize.isAccessibilitySize {
            VStack(alignment: .leading, spacing: 3) {
                Text(label)
                Text(value).font(Theme.mono).foregroundStyle(Theme.textSecondary)
            }
        } else {
            LabeledContent(label) {
                Text(value).font(Theme.mono).multilineTextAlignment(.trailing)
            }
        }
    }

    private func edit(_ label: String, text: Binding<String>) -> some View {
        VStack(alignment: .leading, spacing: 6) {
            Text(label).font(.subheadline.weight(.semibold))
            TextField(label, text: text, axis: .vertical)
                .lineLimit(2...7)
                .textFieldStyle(.roundedBorder)
        }
    }
}
