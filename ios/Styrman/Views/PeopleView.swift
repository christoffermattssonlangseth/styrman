// Team mode People screen (Settings -> People): lists people with role, email,
// linked devices, and workspace memberships. Owners can submit admin requests
// (add person, change role, remove person, link device); non-owners see a
// read-only list of who's in their workspace.

import SwiftUI

struct PeopleView: View {
    let connection: DaemonConnection
    @Environment(\.dismiss) private var dismiss
    @State private var loading = false
    @State private var error: String?
    @State private var notice: String?
    @State private var showAddPerson = false
    @State private var linkingFor: TeamPerson?
    @State private var showReauth = false
    @State private var busyRequestIds: Set<String> = []

    var body: some View {
        NavigationStack {
            ScrollView {
                VStack(alignment: .leading, spacing: Theme.Spacing.md) {
                    if connection.needsReauth {
                        ReauthBanner(connection: connection) {
                            showReauth = true
                        }
                    }

                    if let notice {
                        HStack(alignment: .top, spacing: Theme.Spacing.sm) {
                            Image(systemName: "clock.badge.checkmark")
                                .foregroundStyle(Theme.attention)
                            Text(notice)
                                .font(.callout)
                                .foregroundStyle(Theme.textPrimary)
                                .fixedSize(horizontal: false, vertical: true)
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
                                .font(.callout)
                                .foregroundStyle(Theme.textPrimary)
                                .fixedSize(horizontal: false, vertical: true)
                            Spacer(minLength: 0)
                        }
                        .padding(Theme.Spacing.md)
                        .styrmanCard(accentBar: Theme.error)
                    }

                    if connection.isTeamOwner && !connection.adminRequests.isEmpty {
                        pendingSection
                    }

                    if loading && connection.teamPeople.isEmpty {
                        ProgressView("Loading people…")
                            .frame(maxWidth: .infinity)
                            .padding(.top, 40)
                    } else if connection.teamPeople.isEmpty {
                        ContentUnavailableView(
                            "No people",
                            systemImage: "person.2",
                            description: Text(connection.isTeamOwner
                                ? "Add someone to this team, or pair their phone with `styr pair`."
                                : "People in your workspaces appear here.")
                        )
                        .padding(.top, 32)
                    } else {
                        if !connection.isTeamOwner {
                            Text("Read-only view of people in your workspaces. Only owners can request changes.")
                                .font(.footnote)
                                .foregroundStyle(Theme.textSecondary)
                                .padding(.horizontal, 4)
                        }
                        ForEach(connection.teamPeople) { person in
                            personCard(person)
                        }
                    }
                }
                .padding(.horizontal, Theme.Spacing.lg)
                .padding(.vertical, Theme.Spacing.md)
                .frame(maxWidth: 720)
                .frame(maxWidth: .infinity)
            }
            .background(Theme.canvas)
            .navigationTitle("People")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button("Done") { dismiss() }
                }
                if connection.isTeamOwner {
                    ToolbarItem(placement: .primaryAction) {
                        Button {
                            showAddPerson = true
                        } label: {
                            Label("Add person", systemImage: "person.badge.plus")
                        }
                    }
                }
            }
            .refreshable { await refresh() }
            .task { await refresh() }
            .waitingSheet(isPresented: $showAddPerson) {
                AddPersonSheet { name, role, email in
                    await submit(.addPerson(name: name, role: role, email: email))
                }
            }
            .waitingSheet(item: $linkingFor) { person in
                LinkDeviceSheet(person: person) { device in
                    await submit(.linkDevice(device: device, person: person.id))
                }
            }
            .waitingSheet(isPresented: $showReauth) {
                ReauthSheet(connection: connection)
            }
        }
    }

    private var pendingSection: some View {
        VStack(alignment: .leading, spacing: Theme.Spacing.sm) {
            Text("Waiting for an owner to approve")
                .font(.subheadline.weight(.semibold))
                .foregroundStyle(Theme.textSecondary)
                .padding(.horizontal, 4)

            ForEach(connection.adminRequests.filter { $0.status == .pending }) { req in
                VStack(alignment: .leading, spacing: Theme.Spacing.sm) {
                    HStack(alignment: .firstTextBaseline, spacing: Theme.Spacing.sm) {
                        Image(systemName: "clock.fill")
                            .font(.caption)
                            .foregroundStyle(Theme.attention)
                        Text(req.change.summary)
                            .font(.subheadline.weight(.semibold))
                            .foregroundStyle(Theme.textPrimary)
                        Spacer(minLength: 0)
                        Text(req.createdAt, format: .relative(presentation: .named))
                            .font(.caption)
                            .foregroundStyle(Theme.textSecondary)
                    }
                    if let detail = req.change.detail {
                        Text(detail)
                            .font(.footnote)
                            .foregroundStyle(Theme.textSecondary)
                    }
                    Text("Requested by \(req.requestedBy) · Waiting for an owner to approve")
                        .font(.caption)
                        .foregroundStyle(Theme.textSecondary)

                    HStack(spacing: Theme.Spacing.sm) {
                        Button("Approve") {
                            Task { await decide(req.id, decision: .approve) }
                        }
                        .buttonStyle(StyrmanPrimaryButtonStyle(fullWidth: true))
                        .disabled(busyRequestIds.contains(req.id))

                        Button("Deny") {
                            Task { await decide(req.id, decision: .deny) }
                        }
                        .buttonStyle(StyrmanDestructiveButtonStyle(fullWidth: true))
                        .disabled(busyRequestIds.contains(req.id))
                    }
                }
                .padding(Theme.Spacing.md)
                .styrmanCard(accentBar: Theme.attention)
            }
        }
    }

    private func personCard(_ person: TeamPerson) -> some View {
        VStack(alignment: .leading, spacing: Theme.Spacing.sm) {
            HStack(alignment: .top, spacing: Theme.Spacing.sm) {
                VStack(alignment: .leading, spacing: 2) {
                    HStack(spacing: Theme.Spacing.sm) {
                        Text(person.name)
                            .font(.headline.weight(.semibold))
                            .foregroundStyle(Theme.textPrimary)
                        rolePill(person.role)
                    }
                    if let email = person.email, !email.isEmpty {
                        Text(email)
                            .font(.footnote)
                            .foregroundStyle(Theme.textSecondary)
                    }
                }
                Spacer(minLength: 4)
                if connection.isTeamOwner {
                    Menu {
                        Menu("Change role") {
                            ForEach(["owner", "approver", "member", "viewer"], id: \.self) { role in
                                Button {
                                    Task { await submit(.setPersonRole(person: person.id, role: role)) }
                                } label: {
                                    if person.role == role {
                                        Label(role.capitalized, systemImage: "checkmark")
                                    } else {
                                        Text(role.capitalized)
                                    }
                                }
                                .disabled(person.role == role)
                            }
                        }
                        Button {
                            linkingFor = person
                        } label: {
                            Label("Link device…", systemImage: "iphone.badge.play")
                        }
                        Divider()
                        Button(role: .destructive) {
                            Task { await submit(.removePerson(person: person.id)) }
                        } label: {
                            Label("Remove person", systemImage: "person.badge.minus")
                        }
                    } label: {
                        Image(systemName: "ellipsis.circle")
                            .font(.title3)
                            .foregroundStyle(Theme.textSecondary)
                            .frame(minWidth: 44, minHeight: 44)
                            .contentShape(Rectangle())
                    }
                    .accessibilityLabel("Actions for \(person.name)")
                }
            }

            if !person.devices.isEmpty {
                VStack(alignment: .leading, spacing: 4) {
                    Text("Devices")
                        .font(.caption.weight(.semibold))
                        .foregroundStyle(Theme.textSecondary)
                    ForEach(person.devices) { device in
                        HStack(spacing: 6) {
                            Image(systemName: "iphone")
                                .font(.caption)
                                .foregroundStyle(Theme.textSecondary)
                            Text(device.name)
                                .font(.footnote)
                                .foregroundStyle(Theme.textPrimary)
                        }
                    }
                }
                .padding(.top, 2)
            }

            if !person.workspaces.isEmpty {
                VStack(alignment: .leading, spacing: 4) {
                    Text("Workspaces")
                        .font(.caption.weight(.semibold))
                        .foregroundStyle(Theme.textSecondary)
                    ForEach(person.workspaces) { ws in
                        HStack(spacing: 6) {
                            Image(systemName: "folder")
                                .font(.caption)
                                .foregroundStyle(Theme.textSecondary)
                            Text(ws.name)
                                .font(.footnote)
                                .foregroundStyle(Theme.textPrimary)
                            if ws.approver {
                                Text("Approver")
                                    .font(.caption2.weight(.semibold))
                                    .foregroundStyle(Theme.textSecondary)
                                    .padding(.horizontal, 6)
                                    .padding(.vertical, 2)
                                    .background(Theme.bubble, in: Capsule())
                            }
                        }
                    }
                }
                .padding(.top, 2)
            }
        }
        .padding(Theme.Spacing.lg)
        .frame(maxWidth: .infinity, alignment: .leading)
        .styrmanCard()
    }

    private func rolePill(_ role: String) -> some View {
        Text(role.capitalized)
            .font(.caption2.weight(.semibold))
            .foregroundStyle(Theme.textSecondary)
            .padding(.horizontal, 7)
            .padding(.vertical, 2)
            .background(Theme.bubble, in: Capsule())
    }

    private func refresh() async {
        loading = true
        defer { loading = false }
        await connection.refreshTeamState()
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

    private func decide(_ id: String, decision: AdminDecision) async {
        error = nil
        busyRequestIds.insert(id)
        defer { busyRequestIds.remove(id) }
        do {
            _ = try await connection.decideAdminRequest(id, decision: decision)
        } catch {
            self.error = error.localizedDescription
        }
    }
}

private struct AddPersonSheet: View {
    let onSubmit: (String, String, String?) async -> Void
    @Environment(\.dismiss) private var dismiss
    @State private var name = ""
    @State private var email = ""
    @State private var role = "member"
    @State private var submitting = false

    private var canSubmit: Bool {
        !name.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty && !submitting
    }

    var body: some View {
        NavigationStack {
            Form {
                Section {
                    TextField("Name", text: $name)
                    TextField("Email (optional)", text: $email)
                        .textInputAutocapitalization(.never)
                        .autocorrectionDisabled()
                        .keyboardType(.emailAddress)
                    Picker("Role", selection: $role) {
                        Text("Member").tag("member")
                        Text("Approver").tag("approver")
                        Text("Viewer").tag("viewer")
                        Text("Owner").tag("owner")
                    }
                } footer: {
                    Text("Creates an admin request that an owner must approve before taking effect.")
                }
            }
            .scrollContentBackground(.hidden)
            .background(Theme.canvas)
            .navigationTitle("Add person")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) { Button("Cancel") { dismiss() } }
                ToolbarItem(placement: .confirmationAction) {
                    Button("Request") {
                        submitting = true
                        let trimmedName = name.trimmingCharacters(in: .whitespacesAndNewlines)
                        let trimmedEmail = email.trimmingCharacters(in: .whitespacesAndNewlines)
                        Task {
                            await onSubmit(trimmedName, role, trimmedEmail.isEmpty ? nil : trimmedEmail)
                            dismiss()
                        }
                    }
                    .disabled(!canSubmit)
                }
            }
        }
    }
}

private struct LinkDeviceSheet: View {
    let person: TeamPerson
    let onSubmit: (String) async -> Void
    @Environment(\.dismiss) private var dismiss
    @State private var deviceId = ""
    @State private var submitting = false

    var body: some View {
        NavigationStack {
            Form {
                Section {
                    TextField("Device ID", text: $deviceId)
                        .textInputAutocapitalization(.never)
                        .autocorrectionDisabled()
                        .font(Theme.mono)
                } header: {
                    Text("Link device to \(person.name)")
                } footer: {
                    Text("Find device IDs with `styr devices` on your Mac. Creates an admin request for owner approval.")
                }
            }
            .scrollContentBackground(.hidden)
            .background(Theme.canvas)
            .navigationTitle("Link device")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) { Button("Cancel") { dismiss() } }
                ToolbarItem(placement: .confirmationAction) {
                    Button("Request") {
                        submitting = true
                        let id = deviceId.trimmingCharacters(in: .whitespacesAndNewlines)
                        Task {
                            await onSubmit(id)
                            dismiss()
                        }
                    }
                    .disabled(deviceId.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty || submitting)
                }
            }
        }
    }
}
