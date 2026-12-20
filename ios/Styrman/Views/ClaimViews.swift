// Team Inbox claim badges, notes thread, and "Hand off to…" sheet.
// Hidden completely in solo mode (when `connection.teamModeSupported == false`).

import SwiftUI

struct ClaimTarget: Identifiable {
    let kind: ClaimKind
    let itemId: String
    let title: String
    let connection: DaemonConnection

    var id: String { "\(kind.rawValue):\(itemId)" }
}

/// Small circular initials avatar for a teammate.
struct ClaimInitialsAvatar: View {
    let name: String
    var size: CGFloat = 20
    var highlight: Bool = false

    @Environment(\.colorScheme) private var scheme

    var body: some View {
        Text(InboxClaim.initials(for: name))
            .font(.system(size: max(9, size * 0.46), weight: .semibold))
            .foregroundStyle(highlight ? Theme.onSolid : Theme.textPrimary)
            .frame(width: size, height: size)
            .background(
                highlight ? Theme.accent : Theme.bubble,
                in: Circle()
            )
            .overlay(
                Circle()
                    .strokeBorder(Theme.hairline, lineWidth: highlight ? 0 : 1)
            )
            .accessibilityHidden(true)
    }
}

/// Compact team claim strip shown inside Inbox rows (and hidden in solo mode).
struct ClaimRowBar: View {
    @Environment(DaemonConnection.self) private var connection
    let kind: ClaimKind
    let itemId: String
    let itemTitle: String
    let onOpenDetail: () -> Void

    @State private var busy = false

    private var claim: InboxClaim? {
        connection.claim(for: kind, itemId: itemId)
    }

    private var isMine: Bool {
        guard let claim, let me = connection.currentTeamPerson else { return false }
        return claim.claimedBy == me.id
    }

    var body: some View {
        if connection.teamModeSupported {
            HStack(spacing: Theme.Spacing.sm) {
                if let claim {
                    Button(action: onOpenDetail) {
                        HStack(spacing: 6) {
                            ClaimInitialsAvatar(name: claim.claimedByName, size: 20, highlight: isMine)
                            Text(isMine ? "Claimed by you" : "Claimed by \(claim.claimedByName)")
                                .font(.caption.weight(.medium))
                                .foregroundStyle(isMine ? Theme.textPrimary : Theme.textSecondary)
                                .lineLimit(1)
                            if let coverage = claim.coverage {
                                Text("\(coverage.coverName) covering")
                                    .font(.caption)
                                    .foregroundStyle(Theme.textSecondary)
                                    .lineLimit(1)
                            }
                            if !claim.notes.isEmpty {
                                HStack(spacing: 2) {
                                    Image(systemName: "note.text")
                                    Text("\(claim.notes.count)")
                                }
                                .font(.caption2.weight(.semibold).monospacedDigit())
                                .foregroundStyle(Theme.textSecondary)
                                .padding(.horizontal, 6)
                                .padding(.vertical, 2)
                                .background(Theme.bubble, in: Capsule())
                            }
                        }
                        .padding(.horizontal, 8)
                        .padding(.vertical, 4)
                        .background(Theme.canvas, in: Capsule())
                        .overlay(Capsule().strokeBorder(Theme.hairline, lineWidth: 1))
                    }
                    .buttonStyle(.plain)
                    .accessibilityLabel("Claimed by \(claim.claimedByName), open notes and hand off")

                    Spacer(minLength: 4)

                    Button(action: onOpenDetail) {
                        Text("Hand off…")
                            .font(.caption.weight(.medium))
                            .foregroundStyle(Theme.textSecondary)
                    }
                    .buttonStyle(.plain)
                } else {
                    if connection.canClaimItems {
                        Button {
                            Task { await claimNow() }
                        } label: {
                            HStack(spacing: 4) {
                                if busy {
                                    ProgressView().controlSize(.mini)
                                } else {
                                    Image(systemName: "person.badge.plus")
                                        .font(.caption2.weight(.semibold))
                                }
                                Text("Claim")
                                    .font(.caption.weight(.semibold))
                            }
                            .foregroundStyle(Theme.textPrimary)
                            .padding(.horizontal, 10)
                            .padding(.vertical, 5)
                            .background(Theme.bubble, in: Capsule())
                            .overlay(Capsule().strokeBorder(Theme.hairline, lineWidth: 1))
                        }
                        .buttonStyle(.plain)
                        .disabled(busy)
                    } else {
                        Text("Unclaimed")
                            .font(.caption)
                            .foregroundStyle(Theme.textSecondary)
                    }

                    Spacer(minLength: 4)

                    if connection.canClaimItems {
                        Button(action: onOpenDetail) {
                            Label("Notes", systemImage: "note.text")
                                .font(.caption.weight(.medium))
                                .foregroundStyle(Theme.textSecondary)
                        }
                        .buttonStyle(.plain)
                    }
                }
            }
        }
    }

    private func claimNow() async {
        busy = true
        defer { busy = false }
        do {
            _ = try await connection.claimItem(kind: kind, itemId: itemId)
        } catch {
            connection.lastError = error.localizedDescription
        }
    }
}

/// Detail sheet for an Inbox item's claim status, teammate notes thread, and "Hand off to…".
struct ClaimDetailSheet: View {
    @Environment(DaemonConnection.self) private var connection
    @Environment(\.dismiss) private var dismiss

    let kind: ClaimKind
    let itemId: String
    let itemTitle: String

    @State private var noteText = ""
    @State private var handOffNote = ""
    @State private var selectedPersonId: String = ""
    @State private var busy = false
    @State private var errorMessage: String?

    private var claim: InboxClaim? {
        connection.claim(for: kind, itemId: itemId)
    }

    private var me: TeamPerson? {
        connection.currentTeamPerson
    }

    private var isMine: Bool {
        guard let claim, let me else { return false }
        return claim.claimedBy == me.id
    }

    private var canUnclaim: Bool {
        guard claim != nil else { return false }
        return isMine || connection.canReassignClaims
    }

    private var canHandOff: Bool {
        guard connection.canClaimItems else { return false }
        if claim == nil { return connection.canReassignClaims }
        return isMine || connection.canReassignClaims
    }

    private var handOffCandidates: [TeamPerson] {
        connection.teamPeople.filter { p in
            p.role.lowercased() != "viewer" && p.id != claim?.claimedBy
        }
    }

    var body: some View {
        NavigationStack {
            ScrollView {
                VStack(alignment: .leading, spacing: Theme.Spacing.lg) {
                    if let errorMessage {
                        Label(errorMessage, systemImage: "exclamationmark.triangle.fill")
                            .font(.footnote)
                            .foregroundStyle(Theme.error)
                            .padding(Theme.Spacing.md)
                            .frame(maxWidth: .infinity, alignment: .leading)
                            .styrmanCard(accentBar: Theme.error)
                    }

                    claimStatusCard

                    if canHandOff && !handOffCandidates.isEmpty {
                        handOffCard
                    }

                    notesCard
                }
                .padding(Theme.Spacing.lg)
                .frame(maxWidth: 600, alignment: .leading)
                .frame(maxWidth: .infinity)
            }
            .background(Theme.canvas)
            .navigationTitle(itemTitle)
            .taskInlineTitle()
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button("Done") { dismiss() }
                        .keyboardShortcut(.cancelAction)
                }
            }
        }
        .onAppear {
            if selectedPersonId.isEmpty, let first = handOffCandidates.first {
                selectedPersonId = first.id
            }
        }
    }

    private var claimStatusCard: some View {
        VStack(alignment: .leading, spacing: Theme.Spacing.md) {
            Text(kind.displayName)
                .font(.caption.weight(.semibold))
                .foregroundStyle(Theme.textSecondary)

            if let claim {
                HStack(spacing: Theme.Spacing.md) {
                    ClaimInitialsAvatar(name: claim.claimedByName, size: 36, highlight: isMine)
                    VStack(alignment: .leading, spacing: 2) {
                        Text(isMine ? "Claimed by you" : "Claimed by \(claim.claimedByName)")
                            .font(.headline.weight(.semibold))
                            .foregroundStyle(Theme.textPrimary)
                        if let hb = claim.handedByName {
                            Text("Handed over by \(hb) · \(claim.claimedDate.formatted(.relative(presentation: .named)))")
                                .font(.caption)
                                .foregroundStyle(Theme.textSecondary)
                        } else {
                            Text(claim.claimedDate.formatted(.relative(presentation: .named)))
                                .font(.caption)
                                .foregroundStyle(Theme.textSecondary)
                        }
                    }
                    Spacer()
                }

                if let coverage = claim.coverage {
                    Text("\(coverage.coverName) is covering until \(coverage.expires.formatted(date: .abbreviated, time: .shortened)).")
                        .font(.footnote)
                        .foregroundStyle(Theme.textSecondary)
                }

                if canUnclaim {
                    Button {
                        Task { await performUnclaim() }
                    } label: {
                        Label("Unclaim", systemImage: "person.badge.minus")
                    }
                    .buttonStyle(StyrmanSecondaryButtonStyle())
                    .disabled(busy)
                }
            } else {
                HStack {
                    VStack(alignment: .leading, spacing: 2) {
                        Text("Unclaimed")
                            .font(.headline.weight(.semibold))
                            .foregroundStyle(Theme.textPrimary)
                        Text("Claim this item so teammates know you're on it.")
                            .font(.caption)
                            .foregroundStyle(Theme.textSecondary)
                    }
                    Spacer()
                }

                if connection.canClaimItems {
                    Button {
                        Task { await performClaim() }
                    } label: {
                        Label("Claim", systemImage: "person.badge.plus")
                    }
                    .buttonStyle(StyrmanPrimaryButtonStyle())
                    .disabled(busy)
                }
            }
        }
        .padding(Theme.Spacing.md)
        .frame(maxWidth: .infinity, alignment: .leading)
        .styrmanCard()
    }

    private var handOffCard: some View {
        VStack(alignment: .leading, spacing: Theme.Spacing.md) {
            Text("Hand off to…")
                .font(.subheadline.weight(.semibold))
                .foregroundStyle(Theme.textPrimary)

            Picker("Teammate", selection: $selectedPersonId) {
                ForEach(handOffCandidates, id: \.id) { person in
                    Text("\(person.name) (\(person.role))").tag(person.id)
                }
            }
            .pickerStyle(.menu)

            TextField("Optional note for your teammate…", text: $handOffNote, axis: .vertical)
                .lineLimit(1...3)
                .textFieldStyle(.plain)
                .padding(Theme.Spacing.sm)
                .background(Theme.canvas, in: RoundedRectangle(cornerRadius: 10, style: .continuous))
                .overlay(
                    RoundedRectangle(cornerRadius: 10, style: .continuous)
                        .strokeBorder(Theme.hairline, lineWidth: 1)
                )

            Button {
                Task { await performHandOff() }
            } label: {
                Label("Hand off", systemImage: "arrow.right.circle")
            }
            .buttonStyle(StyrmanPrimaryButtonStyle())
            .disabled(busy || selectedPersonId.isEmpty)
        }
        .padding(Theme.Spacing.md)
        .frame(maxWidth: .infinity, alignment: .leading)
        .styrmanCard()
    }

    private var notesCard: some View {
        VStack(alignment: .leading, spacing: Theme.Spacing.md) {
            Text("Notes")
                .font(.subheadline.weight(.semibold))
                .foregroundStyle(Theme.textPrimary)

            let notes = claim?.notes ?? []
            if notes.isEmpty {
                Text("No notes yet. Teammate notes stay inside Styrman and are not sent to the agent.")
                    .font(.footnote)
                    .foregroundStyle(Theme.textSecondary)
            } else {
                VStack(alignment: .leading, spacing: Theme.Spacing.md) {
                    ForEach(notes) { note in
                        HStack(alignment: .top, spacing: Theme.Spacing.sm) {
                            ClaimInitialsAvatar(name: note.authorName, size: 24)
                            VStack(alignment: .leading, spacing: 2) {
                                HStack(spacing: 6) {
                                    Text(note.authorName)
                                        .font(.caption.weight(.semibold))
                                        .foregroundStyle(Theme.textPrimary)
                                    Text(note.createdDate.formatted(.relative(presentation: .named)))
                                        .font(.caption2)
                                        .foregroundStyle(Theme.textSecondary)
                                }
                                Text(note.text)
                                    .font(.subheadline)
                                    .foregroundStyle(Theme.textPrimary)
                                    .fixedSize(horizontal: false, vertical: true)
                            }
                        }
                    }
                }
            }

            if connection.canClaimItems {
                HStack(alignment: .bottom, spacing: Theme.Spacing.sm) {
                    TextField("Add a note…", text: $noteText, axis: .vertical)
                        .lineLimit(1...4)
                        .textFieldStyle(.plain)
                        .padding(Theme.Spacing.sm)
                        .background(Theme.canvas, in: RoundedRectangle(cornerRadius: 10, style: .continuous))
                        .overlay(
                            RoundedRectangle(cornerRadius: 10, style: .continuous)
                                .strokeBorder(Theme.hairline, lineWidth: 1)
                        )

                    Button {
                        Task { await performAddNote() }
                    } label: {
                        Image(systemName: "arrow.up.circle.fill")
                            .font(.title2)
                    }
                    .disabled(busy || noteText.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
                    .accessibilityLabel("Send note")
                }
            }
        }
        .padding(Theme.Spacing.md)
        .frame(maxWidth: .infinity, alignment: .leading)
        .styrmanCard()
    }

    private func performClaim() async {
        busy = true
        errorMessage = nil
        defer { busy = false }
        do {
            _ = try await connection.claimItem(kind: kind, itemId: itemId)
        } catch {
            errorMessage = error.localizedDescription
        }
    }

    private func performUnclaim() async {
        busy = true
        errorMessage = nil
        defer { busy = false }
        do {
            try await connection.unclaimItem(kind: kind, itemId: itemId)
        } catch {
            errorMessage = error.localizedDescription
        }
    }

    private func performAddNote() async {
        let trimmed = noteText.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return }
        busy = true
        errorMessage = nil
        defer { busy = false }
        do {
            _ = try await connection.addClaimNote(kind: kind, itemId: itemId, text: trimmed)
            noteText = ""
        } catch {
            errorMessage = error.localizedDescription
        }
    }

    private func performHandOff() async {
        guard !selectedPersonId.isEmpty else { return }
        busy = true
        errorMessage = nil
        defer { busy = false }
        do {
            _ = try await connection.handOffItem(
                kind: kind,
                itemId: itemId,
                toPersonId: selectedPersonId,
                note: handOffNote
            )
            handOffNote = ""
            if let next = handOffCandidates.first {
                selectedPersonId = next.id
            }
        } catch {
            errorMessage = error.localizedDescription
        }
    }
}

struct ClaimCoverageControl: View {
    @Environment(DaemonConnection.self) private var connection
    let showHost: Bool
    @State private var showCoverage = false

    var body: some View {
        if connection.canClaimItems, let grants = connection.claimCoverage,
           let person = connection.currentTeamPerson {
            Button {
                showCoverage = true
            } label: {
                Label(showHost ? "Coverage · \(connection.host)" : "Coverage", systemImage: "person.2")
            }
            .buttonStyle(StyrmanSecondaryButtonStyle())
            .waitingSheet(isPresented: $showCoverage) {
                ClaimCoverageSheet(person: person, grants: grants)
                    .environment(connection)
                    .macSheet(width: 500, height: 520)
            }
        }
    }
}

private struct ClaimCoverageSheet: View {
    @Environment(DaemonConnection.self) private var connection
    @Environment(\.dismiss) private var dismiss
    let person: TeamPerson
    let grants: [ClaimCoverage]
    @State private var model: CoverageSheetModel
    @State private var busy = false
    @State private var errorMessage: String?

    init(person: TeamPerson, grants: [ClaimCoverage]) {
        self.person = person
        self.grants = grants
        _model = State(initialValue: CoverageSheetModel(claimerId: person.id))
    }

    private var members: [TeamPerson] {
        connection.teamPeople.filter { $0.role != "viewer" }
    }

    var body: some View {
        NavigationStack {
            Form {
                ForEach(connection.claimCoverage ?? grants) { grant in
                    let claimer = members.first { $0.id == grant.claimerId }?.name ?? grant.claimerId
                    VStack(alignment: .leading) {
                        Text("\(grant.coverName) covering for \(claimer)")
                        Text("Until \(grant.expires.formatted(date: .abbreviated, time: .shortened))")
                            .font(.caption)
                            .foregroundStyle(Theme.textSecondary)
                        if grant.claimerId == person.id || connection.isTeamOwner {
                            Button("End coverage", role: .destructive) {
                                Task { await save { try await connection.endClaimCoverage(claimerId: grant.claimerId) } }
                            }
                            .disabled(busy)
                        }
                    }
                }

                Section {
                    if connection.isTeamOwner {
                        Picker("Cover claims for", selection: $model.claimerId) {
                            ForEach(members, id: \.id) { member in
                                Text(member.name).tag(member.id)
                            }
                        }
                    }
                    Picker("Teammate", selection: $model.coverId) {
                        Text("Choose a teammate").tag("")
                        ForEach(members.filter { $0.id != model.claimerId }, id: \.id) { member in
                            Text(member.name).tag(member.id)
                        }
                    }
                    Picker("Until", selection: $model.duration) {
                        ForEach(CoverageSheetModel.Duration.allCases, id: \.self) { duration in
                            Text(duration.rawValue).tag(duration)
                        }
                    }
                    if model.duration == .custom {
                        let now = Date.now
                        DatePicker("End time", selection: $model.customExpiry,
                                   in: now...now.addingTimeInterval(CoverageSheetModel.maximumDuration))
                    }
                    Button("Set coverage") {
                        guard let request = model.request(now: .now) else {
                            errorMessage = "Choose an end time more than five minutes and at most seven days away."
                            return
                        }
                        Task { await save { try await connection.setClaimCoverage(request) } }
                    }
                    .disabled(busy || model.request(now: .now) == nil)
                } footer: {
                    Text("Unanswered cards return to the Inbox pool five minutes before coverage ends.")
                }
                if let errorMessage {
                    Text(errorMessage).font(.footnote).foregroundStyle(Theme.error)
                }
            }
            .onChange(of: model.claimerId) { _, _ in model.coverId = "" }
            .navigationTitle("Claim coverage")
            .taskInlineTitle()
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button("Done") { dismiss() }
                }
            }
        }
    }

    private func save(_ action: () async throws -> Void) async {
        busy = true
        errorMessage = nil
        defer { busy = false }
        do {
            try await action()
        } catch {
            errorMessage = error.localizedDescription
        }
    }
}
