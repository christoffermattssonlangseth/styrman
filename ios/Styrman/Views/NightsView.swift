// Night runs: overnight explore and confirm experiments.
// List of runs, calm night-sky tonight timeline, locked plan, morning verdict with
// likely-range interval bars and Apply, and the explore notebook: leads with evidence and
// figures, dead ends, refused actions, and Confirm tonight / Apply / Discard per lead.

import SwiftUI
#if os(macOS)
import AppKit
#endif

@MainActor
private var nightPageBackground: Color {
    #if os(macOS)
    Color(nsColor: .textBackgroundColor)
    #else
    Theme.canvas
    #endif
}

// Keep the touch-friendly phone buttons; use standard desktop controls in Places.
private extension View {
    func nightPrimaryButton() -> some View {
        #if os(macOS)
        buttonStyle(.borderedProminent)
        #else
        buttonStyle(StyrmanPrimaryButtonStyle())
        #endif
    }

    func nightSecondaryButton() -> some View {
        #if os(macOS)
        buttonStyle(.bordered)
        #else
        buttonStyle(StyrmanSecondaryButtonStyle())
        #endif
    }

    func nightDestructiveButton() -> some View {
        #if os(macOS)
        buttonStyle(.bordered).tint(Theme.error)
        #else
        buttonStyle(StyrmanDestructiveButtonStyle())
        #endif
    }
}

/// A night run paired with the Mac it lives on.
struct MachineNight: Identifiable, Hashable {
    let night: NightSummary
    let machine: String
    var id: String { "\(machine)/\(night.id)" }
}

enum NightDetailTab: String, CaseIterable, Identifiable {
    case tonight
    case verdict
    case notebook
    case plan

    var id: String { rawValue }

    var label: String {
        switch self {
        case .tonight: "Tonight"
        case .verdict: "Verdict"
        case .notebook: "Notebook"
        case .plan: "Plan"
        }
    }

    static func available(for d: NightDetail) -> [NightDetailTab] {
        if d.kind == .explore {
            var out: [NightDetailTab] = []
            if d.notebook != nil { out.append(.notebook) }
            out.append(.tonight)
            out.append(.plan)
            return out
        } else {
            var out: [NightDetailTab] = [.tonight]
            if d.variants.contains(where: { !$0.isBaseline && ($0.verdict != nil || $0.primary != nil) }) || d.reportResultId != nil {
                out.append(.verdict)
            }
            out.append(.plan)
            return out
        }
    }

    static func preferred(for d: NightDetail, initialTab: NightDetailTab? = nil) -> NightDetailTab {
        let availableTabs = available(for: d)
        if let initialTab, availableTabs.contains(initialTab) {
            return initialTab
        }
        if d.kind == .explore, d.notebook != nil {
            return .notebook
        } else if d.state == .reported, availableTabs.contains(.verdict) {
            return .verdict
        } else if d.state == .planned || d.state == .locked {
            return .plan
        } else {
            return .tonight
        }
    }
}

struct NightsView: View {
    @Environment(Machines.self) private var machines
    #if os(macOS)
    @Binding var path: NavigationPath
    #else
    @Environment(\.dismiss) private var dismiss
    #endif
    /// Fixture runs for snapshots (skips network).
    var fixture: [NightDetail]? = nil

    @State private var loaded: [String: [NightSummary]] = [:]
    @State private var fixtureDetails: [String: NightDetail] = [:]
    @State private var failures: [String: String] = [:]
    @State private var loading = true

    private var connected: [DaemonConnection] { machines.all.filter { $0.state == .connected } }

    var body: some View {
        #if os(macOS)
        NavigationStack(path: $path) {
            root
        }
        #else
        NavigationStack {
            root
        }
        #endif
    }

    private var root: some View {
        content
            .navigationTitle("Night runs")
            #if os(macOS)
            .toolbar {
                ToolbarItem(placement: .primaryAction) {
                    Button { Task { await load() } } label: {
                        Label("Refresh night runs", systemImage: "arrow.clockwise")
                    }
                    .disabled(loading || fixture != nil)
                }
            }
            #else
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button("Close") { dismiss() }
                        .keyboardShortcut(.cancelAction)
                }
            }
            #endif
            .navigationDestination(for: MachineNight.self) { item in
                if let c = connection(item.machine) {
                    NightDetailView(
                        id: item.night.id,
                        title: item.night.title,
                        fixture: fixtureDetails[item.night.id]
                    )
                    .environment(c)
                } else {
                    #if os(macOS)
                    ContentUnavailableView("Mac not connected", systemImage: "moon.zzz",
                                           description: Text("Reconnect to the Mac that owns this run."))
                    #else
                    EmptyView()
                    #endif
                }
            }
            #if os(macOS)
            // A push may leave the root mounted on macOS. Include path emptiness
            // so returning to the list reloads it even if connections haven't changed.
            .task(id: path.isEmpty ? connected.map { key($0) } : nil) {
                if path.isEmpty { await loadInitial() }
            }
            #else
            .task {
                await loadInitial()
            }
            #endif
            .refreshable { await load() }
    }

    private func loadInitial() async {
        if let fixture, let c = connected.first {
            let k = key(c)
            loaded[k] = fixture.map(\.summary)
            fixtureDetails = Dictionary(uniqueKeysWithValues: fixture.map { ($0.id, $0) })
            loading = false
        } else {
            await load()
        }
    }

    @ViewBuilder
    private var content: some View {
        let all = connected
            .flatMap { c in (loaded[key(c)] ?? []).map { MachineNight(night: $0, machine: key(c)) } }
            .sorted { $0.night.sortTimestampMs > $1.night.sortTimestampMs }

        if loading && all.isEmpty {
            ProgressView("Loading night runs…")
                .foregroundStyle(Theme.textSecondary)
                .frame(maxWidth: .infinity, maxHeight: .infinity)
                .background(nightPageBackground)
        } else if all.isEmpty {
            ContentUnavailableView {
                #if os(macOS)
                Label(connected.isEmpty ? "Not connected" : "No night runs yet", systemImage: "moon.stars")
                #else
                Label("No night runs yet", systemImage: "moon.stars")
                #endif
            } description: {
                #if os(macOS)
                if connected.isEmpty {
                    Text("Connect to a Mac to see its night runs.")
                } else {
                    emptyDescription
                }
                #else
                emptyDescription
                #endif
            }
            .background(nightPageBackground)
        } else {
            ScrollView {
                VStack(spacing: Theme.Spacing.md) {
                    ForEach(all) { item in
                        NavigationLink(value: item) {
                            NightListCard(night: item.night, showMachine: connected.count > 1)
                        }
                        .buttonStyle(.plain)
                    }
                    ForEach(failures.sorted(by: { $0.key < $1.key }), id: \.key) { _, message in
                        Text(message)
                            .font(.footnote)
                            .foregroundStyle(Theme.textSecondary)
                            .frame(maxWidth: .infinity, alignment: .leading)
                    }
                }
                .padding(Theme.Spacing.lg)
                .frame(maxWidth: 720)
                .frame(maxWidth: .infinity)
            }
            .background(nightPageBackground)
        }
    }

    private var emptyDescription: Text {
        Text(failures.values.first ?? "Start an overnight experiment with `styr night new` on your Mac. Explore wide one night, confirm a winner the next.")
    }

    private func key(_ c: DaemonConnection) -> String { c.credentials?.deviceId ?? c.host }
    private func connection(_ k: String) -> DaemonConnection? { connected.first { key($0) == k } }

    private func load() async {
        loading = true
        defer { loading = false }
        #if os(macOS)
        let keys = Set(connected.map { key($0) })
        loaded = loaded.filter { keys.contains($0.key) }
        failures = failures.filter { keys.contains($0.key) }
        #endif
        for c in connected {
            let k = key(c)
            do {
                let nights = try await c.nights()
                #if os(macOS)
                guard !Task.isCancelled else { return }
                #endif
                loaded[k] = nights
                failures[k] = nil
            } catch {
                #if os(macOS)
                guard !Task.isCancelled else { return }
                #endif
                failures[k] = connected.count > 1 ? "\(c.host): \(error.localizedDescription)" : error.localizedDescription
            }
        }
    }
}

// MARK: - List Card

private struct NightListCard: View {
    let night: NightSummary
    let showMachine: Bool
    @Environment(\.colorScheme) private var scheme

    private var accentBar: Color? {
        if night.state == .failed { return Theme.error }
        if !night.winningVariants.isEmpty { return Theme.live }
        if night.state.isRunning { return Theme.attention }
        return nil
    }

    var body: some View {
        VStack(alignment: .leading, spacing: Theme.Spacing.sm) {
            HStack(alignment: .top, spacing: Theme.Spacing.md) {
                Image(systemName: night.kind == .confirm ? "moon.stars.fill" : "binoculars.fill")
                    .font(.body.weight(.semibold))
                    .foregroundStyle(night.kind == .confirm ? Theme.textPrimary : Theme.textSecondary)
                    .frame(width: 34, height: 34)
                    .background(Theme.bubble, in: RoundedRectangle(cornerRadius: 9, style: .continuous))

                VStack(alignment: .leading, spacing: 3) {
                    HStack(alignment: .firstTextBaseline, spacing: 6) {
                        Text(night.title)
                            .font(.headline.weight(.semibold))
                            .foregroundStyle(Theme.textPrimary)
                            .lineLimit(2)
                        Spacer(minLength: 4)
                        NightStatePill(state: night.state)
                        #if os(macOS)
                        Image(systemName: "chevron.right")
                            .font(.caption.weight(.semibold))
                            .foregroundStyle(.secondary)
                            .accessibilityHidden(true)
                        #endif
                    }

                    HStack(spacing: 5) {
                        Text(night.kind.label)
                        Text("·").foregroundStyle(.tertiary)
                        Text(night.folderName)
                        if showMachine, !night.machine.isEmpty {
                            Text("·").foregroundStyle(.tertiary)
                            Text(night.machine)
                        }
                    }
                    .font(.caption)
                    .foregroundStyle(Theme.textSecondary)
                    .lineLimit(1)
                }
            }

            if let verdict = night.headlineVerdict {
                HStack(spacing: 6) {
                    if !night.winningVariants.isEmpty {
                        Image(systemName: "checkmark.seal.fill")
                            .font(.caption)
                            .foregroundStyle(Theme.live)
                    } else if night.kind == .explore {
                        Image(systemName: "lightbulb.fill")
                            .font(.caption)
                            .foregroundStyle(Theme.attention)
                    }
                    Text(verdict)
                        .font(.subheadline.weight(.medium))
                        .foregroundStyle(!night.winningVariants.isEmpty ? Theme.live : Theme.textPrimary)
                    Spacer()
                    if let done = progressSummary {
                        Text(done)
                            .font(.caption.monospacedDigit())
                            .foregroundStyle(Theme.textSecondary)
                    }
                }
                .padding(.top, 2)
            } else if let progress = progressSummary {
                Text(progress)
                    .font(.caption.monospacedDigit())
                    .foregroundStyle(Theme.textSecondary)
            }
        }
        .padding(Theme.Spacing.md)
        .frame(maxWidth: .infinity, alignment: .leading)
        #if os(macOS)
        .styrmanCard(accentBar: accentBar, radius: Theme.Radius.control)
        #else
        .styrmanCard(accentBar: accentBar)
        #endif
    }

    private var progressSummary: String? {
        let active = night.variants.filter { !$0.isDisqualified }
        guard !active.isEmpty else { return nil }
        let total = active.reduce(0) { $0 + $1.tasksTotal }
        let done = active.reduce(0) { $0 + $1.tasksDone }
        guard total > 0 else { return nil }
        let pct = Int((Double(done) / Double(total) * 100).rounded())
        return "\(pct)% · \(active.count) \(active.count == 1 ? "variant" : "variants")"
    }
}

struct NightStatePill: View {
    let state: NightState
    @Environment(\.colorScheme) private var scheme

    private var tint: Color {
        switch state {
        case .reported: Theme.live
        case .failed: Theme.error
        case .building, .frozen, .evaluating, .analysing: Theme.attention
        case .planned, .locked, .stopped: Theme.textSecondary
        }
    }

    var body: some View {
        HStack(spacing: 4) {
            Circle()
                .fill(tint)
                .frame(width: 6, height: 6)
            Text(state.label)
                .font(.caption2.weight(.semibold))
                .foregroundStyle(tint)
                .lineLimit(1)
        }
        .padding(.horizontal, 8)
        .padding(.vertical, 3)
        .background(tint.opacity(scheme == .dark ? 0.2 : 0.12), in: Capsule())
        .fixedSize()
    }
}

// MARK: - Detail View

struct NightDetailView: View {
    @Environment(DaemonConnection.self) private var connection
    @Environment(\.dynamicTypeSize) private var dynamicTypeSize
    let id: String
    let title: String
    var fixture: NightDetail? = nil
    /// Fixed "now" timestamp for deterministic snapshot rendering.
    var fixtureNow: Date? = nil
    var initialTab: NightDetailTab? = nil

    @State private var detail: NightDetail?
    @State private var loading = true
    @State private var error: String?
    @State private var actionBusy = false
    @State private var tab: NightDetailTab = .tonight

    @State private var applyCandidate: NightVariant?
    @State private var appliedBranch: String?
    @State private var draftConfirm: NightConfirmResponse?
    @State private var leadCandidate: NightLeadIntent?
    @State private var leadMessage: String?
    @State private var openResultId: String?

    private var availableTabs: [NightDetailTab] {
        detail.map { NightDetailTab.available(for: $0) } ?? [.tonight, .plan]
    }

    var body: some View {
        Group {
            if loading && detail == nil {
                ProgressView("Loading night run…")
                    .foregroundStyle(Theme.textSecondary)
                    .frame(maxWidth: .infinity, maxHeight: .infinity)
                    .background(nightPageBackground)
            } else if let d = detail {
                ScrollView {
                    VStack(alignment: .leading, spacing: Theme.Spacing.lg) {
                        #if os(macOS)
                        Text(d.title)
                            .font(.title2.weight(.semibold))
                            .foregroundStyle(Theme.textPrimary)
                            .textSelection(.enabled)
                            .accessibilityAddTraits(.isHeader)
                        #endif
                        headerSummary(d)

                        if availableTabs.count > 1 {
                            Picker("Section", selection: $tab) {
                                ForEach(availableTabs) { t in
                                    Text(t.label).tag(t)
                                }
                            }
                            .pickerStyle(.segmented)
                        }

                        if let error {
                            Label(error, systemImage: "exclamationmark.triangle.fill")
                                .font(.footnote)
                                .foregroundStyle(Theme.error)
                                .padding(Theme.Spacing.md)
                                .frame(maxWidth: .infinity, alignment: .leading)
                                .styrmanCard(accentBar: Theme.error)
                        }

                        if let leadMessage {
                            Text(leadMessage)
                                .font(.footnote)
                                .foregroundStyle(Theme.textPrimary)
                                .fixedSize(horizontal: false, vertical: true)
                                .padding(Theme.Spacing.md)
                                .frame(maxWidth: .infinity, alignment: .leading)
                                .styrmanCard(accentBar: Theme.live)
                        }

                        if let appliedBranch {
                            HStack(spacing: Theme.Spacing.sm) {
                                Image(systemName: "checkmark.circle.fill")
                                    .foregroundStyle(Theme.live)
                                VStack(alignment: .leading, spacing: 2) {
                                    Text("Review branch created")
                                        .font(.subheadline.weight(.semibold))
                                        .foregroundStyle(Theme.textPrimary)
                                    Text(appliedBranch)
                                        .font(.system(.caption, design: .monospaced))
                                        .foregroundStyle(Theme.textSecondary)
                                        .textSelection(.enabled)
                                    Text("styr review \(appliedBranch)")
                                        .font(.system(.caption, design: .monospaced))
                                        .foregroundStyle(Theme.textSecondary)
                                        .textSelection(.enabled)
                                }
                                Spacer()
                            }
                            .padding(Theme.Spacing.md)
                            .styrmanCard(accentBar: Theme.live)
                        }

                        switch tab {
                        case .tonight:
                            NightSkyTimeline(detail: d, now: fixtureNow ?? .now)
                        case .verdict:
                            NightVerdictSection(
                                detail: d,
                                busy: actionBusy,
                                onOpenReport: { rid in openResultId = rid },
                                onApply: { v in applyCandidate = v }
                            )
                        case .notebook:
                            if let nb = d.notebook {
                                NightNotebookSection(
                                    notebook: nb,
                                    busy: actionBusy,
                                    onOpenResult: { rid in openResultId = rid },
                                    onLead: { intent in
                                        if case .confirm(let idx) = intent {
                                            Task { await confirmLead(idx) }
                                        } else {
                                            leadCandidate = intent
                                        }
                                    }
                                )
                            }
                        case .plan:
                            NightPlanSection(
                                detail: d,
                                busy: actionBusy,
                                onLock: { Task { await runAction { try await connection.lockNight(id) } } },
                                onStart: { Task { await runAction { try await connection.startNight(id) } } },
                                onStop: { Task { await runAction { try await connection.stopNight(id) } } }
                            )
                        }
                    }
                    .padding(Theme.Spacing.lg)
                    .frame(maxWidth: 760)
                    .frame(maxWidth: .infinity)
                }
                .background(nightPageBackground)
            } else {
                ContentUnavailableView(
                    "Couldn't load night run",
                    systemImage: "moon.zzz",
                    description: Text(error ?? "Try again in a moment.")
                )
                .background(nightPageBackground)
            }
        }
        .navigationTitle(detail?.title ?? title)
        #if os(macOS)
        .toolbar {
            ToolbarItem(placement: .primaryAction) {
                Button { Task { await reload() } } label: {
                    Label("Refresh night run", systemImage: "arrow.clockwise")
                }
                .disabled(loading || actionBusy || fixture != nil)
            }
        }
        #else
        .navigationBarTitleDisplayMode(.inline)
        #endif
        .navigationDestination(item: $openResultId) { rid in
            ResultDetailView(id: rid, title: "Report")
                .environment(connection)
        }
        .confirmationDialog(
            applyCandidate.map { "Apply \($0.name) to a new branch?" } ?? "Apply variant?",
            isPresented: Binding(
                get: { applyCandidate != nil },
                set: { if !$0 { applyCandidate = nil } }
            ),
            titleVisibility: .visible,
            presenting: applyCandidate
        ) { variant in
            Button("Create review branch for \(variant.name)") {
                Task { await apply(variant) }
            }
            Button("Cancel", role: .cancel) { applyCandidate = nil }
        } message: { variant in
            Text("Creates a new branch with variant \(variant.name)'s changes for you to review. Nothing is merged on its own.")
        }
        .confirmationDialog(
            leadDialogTitle,
            isPresented: Binding(
                get: { leadCandidate != nil },
                set: { if !$0 { leadCandidate = nil } }
            ),
            titleVisibility: .visible,
            presenting: leadCandidate
        ) { intent in
            switch intent {
            case .apply:
                Button("Apply") { Task { await act(intent) } }
            default:
                Button("Discard", role: .destructive) { Task { await act(intent) } }
            }
            Button("Cancel", role: .cancel) { leadCandidate = nil }
        } message: { intent in
            switch intent {
            case .apply:
                Text("Applies the lead's branch like an own-branch session: only onto a clean, checked-out base, and failing checks stop the first try. Applying an idea's branch marks the idea done.")
            default:
                Text("Removes the branch and its worktree on the Mac.")
            }
        }
        .waitingSheet(item: $draftConfirm) { draft in
            NightDraftPlanSheet(draft: draft)
                #if os(macOS)
                .frame(minWidth: 480, idealWidth: 560, minHeight: 420, idealHeight: 520)
                #else
                .macSheet(width: 560, height: 520)
                #endif
        }
        .task {
            if let fixture {
                detail = fixture
                loading = false
                pickDefaultTab(for: fixture)
            } else {
                await reload()
            }
        }
        .refreshable { await reload() }
    }

    @ViewBuilder
    private func headerSummary(_ d: NightDetail) -> some View {
        let meta = [d.kind.label, d.folderName, d.machine].filter { !$0.isEmpty }.joined(separator: " · ")
        if dynamicTypeSize.isAccessibilitySize {
            VStack(alignment: .leading, spacing: 6) {
                NightStatePill(state: d.state)
                Text(meta)
                    .font(.caption.weight(.medium))
                    .foregroundStyle(Theme.textSecondary)
                    .fixedSize(horizontal: false, vertical: true)
            }
            .frame(maxWidth: .infinity, alignment: .leading)
        } else {
            HStack(alignment: .center, spacing: Theme.Spacing.sm) {
                NightStatePill(state: d.state)
                Text(meta)
                    .font(.caption.weight(.medium))
                    .foregroundStyle(Theme.textSecondary)
                    .lineLimit(1)
                Spacer(minLength: 0)
            }
        }
    }

    private func pickDefaultTab(for d: NightDetail) {
        tab = NightDetailTab.preferred(for: d, initialTab: initialTab)
    }

    private func reload() async {
        loading = true
        error = nil
        defer { loading = false }
        do {
            let loaded = try await connection.night(id)
            detail = loaded
            pickDefaultTab(for: loaded)
        } catch {
            self.error = error.localizedDescription
        }
    }

    private func runAction(_ work: () async throws -> NightDetail) async {
        actionBusy = true
        error = nil
        defer { actionBusy = false }
        do {
            detail = try await work()
        } catch {
            self.error = error.localizedDescription
        }
    }

    private func apply(_ variant: NightVariant) async {
        actionBusy = true
        error = nil
        defer { actionBusy = false; applyCandidate = nil }
        do {
            let resp = try await connection.applyNight(id, variant: variant.name)
            appliedBranch = resp.branch
        } catch {
            self.error = error.localizedDescription
        }
    }

    private var leadDialogTitle: String {
        switch leadCandidate {
        case .apply(let i): "Apply lead \(i + 1)?"
        case .discard(let i): "Discard lead \(i + 1)?"
        case .discardDeadEnd: "Discard this dead end's branch?"
        default: "Lead"
        }
    }

    private func act(_ intent: NightLeadIntent) async {
        actionBusy = true
        error = nil
        leadMessage = nil
        defer { actionBusy = false; leadCandidate = nil }
        do {
            let r: NightLeadResult
            switch intent {
            case .apply(let i):
                r = try await connection.actOnNightLead(id, lead: i, action: .apply)
            case .discard(let i):
                r = try await connection.actOnNightLead(id, lead: i, action: .discard)
            case .discardDeadEnd(let i):
                r = try await connection.actOnNightLead(id, lead: i, action: .discard, deadEnd: true)
            case .confirm:
                return
            }
            detail = r.night
            leadMessage = r.message
        } catch {
            self.error = error.localizedDescription
        }
    }

    private func confirmLead(_ index: Int) async {
        actionBusy = true
        error = nil
        defer { actionBusy = false }
        do {
            draftConfirm = try await connection.confirmNightLead(id, lead: index)
        } catch {
            self.error = error.localizedDescription
        }
    }
}

extension NightConfirmResponse: Identifiable {
    var id: String { name }
}

// MARK: - Tonight View (Night Sky Timeline)

struct NightSkyTimeline: View {
    let detail: NightDetail
    let now: Date
    @Environment(\.colorScheme) private var scheme
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @Environment(\.dynamicTypeSize) private var dynamicTypeSize

    private static let timeFormatter: DateFormatter = {
        let f = DateFormatter()
        f.dateFormat = "HH:mm"
        return f
    }()

    private var startDate: Date? { detail.startAtMs.map { Date(timeIntervalSince1970: TimeInterval($0) / 1000) } }
    private var stopDate: Date? { detail.stopAtMs.map { Date(timeIntervalSince1970: TimeInterval($0) / 1000) } }

    /// Fraction of the night elapsed (0...1), or nil if no window is set.
    private var nowFraction: Double? {
        guard let start = detail.startAtMs, let stop = detail.stopAtMs, stop > start else { return nil }
        let nowMs = Int64(now.timeIntervalSince1970 * 1000)
        return min(max(Double(nowMs - start) / Double(stop - start), 0), 1)
    }

    var body: some View {
        VStack(alignment: .leading, spacing: Theme.Spacing.md) {
            skyBand

            if !detail.attempts.isEmpty {
                VStack(alignment: .leading, spacing: Theme.Spacing.md) {
                    Text("Attempts")
                        .font(.subheadline.weight(.semibold))
                        .foregroundStyle(Theme.textPrimary)

                    ForEach(detail.attempts) { attempt in
                        attemptRow(attempt)
                    }
                }
                .padding(Theme.Spacing.md)
                .styrmanCard()
            }

            if !detail.variants.isEmpty {
                VStack(alignment: .leading, spacing: Theme.Spacing.md) {
                    Text("Variants")
                        .font(.subheadline.weight(.semibold))
                        .foregroundStyle(Theme.textPrimary)

                    ForEach(detail.variants) { variant in
                        variantProgressRow(variant)
                    }
                }
                .padding(Theme.Spacing.md)
                .styrmanCard()
            }

            if !detail.stages.isEmpty {
                stagesCard
            }
        }
    }

    /// Calm dusk → midnight → dawn gradient band with moon, subtle stars, and "now" marker.
    private var skyBand: some View {
        VStack(spacing: 0) {
            GeometryReader { geo in
                let w = max(geo.size.width, 1)
                let h = geo.size.height
                ZStack(alignment: .topLeading) {
                    // Dusk -> deep night -> dawn gradient
                    LinearGradient(
                        stops: [
                            .init(color: Color(red: 0.25, green: 0.24, blue: 0.42), location: 0.0),
                            .init(color: Color(red: 0.11, green: 0.13, blue: 0.25), location: 0.28),
                            .init(color: Color(red: 0.07, green: 0.09, blue: 0.18), location: 0.55),
                            .init(color: Color(red: 0.16, green: 0.19, blue: 0.34), location: 0.80),
                            .init(color: Color(red: 0.45, green: 0.34, blue: 0.36), location: 1.0),
                        ],
                        startPoint: .leading,
                        endPoint: .trailing
                    )

                    // Subtle deterministic starfield (completely static when Reduce Motion is on)
                    Canvas { ctx, size in
                        let stars: [(CGFloat, CGFloat, CGFloat, Double)] = [
                            (0.18, 0.28, 1.5, 0.55), (0.27, 0.56, 1.2, 0.40),
                            (0.35, 0.22, 1.8, 0.65), (0.44, 0.64, 1.3, 0.45),
                            (0.58, 0.30, 1.6, 0.60), (0.66, 0.58, 1.2, 0.40),
                            (0.74, 0.24, 1.5, 0.50), (0.82, 0.48, 1.1, 0.35),
                        ]
                        for (sx, sy, r, alpha) in stars {
                            let pt = CGPoint(x: size.width * sx, y: size.height * sy)
                            let rect = CGRect(x: pt.x - r, y: pt.y - r, width: r * 2, height: r * 2)
                            ctx.fill(Path(ellipseIn: rect), with: .color(.white.opacity(alpha)))
                        }
                    }

                    // Moon positioned gently in the middle-right sky
                    Image(systemName: "moon.fill")
                        .font(.system(size: Theme.fixed(18)))
                        .foregroundStyle(Color(red: 0.98, green: 0.93, blue: 0.76))
                        .shadow(color: reduceMotion ? .clear : Color(red: 0.98, green: 0.93, blue: 0.76).opacity(0.35), radius: 6)
                        .position(x: w * 0.52, y: h * 0.34)
                        .accessibilityHidden(true)

                    // "Now" marker
                    if let frac = nowFraction {
                        let x = max(16, min(w - 16, w * frac))
                        Rectangle()
                            .fill(Color(red: 1.0, green: 0.85, blue: 0.55).opacity(0.9))
                            .frame(width: 2, height: h)
                            .position(x: x, y: h / 2)

                        Text("Now · \(Self.timeFormatter.string(from: now))")
                            .font(.caption2.weight(.semibold).monospacedDigit())
                            .foregroundStyle(Color(red: 0.11, green: 0.12, blue: 0.18))
                            .padding(.horizontal, 7)
                            .padding(.vertical, 2)
                            .background(Color(red: 1.0, green: 0.88, blue: 0.62), in: Capsule())
                            .position(x: max(48, min(w - 48, x)), y: h - 18)
                    }
                }
            }
            .frame(height: 108)

            // Start / window / stop labels
            Group {
                if dynamicTypeSize.isAccessibilitySize {
                    VStack(alignment: .leading, spacing: 4) {
                        Text(detail.state.label)
                            .font(.caption.weight(.semibold))
                            .foregroundStyle(Theme.textPrimary)
                        HStack {
                            Label(startDate.map { Self.timeFormatter.string(from: $0) } ?? "Start", systemImage: "sunset")
                            Spacer()
                            Label(stopDate.map { Self.timeFormatter.string(from: $0) } ?? "Stop", systemImage: "sunrise")
                        }
                        .font(.caption.monospacedDigit())
                        .foregroundStyle(Theme.textSecondary)
                    }
                } else {
                    HStack {
                        Label(startDate.map { Self.timeFormatter.string(from: $0) } ?? "Start", systemImage: "sunset")
                            .font(.caption.monospacedDigit())
                            .foregroundStyle(Theme.textSecondary)
                        Spacer()
                        Text(detail.state.label)
                            .font(.caption.weight(.semibold))
                            .foregroundStyle(Theme.textPrimary)
                        Spacer()
                        Label(stopDate.map { Self.timeFormatter.string(from: $0) } ?? "Stop", systemImage: "sunrise")
                            .font(.caption.monospacedDigit())
                            .foregroundStyle(Theme.textSecondary)
                    }
                }
            }
            .padding(.horizontal, Theme.Spacing.md)
            .padding(.vertical, Theme.Spacing.sm)
            .background(Theme.surface)
        }
        .styrmanCard()
        .accessibilityElement(children: .combine)
        .accessibilityLabel("Night timeline, \(detail.state.label)")
    }

    private func attemptRow(_ a: NightAttempt) -> some View {
        let fill: Color = a.isLead ? Theme.live
            : a.outcome == "dead_end" || a.state == "skipped" || a.state == "failed" ? Theme.textSecondary
            : Theme.attention
        let status = a.outcomeLabel ?? a.state
        return VStack(alignment: .leading, spacing: 5) {
            HStack(alignment: .firstTextBaseline, spacing: 6) {
                Text(a.agent.displayName)
                    .font(.subheadline.weight(.semibold))
                    .foregroundStyle(Theme.textPrimary)
                Text(a.ideaNumber.map { "idea \($0): \(a.title)" } ?? a.title)
                    .font(.subheadline)
                    .foregroundStyle(Theme.textSecondary)
                    .lineLimit(1)
                Spacer(minLength: 0)
                Text(a.isRunning ? "\(Int((a.progress * Double(a.minutes)).rounded())) / \(a.minutes) min" : status)
                    .font(.caption.monospacedDigit())
                    .foregroundStyle(a.isLead ? Theme.live : Theme.textSecondary)
            }
            GeometryReader { geo in
                let p = min(max(a.progress, 0), 1)
                ZStack(alignment: .leading) {
                    Capsule().fill(Theme.bubble)
                    Capsule()
                        .fill(fill)
                        .frame(width: max(p > 0 ? 6 : 0, geo.size.width * p))
                }
            }
            .frame(height: 8)
            .animation(reduceMotion ? nil : Theme.Motion.snappy, value: a.progress)
            if let note = a.note, !note.isEmpty {
                Text(note)
                    .font(.caption)
                    .foregroundStyle(Theme.textSecondary)
                    .fixedSize(horizontal: false, vertical: true)
            }
        }
        .accessibilityElement(children: .combine)
    }

    private func variantProgressRow(_ v: NightVariant) -> some View {
        VStack(alignment: .leading, spacing: 5) {
            HStack(alignment: .firstTextBaseline, spacing: 6) {
                Text(v.name)
                    .font(.subheadline.weight(.semibold))
                    .strikethrough(v.isDisqualified, color: Theme.error)
                    .foregroundStyle(v.isDisqualified ? Theme.textSecondary : Theme.textPrimary)

                if let commit = v.shortCommit {
                    Text(commit)
                        .font(.system(.caption2, design: .monospaced))
                        .foregroundStyle(Theme.textSecondary)
                }

                Spacer()

                if v.isDisqualified {
                    Text("Disqualified")
                        .font(.caption.weight(.semibold))
                        .foregroundStyle(Theme.error)
                } else if v.tasksTotal > 0 {
                    Text("\(v.tasksDone) / \(v.tasksTotal)")
                        .font(.caption.monospacedDigit())
                        .foregroundStyle(Theme.textSecondary)
                } else {
                    Text(v.state.capitalized)
                        .font(.caption)
                        .foregroundStyle(Theme.textSecondary)
                }
            }

            if v.isDisqualified {
                if let reason = v.disqualified, !reason.isEmpty {
                    Text(reason)
                        .font(.caption)
                        .foregroundStyle(Theme.error)
                        .fixedSize(horizontal: false, vertical: true)
                }
            } else {
                GeometryReader { geo in
                    let fillColor: Color = v.verdict == .better ? Theme.live
                        : v.verdict == .worse ? Theme.error
                        : v.isBaseline ? Theme.textSecondary
                        : Theme.attention
                    ZStack(alignment: .leading) {
                        Capsule()
                            .fill(Theme.bubble)
                        Capsule()
                            .fill(fillColor)
                            .frame(width: max(v.clampedProgress > 0 ? 6 : 0, geo.size.width * v.clampedProgress))
                    }
                }
                .frame(height: 8)
                .animation(reduceMotion ? nil : Theme.Motion.snappy, value: v.progress)
            }
        }
    }

    private var stagesCard: some View {
        VStack(alignment: .leading, spacing: Theme.Spacing.sm) {
            Text("Stages")
                .font(.subheadline.weight(.semibold))
                .foregroundStyle(Theme.textPrimary)

            let layout = dynamicTypeSize.isAccessibilitySize
                ? AnyLayout(VStackLayout(alignment: .leading, spacing: Theme.Spacing.sm))
                : AnyLayout(HStackLayout(spacing: Theme.Spacing.sm))

            layout {
                ForEach(detail.stages) { stage in
                    HStack(spacing: 5) {
                        if stage.isDone {
                            Image(systemName: "checkmark.circle.fill")
                                .font(.caption)
                                .foregroundStyle(Theme.live)
                        } else if stage.isRunning {
                            Circle()
                                .fill(Theme.attention)
                                .frame(width: 7, height: 7)
                        } else {
                            Circle()
                                .strokeBorder(Theme.hairline, lineWidth: 1.5)
                                .frame(width: 7, height: 7)
                        }
                        Text(stage.label)
                            .font(.caption.weight(stage.isRunning ? .semibold : .medium))
                            .foregroundStyle(stage.isDone || stage.isRunning ? Theme.textPrimary : Theme.textSecondary)
                            .lineLimit(1)
                        if dynamicTypeSize.isAccessibilitySize {
                            Spacer()
                        }
                    }
                    .padding(.horizontal, 10)
                    .padding(.vertical, 6)
                    .frame(maxWidth: .infinity, alignment: dynamicTypeSize.isAccessibilitySize ? .leading : .center)
                    .background(stage.isRunning ? Theme.bubble : Theme.canvas, in: RoundedRectangle(cornerRadius: 8, style: .continuous))
                    .overlay(
                        RoundedRectangle(cornerRadius: 8, style: .continuous)
                            .strokeBorder(stage.isRunning ? Theme.attention.opacity(0.6) : Theme.hairline, lineWidth: 1)
                    )
                }
            }
        }
        .padding(Theme.Spacing.md)
        .styrmanCard()
    }
}

// MARK: - Plan Section

struct NightPlanSection: View {
    let detail: NightDetail
    let busy: Bool
    let onLock: () -> Void
    let onStart: () -> Void
    let onStop: () -> Void

    private static let dateTimeFormatter: DateFormatter = {
        let f = DateFormatter()
        f.dateStyle = .short
        f.timeStyle = .short
        return f
    }()

    var body: some View {
        VStack(alignment: .leading, spacing: Theme.Spacing.md) {
            // Lock + fingerprint + schedule card
            VStack(alignment: .leading, spacing: Theme.Spacing.sm) {
                HStack(spacing: Theme.Spacing.sm) {
                    Image(systemName: detail.planSha256 != nil ? "lock.fill" : "lock.open")
                        .foregroundStyle(detail.planSha256 != nil ? Theme.live : Theme.textSecondary)
                    Text(detail.planSha256 != nil ? "Locked plan" : "Draft plan")
                        .font(.subheadline.weight(.semibold))
                        .foregroundStyle(Theme.textPrimary)
                    Spacer()
                    if let fp = detail.shortFingerprint {
                        Text(fp)
                            .font(.system(.caption, design: .monospaced))
                            .foregroundStyle(Theme.textSecondary)
                            .padding(.horizontal, 7)
                            .padding(.vertical, 2)
                            .background(Theme.bubble, in: RoundedRectangle(cornerRadius: 5, style: .continuous))
                            .textSelection(.enabled)
                    }
                }

                if detail.startAtMs != nil || detail.stopAtMs != nil {
                    HStack(spacing: Theme.Spacing.lg) {
                        if let ms = detail.startAtMs {
                            VStack(alignment: .leading, spacing: 2) {
                                Text("Starts").font(.caption2).foregroundStyle(Theme.textSecondary)
                                Text(Self.dateTimeFormatter.string(from: Date(timeIntervalSince1970: TimeInterval(ms) / 1000)))
                                    .font(.caption.weight(.medium).monospacedDigit())
                                    .foregroundStyle(Theme.textPrimary)
                            }
                        }
                        if let ms = detail.stopAtMs {
                            VStack(alignment: .leading, spacing: 2) {
                                Text("Stops").font(.caption2).foregroundStyle(Theme.textSecondary)
                                Text(Self.dateTimeFormatter.string(from: Date(timeIntervalSince1970: TimeInterval(ms) / 1000)))
                                    .font(.caption.weight(.medium).monospacedDigit())
                                    .foregroundStyle(Theme.textPrimary)
                            }
                        }
                    }
                }

                // State-driven controls
                HStack(spacing: Theme.Spacing.sm) {
                    if detail.state.canLock {
                        Button("Lock plan", action: onLock)
                            .nightPrimaryButton()
                            .disabled(busy)
                    }
                    if detail.state.canStart {
                        Button("Start run", action: onStart)
                            .nightPrimaryButton()
                            .disabled(busy)
                    }
                    if detail.state.canStop {
                        Button("Stop run", action: onStop)
                            .nightDestructiveButton()
                            .disabled(busy)
                    }
                }
            }
            .padding(Theme.Spacing.md)
            .frame(maxWidth: .infinity, alignment: .leading)
            .styrmanCard()

            // Locked YAML (read-only)
            VStack(alignment: .leading, spacing: Theme.Spacing.sm) {
                Text("Plan file (.styrman/nights/\(detail.name).yaml)")
                    .font(.caption.weight(.semibold))
                    .foregroundStyle(Theme.textSecondary)

                if let yaml = detail.planYaml, !yaml.isEmpty {
                    ScrollView(.horizontal, showsIndicators: false) {
                        Text(yaml)
                            .font(.system(.footnote, design: .monospaced))
                            .foregroundStyle(Theme.textPrimary)
                            .textSelection(.enabled)
                            .fixedSize(horizontal: true, vertical: false)
                    }
                    .padding(Theme.Spacing.md)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .background(Theme.codeFill, in: RoundedRectangle(cornerRadius: Theme.Radius.control, style: .continuous))
                } else {
                    Text("Plan YAML wasn't included for this run.")
                        .font(.footnote)
                        .foregroundStyle(Theme.textSecondary)
                }
            }
            .padding(Theme.Spacing.md)
            .frame(maxWidth: .infinity, alignment: .leading)
            .styrmanCard()
        }
    }
}

// MARK: - Morning Verdict Section

struct NightVerdictSection: View {
    let detail: NightDetail
    let busy: Bool
    let onOpenReport: (String) -> Void
    let onApply: (NightVariant) -> Void
    @Environment(\.dynamicTypeSize) private var dynamicTypeSize

    private var candidateVariants: [NightVariant] {
        detail.variants.filter { !$0.isBaseline }
    }

    /// Common symmetric scale around zero across all variants' primary intervals.
    private var maxAbsBound: Double {
        let bounds = candidateVariants.compactMap(\.primary).flatMap { [abs($0.ciLow), abs($0.ciHigh), abs($0.delta)] }
        return max(bounds.max() ?? 1.0, 0.001)
    }

    var body: some View {
        VStack(alignment: .leading, spacing: Theme.Spacing.md) {
            // Holdout & flaky summary + Open report
            let summaryLayout = dynamicTypeSize.isAccessibilitySize
                ? AnyLayout(VStackLayout(alignment: .leading, spacing: Theme.Spacing.sm))
                : AnyLayout(HStackLayout(alignment: .center, spacing: Theme.Spacing.md))

            summaryLayout {
                VStack(alignment: .leading, spacing: 3) {
                    if let holdout = detail.holdoutTasks {
                        Text("Judged on \(holdout) holdout tasks")
                            .font(.subheadline.weight(.semibold))
                            .foregroundStyle(Theme.textPrimary)
                    }
                    if let flaky = detail.flakyTasks, flaky > 0 {
                        Text("\(flaky) flaky \(flaky == 1 ? "task" : "tasks") left out of the verdict")
                            .font(.caption)
                            .foregroundStyle(Theme.textSecondary)
                    }
                }
                if !dynamicTypeSize.isAccessibilitySize {
                    Spacer(minLength: 8)
                }
                if let reportId = detail.reportResultId {
                    Button {
                        onOpenReport(reportId)
                    } label: {
                        Label("Open report", systemImage: "doc.text.magnifyingglass")
                    }
                    .nightSecondaryButton()
                }
            }
            .padding(Theme.Spacing.md)
            .frame(maxWidth: .infinity, alignment: .leading)
            .styrmanCard()

            ForEach(candidateVariants) { variant in
                verdictCard(variant)
            }
        }
    }

    private func verdictCard(_ v: NightVariant) -> some View {
        let verdictTint: Color = {
            switch v.verdict {
            case .better: Theme.live
            case .worse, .disqualified: Theme.error
            case .incomplete: Theme.attention
            case .notBetter, nil: Theme.textSecondary
            }
        }()

        return VStack(alignment: .leading, spacing: Theme.Spacing.md) {
            HStack(alignment: .firstTextBaseline, spacing: Theme.Spacing.sm) {
                Text(v.name)
                    .font(.headline.weight(.semibold))
                    .strikethrough(v.isDisqualified, color: Theme.error)
                    .foregroundStyle(v.isDisqualified ? Theme.textSecondary : Theme.textPrimary)

                if let commit = v.shortCommit {
                    Text(commit)
                        .font(.system(.caption, design: .monospaced))
                        .foregroundStyle(Theme.textSecondary)
                }

                Spacer()

                if let verdict = v.verdict {
                    Text(verdict.label)
                        .font(.caption.weight(.semibold))
                        .foregroundStyle(verdictTint)
                        .padding(.horizontal, 9)
                        .padding(.vertical, 3)
                        .background(verdictTint.opacity(0.14), in: Capsule())
                }
            }

            if v.isDisqualified, let reason = v.disqualified {
                Text(reason)
                    .font(.footnote)
                    .foregroundStyle(Theme.error)
            }

            if let primary = v.primary {
                VStack(alignment: .leading, spacing: 6) {
                    Text(primary.summaryText)
                        .font(.subheadline.weight(.semibold))
                        .foregroundStyle(Theme.textPrimary)

                    NightIntervalBar(
                        delta: primary.delta,
                        low: primary.ciLow,
                        high: primary.ciHigh,
                        maxAbs: maxAbsBound,
                        tint: verdictTint
                    )

                    Text("Likely range: \(primary.likelyRangeText) (vs baseline 0)")
                        .font(.caption)
                        .foregroundStyle(Theme.textSecondary)
                }
            }

            if !v.guardrails.isEmpty {
                VStack(alignment: .leading, spacing: 6) {
                    Text("Guardrails")
                        .font(.caption.weight(.semibold))
                        .foregroundStyle(Theme.textSecondary)
                    ForEach(v.guardrails) { g in
                        HStack(spacing: Theme.Spacing.sm) {
                            Image(systemName: g.ok ? "checkmark.circle.fill" : "xmark.circle.fill")
                                .font(.footnote)
                                .foregroundStyle(g.ok ? Theme.live : Theme.error)
                            Text(g.metric)
                                .font(.footnote.weight(.medium))
                                .foregroundStyle(Theme.textPrimary)
                            Text(g.changeText)
                                .font(.system(.caption, design: .monospaced))
                                .foregroundStyle(Theme.textSecondary)
                            Spacer()
                            Text(g.ok ? "OK" : "Outside margin")
                                .font(.caption.weight(.medium))
                                .foregroundStyle(g.ok ? Theme.live : Theme.error)
                        }
                    }
                }
                .padding(.top, 2)
            }

            if !v.isDisqualified, v.verdict == .better || v.verdict == .notBetter {
                HStack {
                    if v.verdict == .better {
                        Button {
                            onApply(v)
                        } label: {
                            Label("Apply \(v.name)…", systemImage: "arrow.triangle.branch")
                        }
                        .nightPrimaryButton()
                        .disabled(busy)
                    } else {
                        Button {
                            onApply(v)
                        } label: {
                            Label("Apply \(v.name)…", systemImage: "arrow.triangle.branch")
                        }
                        .nightSecondaryButton()
                        .disabled(busy)
                    }
                    Spacer()
                }
            }
        }
        .padding(Theme.Spacing.md)
        .frame(maxWidth: .infinity, alignment: .leading)
        .styrmanCard(accentBar: v.verdict == .better ? Theme.live : (v.isDisqualified || v.verdict == .worse ? Theme.error : nil))
    }
}

/// Small horizontal likely-range bar drawn against a centre zero line.
struct NightIntervalBar: View {
    let delta: Double
    let low: Double
    let high: Double
    let maxAbs: Double
    let tint: Color

    var body: some View {
        GeometryReader { geo in
            let w = max(geo.size.width, 1)
            let mid = w / 2
            let scale = (w / 2 - 8) / max(maxAbs, 0.001)
            let xLow = mid + CGFloat(low) * scale
            let xHigh = mid + CGFloat(high) * scale
            let xDelta = mid + CGFloat(delta) * scale
            let barLeft = min(xLow, xHigh)
            let barWidth = max(4, abs(xHigh - xLow))

            ZStack(alignment: .leading) {
                // Track
                Capsule()
                    .fill(Theme.bubble)
                    .frame(height: 6)

                // Zero reference line
                Rectangle()
                    .fill(Theme.textSecondary.opacity(0.5))
                    .frame(width: 1.5, height: 18)
                    .position(x: mid, y: 10)

                // Likely-range interval bar
                Capsule()
                    .fill(tint.opacity(0.45))
                    .frame(width: barWidth, height: 8)
                    .position(x: barLeft + barWidth / 2, y: 10)

                // Mean change dot
                Circle()
                    .fill(tint)
                    .frame(width: 10, height: 10)
                    .position(x: xDelta, y: 10)
            }
        }
        .frame(height: 20)
        .accessibilityElement(children: .ignore)
        .accessibilityLabel("Change \(String(format: "%.2f", delta)), likely range \(String(format: "%.2f", low)) to \(String(format: "%.2f", high))")
    }
}

// MARK: - Explore Notebook Section

/// What a lead button asks for.
enum NightLeadIntent: Equatable, Hashable {
    case confirm(Int)
    case apply(Int)
    case discard(Int)
    case discardDeadEnd(Int)
}

struct NightNotebookSection: View {
    let notebook: NightNotebook
    let busy: Bool
    let onOpenResult: (String) -> Void
    let onLead: (NightLeadIntent) -> Void
    @State private var openLogs: Set<String> = []

    var body: some View {
        VStack(alignment: .leading, spacing: Theme.Spacing.lg) {
            VStack(alignment: .leading, spacing: 4) {
                if !notebook.headline.isEmpty {
                    Text(notebook.headline)
                        .font(.subheadline.weight(.semibold))
                        .foregroundStyle(Theme.textPrimary)
                }
                Text("Exploratory: leads are worth a closer look, not results. Confirm one in a locked run before relying on it.")
                    .font(.footnote)
                    .foregroundStyle(Theme.textSecondary)
                    .fixedSize(horizontal: false, vertical: true)
            }
            .padding(Theme.Spacing.md)
            .frame(maxWidth: .infinity, alignment: .leading)
            .styrmanCard(accentBar: Theme.attention)

            if !notebook.leads.isEmpty {
                VStack(alignment: .leading, spacing: Theme.Spacing.md) {
                    sectionTitle("Leads")
                    ForEach(Array(notebook.leads.enumerated()), id: \.element.id) { idx, lead in
                        leadCard(idx, lead)
                    }
                }
            }

            if !notebook.deadEnds.isEmpty {
                VStack(alignment: .leading, spacing: Theme.Spacing.sm) {
                    sectionTitle("Dead ends")
                    VStack(alignment: .leading, spacing: 0) {
                        ForEach(Array(notebook.deadEnds.enumerated()), id: \.element.id) { idx, dead in
                            if idx > 0 { Divider().overlay(Theme.hairline) }
                            deadEndRow(idx, dead)
                        }
                    }
                    .styrmanCard()
                }
            }

            if !notebook.refused.isEmpty || notebook.allowed > 0 {
                VStack(alignment: .leading, spacing: Theme.Spacing.sm) {
                    sectionTitle("Unattended answers")
                    VStack(alignment: .leading, spacing: 6) {
                        if notebook.allowed > 0 {
                            Text("\(notebook.allowed) \(notebook.allowed == 1 ? "action" : "actions") allowed by the plan's rules")
                                .font(.footnote)
                                .foregroundStyle(Theme.textSecondary)
                        }
                        ForEach(notebook.refused) { r in
                            VStack(alignment: .leading, spacing: 2) {
                                Text("Refused: \(r.action)")
                                    .font(.system(.footnote, design: .monospaced))
                                    .foregroundStyle(Theme.textPrimary)
                                    .lineLimit(2)
                                Text([r.agent?.displayName, r.attempt.map { "attempt \($0 + 1)" }, r.why]
                                    .compactMap { $0 }.joined(separator: " · "))
                                    .font(.caption)
                                    .foregroundStyle(Theme.textSecondary)
                                    .fixedSize(horizontal: false, vertical: true)
                            }
                        }
                    }
                    .padding(Theme.Spacing.md)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .styrmanCard()
                }
            }
        }
    }

    private func sectionTitle(_ t: String) -> some View {
        Text(t)
            .font(.subheadline.weight(.semibold))
            .foregroundStyle(Theme.textPrimary)
    }

    private func leadCard(_ idx: Int, _ lead: NightLead) -> some View {
        VStack(alignment: .leading, spacing: Theme.Spacing.sm) {
            HStack(alignment: .firstTextBaseline, spacing: 6) {
                Text("\(idx + 1).")
                    .font(.headline.monospacedDigit())
                    .foregroundStyle(Theme.textSecondary)
                Text(lead.title)
                    .font(.headline.weight(.semibold))
                    .foregroundStyle(Theme.textPrimary)
                    .fixedSize(horizontal: false, vertical: true)
                Spacer(minLength: 0)
                if let review = lead.review {
                    Text(review.capitalized)
                        .font(.caption.weight(.semibold))
                        .foregroundStyle(review == "discarded" ? Theme.textSecondary : Theme.live)
                }
            }

            if !lead.evidence.isEmpty {
                Text(lead.evidence)
                    .font(.subheadline)
                    .foregroundStyle(Theme.textSecondary)
                    .fixedSize(horizontal: false, vertical: true)
            }

            if let agent = lead.agent {
                Text(lead.checksState == "failed" ? "\(agent.displayName) · checks failed" : agent.displayName)
                    .font(.caption)
                    .foregroundStyle(lead.checksState == "failed" ? Theme.error : Theme.textSecondary)
            }

            if !lead.eval.isEmpty {
                VStack(alignment: .leading, spacing: 3) {
                    Text("Eval (exploratory)")
                        .font(.caption.weight(.semibold))
                        .foregroundStyle(Theme.textSecondary)
                    ForEach(lead.eval) { n in
                        HStack(spacing: 6) {
                            Text(n.name)
                                .font(.system(.caption, design: .monospaced))
                                .foregroundStyle(Theme.textPrimary)
                            Spacer(minLength: 0)
                            Text(Self.number(n.value))
                                .font(.caption.monospacedDigit())
                                .foregroundStyle(Theme.textPrimary)
                            if let base = n.base {
                                Text("base \(Self.number(base))")
                                    .font(.caption.monospacedDigit())
                                    .foregroundStyle(Theme.textSecondary)
                            }
                        }
                    }
                }
                .padding(Theme.Spacing.sm)
                .background(Theme.bubble, in: RoundedRectangle(cornerRadius: 8, style: .continuous))
            }

            if let branch = lead.branch, !branch.isEmpty {
                Label(branch, systemImage: "arrow.triangle.branch")
                    .font(.system(.caption, design: .monospaced))
                    .foregroundStyle(Theme.textSecondary)
                    .lineLimit(1)
                    .textSelection(.enabled)
            }

            if !lead.resultIds.isEmpty {
                ScrollView(.horizontal, showsIndicators: false) {
                    HStack(spacing: Theme.Spacing.sm) {
                        ForEach(Array(lead.resultIds.enumerated()), id: \.element) { n, rid in
                            Button {
                                onOpenResult(rid)
                            } label: {
                                Label("Figure \(n + 1)", systemImage: "photo.on.rectangle.angled")
                                    .font(.caption.weight(.medium))
                                    .foregroundStyle(Theme.textPrimary)
                                    .padding(.horizontal, 9)
                                    .padding(.vertical, 5)
                                    .background(Theme.bubble, in: Capsule())
                            }
                            .buttonStyle(.plain)
                        }
                    }
                }
            }

            logDisclosure(lead.id, lead.log)

            if lead.review == nil, lead.branch != nil {
                leadButtons(idx)
                    .padding(.top, 2)
            }
        }
        .padding(Theme.Spacing.md)
        .frame(maxWidth: .infinity, alignment: .leading)
        .styrmanCard()
    }

    private func leadButtons(_ idx: Int) -> some View {
        VStack(alignment: .leading, spacing: Theme.Spacing.sm) {
            Button {
                onLead(.confirm(idx))
            } label: {
                Label("Confirm tonight", systemImage: "moon.stars")
                    .frame(maxWidth: .infinity)
            }
            .nightPrimaryButton()
            HStack(spacing: Theme.Spacing.sm) {
                Button {
                    onLead(.apply(idx))
                } label: {
                    Label("Apply", systemImage: "arrow.triangle.merge")
                        .frame(maxWidth: .infinity)
                }
                .nightSecondaryButton()
                Button(role: .destructive) {
                    onLead(.discard(idx))
                } label: {
                    Label("Discard", systemImage: "trash")
                        .frame(maxWidth: .infinity)
                }
                .nightSecondaryButton()
            }
        }
        .disabled(busy)
    }

    private func deadEndRow(_ idx: Int, _ dead: NightDeadEnd) -> some View {
        VStack(alignment: .leading, spacing: 3) {
            HStack(alignment: .firstTextBaseline) {
                Text(dead.title)
                    .font(.subheadline.weight(.medium))
                    .foregroundStyle(Theme.textPrimary)
                Spacer(minLength: 0)
                if let agent = dead.agent {
                    Text(agent.displayName)
                        .font(.caption)
                        .foregroundStyle(Theme.textSecondary)
                }
            }
            Text(dead.why)
                .font(.footnote)
                .foregroundStyle(Theme.textSecondary)
                .fixedSize(horizontal: false, vertical: true)
            logDisclosure(dead.id, dead.log)
            if dead.branch != nil, dead.review == nil {
                Button {
                    onLead(.discardDeadEnd(idx))
                } label: {
                    Label("Discard branch", systemImage: "trash")
                        .font(.caption.weight(.medium))
                }
                .buttonStyle(.plain)
                .foregroundStyle(Theme.textSecondary)
                .disabled(busy)
                .padding(.top, 2)
            }
        }
        .padding(Theme.Spacing.md)
    }

    @ViewBuilder
    private func logDisclosure(_ key: String, _ log: String?) -> some View {
        if let log, !log.isEmpty {
            DisclosureGroup(
                isExpanded: Binding(
                    get: { openLogs.contains(key) },
                    set: { if $0 { openLogs.insert(key) } else { openLogs.remove(key) } }
                )
            ) {
                DeferredMarkdownDocument(text: log)
                    .padding(.top, Theme.Spacing.sm)
            } label: {
                Text("Attempt log")
                    .font(.caption.weight(.medium))
                    .foregroundStyle(Theme.textSecondary)
            }
            .tint(Theme.textSecondary)
        }
    }

    static func number(_ v: Double) -> String {
        if v == v.rounded(), abs(v) < 1e12 { return String(Int64(v)) }
        return String(format: "%.4g", v)
    }
}

// MARK: - Draft Confirm Plan Sheet

private struct NightDraftPlanSheet: View {
    let draft: NightConfirmResponse
    @Environment(\.dismiss) private var dismiss

    var body: some View {
        NavigationStack {
            ScrollView {
                VStack(alignment: .leading, spacing: Theme.Spacing.md) {
                    Text("Saved a draft confirm plan: \(draft.path ?? ".styrman/nights/\(draft.name).yaml"). It isn't locked or started; check it on the Mac with `styr night check \(draft.name)`.")
                        .font(.footnote)
                        .foregroundStyle(Theme.textSecondary)

                    ScrollView(.horizontal, showsIndicators: false) {
                        Text(draft.planYaml)
                            .font(.system(.footnote, design: .monospaced))
                            .foregroundStyle(Theme.textPrimary)
                            .textSelection(.enabled)
                            .fixedSize(horizontal: true, vertical: false)
                    }
                    .padding(Theme.Spacing.md)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .background(Theme.codeFill, in: RoundedRectangle(cornerRadius: Theme.Radius.control, style: .continuous))
                }
                .padding(Theme.Spacing.lg)
            }
            .background(nightPageBackground)
            .navigationTitle("Confirm tonight")
            #if !os(macOS)
            .navigationBarTitleDisplayMode(.inline)
            #endif
            .toolbar {
                ToolbarItem(placement: .confirmationAction) {
                    Button("Done") { dismiss() }
                        .keyboardShortcut(.cancelAction)
                }
            }
        }
    }
}
