import SwiftUI

/// The screen a `styrman://form/…` or `styrman://new…` link opens: the Forms run screen or
/// the New Session sheet, prefilled. It only fills things in; the owner presses Run / Start.
/// With several Macs it asks which one first (links carry no host).
struct AppLinkSheet: View {
    let request: Machines.RequestedAppLink
    var openSession: (String, DaemonConnection) -> Void
    @Environment(Machines.self) private var machines
    @Environment(\.dismiss) private var dismiss
    @State private var picked: DaemonConnection?

    var body: some View {
        switch request.result {
        case .failure(let error):
            notice(error.message)
        case .success(let link):
            if machines.all.isEmpty {
                notice("Pair a Mac with Styrman first.")
            } else if let connection = picked ?? (machines.several ? nil : machines.all.first) {
                screen(for: link, on: connection)
            } else {
                chooser
            }
        }
    }

    @ViewBuilder private func screen(for link: AppLink, on connection: DaemonConnection) -> some View {
        switch link {
        case .form(let slug, let checkout, let values):
            LinkedFormScreen(slug: slug, prefill: AppLinkPrefill(checkout: checkout, values: values),
                             connection: connection) { openSession($0, connection) }
                .macRunSheetSize()
        case .pairApp(let pair):
            AppPairSheet(flow: AppPairFlow(link: pair, approve: { try await connection.approveAppPairing($0) },
                                           open: { AppPairFlow.systemOpen($0) },
                                           deny: { connection.denyAppPairing($0) }),
                         mac: connection.host)
                .macSheet(width: 460, height: 560)
        case .newSession(let agent, let dir, let prompt):
            NewSessionView(link: NewSessionLink(agent: agent, dir: dir, prompt: prompt), linkMachine: connection)
                .macSheet(width: 520, height: 580)
        }
    }

    private var chooser: some View {
        NavigationStack {
            List {
                Section {
                    ForEach(machines.all.indices, id: \.self) { i in
                        let machine = machines.all[i]
                        Button {
                            picked = machine
                        } label: {
                            // Two Macs can share a name: the id tells them apart.
                            VStack(alignment: .leading) {
                                Text(machine.host)
                                if let id = machine.credentials?.deviceId {
                                    Text(String(id.prefix(8))).font(.caption).foregroundStyle(.secondary)
                                }
                            }
                        }
                    }
                } header: {
                    Text("Open this link on which Mac?")
                } footer: {
                    Text("The link doesn't say. Nothing starts until you press Run or Start.")
                }
            }
            .navigationTitle("Opened from a link")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar { ToolbarItem(placement: .cancellationAction) { Button("Cancel") { dismiss() } } }
        }
        .macSheet(width: 440, height: 400)
    }

    private func notice(_ message: String) -> some View {
        NavigationStack {
            VStack(spacing: 12) {
                Image(systemName: "link.badge.plus").font(.largeTitle).foregroundStyle(Theme.textSecondary)
                Text(message).multilineTextAlignment(.center)
            }
            .padding()
            .frame(maxWidth: .infinity, maxHeight: .infinity)
            .background(Theme.canvas)
            .navigationTitle("Link not opened")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar { ToolbarItem(placement: .cancellationAction) { Button("Done") { dismiss() } } }
        }
        .macSheet(width: 440, height: 300)
    }
}

/// Shows the prefilled screen when a link arrives (one modifier, to keep the session
/// list's sheet chain from growing a type any deeper).
struct AppLinkPresenter: ViewModifier {
    @Environment(Machines.self) private var machines
    @State private var shown: Machines.RequestedAppLink?

    func body(content: Content) -> some View {
        content
            .onChange(of: machines.requestedAppLink, initial: true) { _, request in
                guard let request else { return }
                machines.requestedAppLink = nil
                shown = request
            }
            .waitingSheet(item: $shown) { request in
                AppLinkSheet(request: request) { id, conn in
                    // Only close this link's own sheet (a newer link may be up by now).
                    if shown?.id == request.id { shown = nil }
                    machines.request(id, on: conn)
                }
            }
    }
}

/// Finds the form a link names (by its folder and slug, among the forms the Mac lists) and
/// shows its run screen prefilled. A folder with no forms is a folder Styrman doesn't know.
private struct LinkedFormScreen: View {
    let slug: String
    let prefill: AppLinkPrefill
    let connection: DaemonConnection
    let openSession: (String) -> Void
    @Environment(\.dismiss) private var dismiss
    @State private var form: SavedRunForm?
    @State private var problem: String?

    var body: some View {
        NavigationStack {
            Group {
                if let form {
                    SavedRunFormView(form: form, connection: connection, prefill: prefill, openSession: openSession)
                } else if let problem {
                    Text(problem).multilineTextAlignment(.center).padding()
                        .frame(maxWidth: .infinity, maxHeight: .infinity)
                } else {
                    ProgressView("Loading the form")
                }
            }
            .toolbar { ToolbarItem(placement: .cancellationAction) { Button("Done") { dismiss() } } }
        }
        .task(id: connection.state == .connected) {
            guard connection.state == .connected else { problem = "Not connected to your Mac."; return }
            problem = nil
            do {
                guard case .list(let forms) = try await connection.formRequest(.list) else {
                    problem = "The Mac returned an unexpected forms response."
                    return
                }
                let here = forms.filter { AppLinkFolder.isKnown(prefill.checkout, among: [$0.reference.repo]) }
                if here.isEmpty {
                    problem = AppLinkFolder.unknownMessage + ": " + prefill.checkout
                } else if let match = here.first(where: { $0.reference.slug == slug }) {
                    form = match
                } else {
                    problem = "There is no form “\(slug)” in \(prefill.checkout)."
                }
            } catch is CancellationError {
            } catch {
                problem = error.localizedDescription
            }
        }
    }
}

/// "Let Lunta run Claude and Codex in ~/Lunta Agent on <Mac>?" with what it can and can't do.
/// Allow asks the Mac for a one-time code and opens the app's callback; Cancel (or closing
/// the sheet unanswered) refuses: the app's callback gets `error=refused`.
struct AppPairSheet: View {
    @State var flow: AppPairFlow
    let mac: String
    @Environment(\.dismiss) private var dismiss

    var body: some View {
        NavigationStack {
            List {
                Section {
                    Text(AppPairing.question(for: flow.link, mac: mac)).font(.headline)
                }
                Section("It can") { ForEach(AppPairing.canDo, id: \.self) { Label($0, systemImage: "checkmark") } }
                Section("It can't") { ForEach(AppPairing.cannotDo, id: \.self) { Label($0, systemImage: "xmark") } }
                Section {
                    switch flow.state {
                    case .failed(let message): Text(message).foregroundStyle(.red)
                    case .done: Text("Allowed. Opening \(flow.link.appName).")
                    case .refused: Text("Refused. Opening \(flow.link.appName) to say so.")
                    default: Text(AppPairing.footnote)
                    }
                }
                .font(.footnote)
            }
            .navigationTitle("Allow \(flow.link.appName)?")
            .navigationBarTitleDisplayMode(.inline)
            // Swiped away while still asking: that is a refusal too.
            .onDisappear { flow.refuse() }
            .toolbar {
                ToolbarItem(placement: .cancellationAction) { Button("Cancel") { flow.refuse(); dismiss() } }
                ToolbarItem(placement: .confirmationAction) {
                    Button("Allow") { Task { await flow.allow(); if flow.state == .done { dismiss() } } }
                        .disabled(!flow.canAllow)
                }
            }
        }
    }
}
