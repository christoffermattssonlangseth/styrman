import SwiftUI

struct JobsView: View {
    @Environment(Machines.self) private var machines
    @Environment(\.dismiss) private var dismiss
    @State private var workloadMachine: WorkloadDestination?
    var openSession: (String, DaemonConnection) -> Void

    var body: some View {
        NavigationStack {
            List {
                ForEach(machines.all, id: \.credentials?.deviceId) { connection in
                    if machines.several {
                        Section(connection.host) { repos(on: connection) }
                    } else {
                        repos(on: connection)
                    }
                }
            }
            .scrollContentBackground(.hidden)
            .background(Theme.canvas)
            .navigationTitle("Jobs")
            .toolbar {
                let eligible = machines.all.filter(\.workloadSupported)
                if !eligible.isEmpty {
                    ToolbarItem(placement: .primaryAction) {
                        if eligible.count == 1, let connection = eligible.first {
                            Button("Workload", systemImage: "list.bullet.rectangle") {
                                workloadMachine = WorkloadDestination(connection: connection)
                            }
                        } else {
                            Menu("Workload", systemImage: "list.bullet.rectangle") {
                                ForEach(eligible, id: \.credentials?.deviceId) { connection in
                                    Button(connection.host) {
                                        workloadMachine = WorkloadDestination(connection: connection)
                                    }
                                }
                            }
                        }
                    }
                }
                ToolbarItem(placement: .cancellationAction) {
                    Button("Done") { dismiss() }
                }
            }
        }
        .waitingSheet(item: $workloadMachine) { destination in
            WorkloadSheet(connection: destination.connection)
        }
        .onAppear { machines.all.forEach { $0.getJobs() } }
        .macRunSheetSize()
    }

    @ViewBuilder private func repos(on connection: DaemonConnection) -> some View {
        if let snapshot = connection.jobs {
            let paths = Set(snapshot.jobs.map(\.repo) + snapshot.runs.map(\.repo) + snapshot.errors.map(\.repo)
                            + snapshot.pending.map(\.repo))
            ForEach(snapshot.pending) { pending in
                JobsFileBanner(connection: connection, pending: pending)
                    .listRowBackground(Theme.attention.opacity(0.08))
            }
            if paths.isEmpty {
                Text("No recurring jobs").foregroundStyle(Theme.textSecondary)
            }
            ForEach(paths.sorted(), id: \.self) { repo in
                let name = snapshot.jobs.first { $0.repo == repo }?.repoName
                    ?? snapshot.runs.first { $0.repo == repo }?.repoName
                    ?? (repo as NSString).lastPathComponent
                NavigationLink {
                    RepoJobsView(connection: connection, repo: repo, name: name, openSession: openSession)
                } label: {
                    VStack(alignment: .leading, spacing: Theme.Spacing.xs) {
                        Label(name, systemImage: snapshot.pending.contains { $0.repo == repo }
                              ? "exclamationmark.triangle" : "folder")
                            .foregroundStyle(Theme.textPrimary)
                        Text(repo).font(.caption).foregroundStyle(Theme.textSecondary)
                    }
                }
            }
        } else if !connection.jobsSupported {
            Text("This Mac’s Styrman doesn’t support jobs yet.").foregroundStyle(Theme.textSecondary)
        } else if connection.state != .connected {
            Text("Not connected").foregroundStyle(Theme.textSecondary)
        } else {
            ProgressView("Loading jobs")
        }
    }
}

private struct RepoJobsView: View {
    let connection: DaemonConnection
    let repo: String
    let name: String
    let openSession: (String, DaemonConnection) -> Void

    var body: some View {
        List {
            if let snapshot = connection.jobs {
                if let pending = snapshot.pending.first(where: { $0.repo == repo }) {
                    Section {
                        JobsFileBanner(connection: connection, pending: pending, showsErrors: false)
                    }
                    .listRowBackground(Theme.attention.opacity(0.08))
                }
                Section("Jobs") {
                    ForEach(snapshot.errors.filter { $0.repo == repo }, id: \.message) { error in
                        Text(error.message).foregroundStyle(Theme.error)
                    }
                    ForEach(snapshot.jobs.filter { $0.repo == repo }, id: \.name) { job in
                        jobRow(job, runs: snapshot.runs.filter { $0.repo == repo && $0.job == job.name })
                    }
                }
                Section("Recent runs") {
                    let runs = snapshot.runs.filter { $0.repo == repo }
                    if runs.isEmpty {
                        Text("No runs yet").foregroundStyle(Theme.textSecondary)
                    }
                    ForEach(runs) { run in
                        NavigationLink {
                            JobRunView(connection: connection, runId: run.id, initialRun: run, openSession: openSession)
                        } label: {
                            JobRunRow(run: run)
                        }
                    }
                }
            }
        }
        .scrollContentBackground(.hidden)
        .background(Theme.canvas)
        .navigationTitle(name)
        .jobErrorAlert(connection)
    }

    private func jobRow(_ job: JobInfo, runs: [JobRun]) -> some View {
        VStack(alignment: .leading, spacing: Theme.Spacing.xs) {
            Text(job.name).font(.system(.headline, design: .serif)).foregroundStyle(Theme.textPrimary)
            Text(job.triggerLabel).font(.subheadline).foregroundStyle(Theme.textPrimary)
            if job.isWaitingAcceptance {
                Text("Waiting for you to accept the jobs file").foregroundStyle(Theme.attention)
            } else if let next = job.nextRunMs {
                Text("Next run · \(jobDate(next).formatted(date: .abbreviated, time: .shortened))")
            } else if !job.enabled {
                Text("Disabled in jobs.toml")
            } else if job.paused {
                Text("Paused")
            } else if job.watch != nil {
                Text("Next run · When files settle")
            }
            if let outcome = job.lastOutcome {
                let date = job.lastRunMs.map { " · " + jobDate($0).formatted(.relative(presentation: .named)) } ?? ""
                Text("Last run · \(outcome.label)\(date)")
            } else {
                Text("No runs yet")
            }
            if connection.canManageJobs(in: repo) {
                HStack {
                    Button(job.paused ? "Resume" : "Pause") {
                        connection.sendJobAction(.pauseJob(repo: repo, job: job.name, paused: !job.paused), repo: repo)
                    }
                    Button("Run now") {
                        connection.sendJobAction(.runJobNow(repo: repo, job: job.name), repo: repo)
                    }
                    .disabled(job.isWaitingAcceptance || runs.contains { $0.outcome == .running || $0.needsReview })
                }
                .buttonStyle(.bordered)
                .disabled(connection.state != .connected)
                .padding(.top, Theme.Spacing.xs)
            }
        }
        .font(.footnote)
        .foregroundStyle(Theme.textSecondary)
        .padding(.vertical, Theme.Spacing.xs)
    }
}

/// A jobs file waiting to be accepted: what changed, and Accept (owners and approvers).
struct JobsFileBanner: View {
    let connection: DaemonConnection
    let pending: JobsFilePending
    var machine: String?
    /// Off where the screen around it already shows the connection's errors.
    var showsErrors = true
    var inboxCard = false

    var body: some View {
        VStack(alignment: .leading, spacing: Theme.Spacing.sm) {
            if !inboxCard || !Theme.selected.isCode {
                Label(pending.headline, systemImage: "exclamationmark.triangle")
                    .font(.headline)
                    .foregroundStyle(Theme.attention)
            }
            Text([pending.first
                  ? "Nothing in .styrman/jobs.toml runs until you accept it."
                  : "It changed since it was accepted (a pull or an edit). Nothing in it runs until you accept it.",
                  machine].compactMap { $0 }.joined(separator: " · "))
                .font(.footnote)
                .foregroundStyle(Theme.textSecondary)
            if pending.changes.isEmpty {
                Text("Only comments or layout changed.").font(.footnote).foregroundStyle(Theme.textSecondary)
            }
            ForEach(pending.changes, id: \.job) { change in
                VStack(alignment: .leading, spacing: Theme.Spacing.xs) {
                    Text(change.title).font(.subheadline.weight(.semibold)).foregroundStyle(Theme.textPrimary)
                    ForEach(change.details, id: \.self) { line in
                        Text(line).font(.footnote).foregroundStyle(Theme.textSecondary)
                    }
                    if let diff = change.promptDiff {
                        PromptDiff(text: diff)
                    }
                }
            }
            if connection.canManageJobs(in: pending.repo) {
                Button("Accept", systemImage: "checkmark") {
                    connection.sendJobAction(.acceptJobsFile(repo: pending.repo, sha256: pending.sha256),
                                             repo: pending.repo)
                }
                .buttonStyle(.borderedProminent)
                .disabled(connection.state != .connected)
            } else {
                Text("An owner or approver can accept it.").font(.footnote).foregroundStyle(Theme.textSecondary)
            }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
        .modifier(JobErrors(connection: connection, on: showsErrors))
    }
}

private struct JobErrors: ViewModifier {
    let connection: DaemonConnection
    let on: Bool

    func body(content: Content) -> some View {
        if on { content.jobErrorAlert(connection) } else { content }
    }
}

/// A prompt's line diff: "+ " lines added, "- " lines gone, the rest the same.
private struct PromptDiff: View {
    let text: String

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            ForEach(Array(text.components(separatedBy: "\n").enumerated()), id: \.offset) { _, line in
                Text(line.isEmpty ? " " : line)
                    .font(Theme.mono)
                    .foregroundStyle(line.hasPrefix("+ ") ? Theme.diffAdded
                                     : line.hasPrefix("- ") ? Theme.diffRemoved : Theme.textSecondary)
                    .frame(maxWidth: .infinity, alignment: .leading)
            }
        }
        .padding(Theme.Spacing.sm)
        .background(Theme.codeFill, in: RoundedRectangle(cornerRadius: 6))
        .textSelection(.enabled)
    }
}

struct JobRunRow: View {
    let run: JobRun
    var machine: String?
    var inboxCard = false

    var body: some View {
        VStack(alignment: .leading, spacing: Theme.Spacing.xs) {
            if !inboxCard || !Theme.selected.isCode {
                Text(run.rowTitle)
                    .font(.headline)
                    .foregroundStyle(run.outcome == .failed && run.review == nil ? Theme.error : Theme.textPrimary)
            }
            Text([run.repoName, machine, jobDate(run.finishedMs ?? run.startedMs).formatted(.relative(presentation: .named))]
                .compactMap { $0 }.joined(separator: " · "))
                .font(.caption)
                .foregroundStyle(Theme.textSecondary)
        }
        .frame(maxWidth: .infinity, alignment: .leading)
        .contentShape(Rectangle())
    }
}

struct JobRunSheet: View {
    @Environment(\.dismiss) private var dismiss
    let connection: DaemonConnection
    let runId: String
    var initialRun: JobRun? = nil
    let openSession: (String, DaemonConnection) -> Void

    var body: some View {
        NavigationStack {
            JobRunView(connection: connection, runId: runId, initialRun: initialRun, openSession: openSession)
                .toolbar {
                    ToolbarItem(placement: .cancellationAction) {
                        Button("Done") { dismiss() }
                    }
                }
        }
        .macRunSheetSize()
    }
}

struct JobRunView: View {
    let connection: DaemonConnection
    let runId: String
    var initialRun: JobRun? = nil
    let openSession: (String, DaemonConnection) -> Void
    @State private var confirmDiscard = false

    private var run: JobRun? {
        connection.jobReviews[runId]?.run ?? connection.jobs?.runs.first { $0.id == runId } ?? initialRun
    }

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: Theme.Spacing.lg) {
                if let run {
                    content(run)
                } else if !connection.jobsSupported || connection.jobs != nil {
                    ContentUnavailableView("Run unavailable", systemImage: "clock")
                } else if connection.state == .connected || connection.state == .connecting {
                    ProgressView("Loading run")
                } else {
                    ContentUnavailableView("Not connected", systemImage: "clock")
                }
            }
            .padding(Theme.Spacing.lg)
            .frame(maxWidth: Theme.readingWidth, alignment: .leading)
            .frame(maxWidth: .infinity)
        }
        .background(Theme.canvas)
        .navigationTitle(run?.job ?? "Job run")
        .jobErrorAlert(connection)
        .task { if run == nil && connection.jobs == nil { connection.getJobs() } }
    }

    @ViewBuilder private func content(_ run: JobRun) -> some View {
        JobRunRow(run: run)
        if let result = connection.jobReviews[run.id]?.message {
            Text(result).font(.footnote).foregroundStyle(Theme.textSecondary).textSelection(.enabled)
        }
        if let summary = run.summary, !summary.isEmpty {
            ReplyText(raw: summary, selectable: true)
        }
        if let reason = run.reason {
            Text(reason).foregroundStyle(Theme.textSecondary)
        }
        if let checks = run.checks {
            ChecksRow(brief: ChecksBrief(run: run.id, state: checks.state, summary: checks.summary,
                                         startedMs: run.startedMs), sessionId: nil)
                .environment(connection)
        } else if run.finishedMs != nil && run.outcome != .skipped {
            Text("No checks ran").font(.footnote).foregroundStyle(Theme.textSecondary)
        }
        if run.canShowDiff {
            NavigationLink {
                JobDiffView(connection: connection, runId: run.id, agent: AgentKind(rawValue: run.agent) ?? .codex)
            } label: {
                Label("Changes", systemImage: "plusminus")
            }
            .buttonStyle(.bordered)
        }
        if let session = run.session {
            Button("Open session", systemImage: "bubble.left") { openSession(session, connection) }
                .buttonStyle(.bordered)
        }
        if run.needsReview && connection.canManageJobs(in: run.repo) {
            HStack {
                Button("Approve") {
                    connection.sendJobAction(.approveJobRun(run: run.id), repo: run.repo)
                }
                .buttonStyle(.borderedProminent)
                Button("Discard", role: .destructive) { confirmDiscard = true }
                    .buttonStyle(.bordered)
                // After the branch moved (approve says so): measure it again, rerun the checks.
                Button("Recheck") {
                    connection.sendJobAction(.recheckJobRun(run: run.id), repo: run.repo)
                }
                .buttonStyle(.bordered)
            }
            .disabled(connection.state != .connected)
            .confirmationDialog("Discard this run?", isPresented: $confirmDiscard, titleVisibility: .visible) {
                Button("Discard", role: .destructive) {
                    connection.sendJobAction(.discardJobRun(run: run.id), repo: run.repo)
                }
            } message: {
                Text("The Mac will remove the run’s worktree and branch.")
            }
        }
    }
}

private struct JobDiffView: View {
    let connection: DaemonConnection
    let runId: String
    let agent: AgentKind
    @State private var waiting = true
    @State private var attempt = 0

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: Theme.Spacing.md) {
                if let diff = connection.jobRunDiff, diff.run == runId {
                    Text("\(diff.branch) against \(diff.base)").font(.headline)
                    if !diff.stat.isEmpty {
                        Text(diff.stat).font(Theme.mono).textSelection(.enabled)
                    }
                    if diff.truncated {
                        Text("Long diff: only the first part is shown.").font(.footnote)
                    }
                    let files = GitChanges.files(diff.diff)
                    #if os(iOS)
                    ForEach(files, id: \.path) { file in
                        NavigationLink {
                            FileReviewView(file: file, agent: agent, review: .constant(ReviewDraft()), readOnly: true)
                        } label: {
                            HStack {
                                Text(file.path).multilineTextAlignment(.leading)
                                Spacer()
                                DiffCounts(diffs: [file])
                                Image(systemName: "chevron.right").font(.caption)
                            }
                        }
                        .buttonStyle(.plain)
                    }
                    #else
                    DiffPreview(diffs: files, maxLines: 200)
                    #endif
                } else if waiting, connection.state == .connected, connection.jobsSupported {
                    ProgressView("Loading changes")
                } else {
                    Text("Changes unavailable").foregroundStyle(Theme.textSecondary)
                    Button("Retry") { attempt += 1 }
                        .disabled(connection.state != .connected || !connection.jobsSupported)
                }
            }
            .padding(Theme.Spacing.lg)
            .frame(maxWidth: Theme.readingWidth, alignment: .leading)
            .frame(maxWidth: .infinity)
        }
        .background(Theme.canvas)
        .navigationTitle("Changes")
        .jobErrorAlert(connection)
        .task(id: attempt) {
            waiting = true
            connection.getJobRunDiff(runId)
            do {
                try await Task.sleep(for: .seconds(12))
                waiting = false
            } catch {}
        }
    }
}

struct PushedJobSheet: View {
    @Environment(Machines.self) private var machines
    @Environment(\.dismiss) private var dismiss
    let request: Machines.RequestedJob
    let openSession: (String, DaemonConnection) -> Void

    var body: some View {
        if let connection = machines.connection(forJob: request) {
            JobRunSheet(connection: connection, runId: request.id, openSession: openSession)
        } else {
            VStack(spacing: Theme.Spacing.lg) {
                if machines.all.contains(where: { $0.state == .connecting || ($0.state == .connected && $0.jobsSupported && $0.jobs == nil) }) {
                    ProgressView("Loading run")
                } else {
                    ContentUnavailableView("Run unavailable", systemImage: "clock")
                }
                Button("Done") { dismiss() }
            }
            .padding(Theme.Spacing.lg)
            .macRunSheetSize()
        }
    }
}

private func jobDate(_ ms: Int64) -> Date {
    Date(timeIntervalSince1970: Double(ms) / 1000)
}

private extension View {
    func jobErrorAlert(_ connection: DaemonConnection) -> some View {
        alert("Jobs", isPresented: Binding(
            get: { connection.lastError != nil },
            set: { if !$0 { connection.lastError = nil } }
        )) {
            Button("OK") { connection.lastError = nil }
        } message: {
            Text(connection.lastError ?? "")
        }
    }
}

extension View {
    func macRunSheetSize() -> some View {
        #if targetEnvironment(macCatalyst)
        macSheet(width: 650, height: 650)
        #elseif os(macOS)
        frame(minWidth: 460, idealWidth: 620, minHeight: 420, idealHeight: 650)
        #else
        self
        #endif
    }
}


struct SessionBranchBar: View {
    @Environment(DaemonConnection.self) private var connection
    let sessionId: String
    @State private var confirmDiscard = false

    private var result: SessionBranchResult? { connection.branchResults[sessionId] }
    private var branch: SessionBranch? {
        if result?.branch.review != nil { return result?.branch }
        return connection.sessionBranches.first { $0.session == sessionId }
    }

    var body: some View {
        if let branch {
            VStack(alignment: .leading, spacing: 6) {
                Label("Own branch \(branch.branch)", systemImage: "arrow.triangle.branch")
                    .font(.subheadline.weight(.semibold))
                    .textSelection(.enabled)
                if let result {
                    Text(result.message).font(.footnote).foregroundStyle(.secondary)
                } else if let checks = branch.checks {
                    Text(checks.summary).font(.footnote).foregroundStyle(.secondary)
                } else if branch.checked == true {
                    Text("No checks to run").font(.footnote).foregroundStyle(.secondary)
                }
                if let error = connection.branchErrors[sessionId] {
                    Text(error).font(.footnote).foregroundStyle(Theme.error)
                }
                if branch.review == nil, connection.canManageJobs(in: branch.repo) {
                    if connection.pendingBranchActions.contains(sessionId) {
                        ProgressView().controlSize(.small)
                    } else {
                        HStack {
                            Button("Apply to \(branch.base)") {
                                connection.reviewSessionBranch(branch, action: branch.checked == true ? .apply : .recheck)
                            }
                            Button("Check branch") {
                                connection.reviewSessionBranch(branch, action: .recheck)
                            }
                            Button("Discard", role: .destructive) { confirmDiscard = true }
                        }
                        .buttonStyle(.bordered)
                        if branch.checked != true {
                            Text("Applying first ends the session and checks its branch.")
                                .font(.caption).foregroundStyle(.secondary)
                        }
                    }
                }
            }
            .frame(maxWidth: .infinity, alignment: .leading)
            .padding(12)
            .background(Theme.surface)
            .confirmationDialog("Discard \(branch.branch)?", isPresented: $confirmDiscard, titleVisibility: .visible) {
                Button("Discard branch", role: .destructive) {
                    connection.reviewSessionBranch(branch, action: .discard)
                }
            } message: {
                Text("This ends the agent and removes the worktree and branch.")
            }
        }
    }
}
