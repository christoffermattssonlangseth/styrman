import AppKit
import SwiftUI

/// Native macOS pairing screen: detects a local styrd on loopback, or lets the user
/// paste a `styrman://pair` link from `styr pair`.
struct MacPairingView: View {
    @Environment(Machines.self) private var machines
    @Environment(\.dismiss) private var dismiss
    let adding: Bool

    @State private var pastedLink = ""
    @State private var localDetected = false
    @State private var pairing = false
    @State private var error: String?
    @State private var confirmLink: PairingLink?

    var body: some View {
        VStack(alignment: .leading, spacing: 18) {
            HStack(spacing: 12) {
                WheelMark(size: 36)
                VStack(alignment: .leading, spacing: 2) {
                    Text(adding ? "Add a Mac" : "Connect to Styrman")
                        .font(.title2.weight(.semibold))
                    Text("Pair with styrd on this Mac or another Mac on your tailnet.")
                        .font(.callout)
                        .foregroundStyle(.secondary)
                }
            }

            if localDetected {
                GroupBox {
                    HStack(spacing: 10) {
                        Circle()
                            .fill(Theme.live)
                            .frame(width: 8, height: 8)
                        VStack(alignment: .leading, spacing: 2) {
                            Text("Local styrd detected on this Mac")
                                .font(.callout.weight(.medium))
                            Text("Run `styr pair` in Terminal, then paste the pairing link below.")
                                .font(.caption)
                                .foregroundStyle(.secondary)
                        }
                        Spacer()
                    }
                    .padding(4)
                }
            }

            VStack(alignment: .leading, spacing: 6) {
                Text("Pairing link or code")
                    .font(.callout.weight(.medium))
                HStack(spacing: 8) {
                    TextField("styrman://pair?ws=…&code=…", text: $pastedLink)
                        .textFieldStyle(.roundedBorder)
                        .font(.system(.body, design: .monospaced))
                    Button("Paste") {
                        if let s = NSPasteboard.general.string(forType: .string) {
                            pastedLink = s.trimmingCharacters(in: .whitespacesAndNewlines)
                        }
                    }
                    .buttonStyle(.bordered)
                }
                Text("Run `styr pair` on the Mac you want to connect to and copy the pairing link.")
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }

            if let error {
                Label(error, systemImage: "exclamationmark.triangle.fill")
                    .font(.callout)
                    .foregroundStyle(Theme.error)
            }

            Spacer()

            HStack {
                if adding {
                    Button("Cancel") { dismiss() }
                        .keyboardShortcut(.cancelAction)
                }
                Spacer()
                Button(pairing ? "Connecting…" : "Pair") {
                    submitLink()
                }
                .buttonStyle(.borderedProminent)
                .disabled(pairing || pastedLink.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
                .keyboardShortcut(.defaultAction)
            }
        }
        .padding(24)
        .frame(minWidth: 440, idealWidth: 480, minHeight: 300, idealHeight: 340)
        .task {
            await probeLocalDaemon()
        }
        .waitingSheet(item: $confirmLink) { link in
            MacConfirmPairingSheet(link: link)
        }
    }

    private func probeLocalDaemon() async {
        // Check common local styrd loopback port (4719) or ~/.styrman socket presence.
        let home = FileManager.default.homeDirectoryForCurrentUser
        let sock = home.appendingPathComponent(".styrman/styrd.sock").path
        if FileManager.default.fileExists(atPath: sock) {
            localDetected = true
            return
        }
        if let url = URL(string: "http://127.0.0.1:4719/health") {
            var req = URLRequest(url: url)
            req.timeoutInterval = 1.0
            if let (_, resp) = try? await URLSession.shared.data(for: req),
               let http = resp as? HTTPURLResponse, (200..<500).contains(http.statusCode) {
                localDetected = true
            }
        }
    }

    private func submitLink() {
        let trimmed = pastedLink.trimmingCharacters(in: .whitespacesAndNewlines)
        guard let url = URL(string: trimmed), let link = PairingLink(url: url) else {
            error = "Paste a full `styrman://pair?…` link from `styr pair`."
            return
        }
        if link.requiresSignIn {
            confirmLink = link
            return
        }
        pairing = true
        error = nil
        Task {
            defer { pairing = false }
            do {
                try await machines.pair(with: link, deviceName: Pairing.deviceName)
                if adding { dismiss() }
            } catch {
                self.error = error.localizedDescription
            }
        }
    }
}

/// Confirms a `styrman://pair` link (including Team Mode OIDC sign-in when `signin=1`).
struct MacConfirmPairingSheet: View {
    @Environment(Machines.self) private var machines
    @Environment(\.dismiss) private var dismiss
    let link: PairingLink

    @State private var challenge: SignInChallenge?
    @State private var busy = false
    @State private var error: String?

    var body: some View {
        VStack(alignment: .leading, spacing: 16) {
            Text("Pair with \(link.host ?? link.wsURL.host() ?? "Mac")?")
                .font(.headline)
            Text("Code: \(link.code)")
                .font(.system(.callout, design: .monospaced))
                .foregroundStyle(.secondary)

            if link.requiresSignIn {
                if let challenge {
                    VStack(alignment: .leading, spacing: 8) {
                        Text("This Mac requires team sign-in before pairing.")
                            .font(.callout)
                            .foregroundStyle(.secondary)
                        ForEach(challenge.providers) { p in
                            let label = IdentityProvider(rawValue: p.provider)?.displayName ?? p.provider.capitalized
                            Button("Sign in with \(label)") {
                                pairWithSignIn(provider: p, nonce: challenge.nonce)
                            }
                            .buttonStyle(.borderedProminent)
                            .disabled(busy)
                        }
                    }
                } else {
                    ProgressView("Checking sign-in providers…")
                        .controlSize(.small)
                }
            }

            if let error {
                Text(error).font(.caption).foregroundStyle(Theme.error)
            }

            HStack {
                Spacer()
                Button("Cancel") { dismiss() }
                    .keyboardShortcut(.cancelAction)
                if !link.requiresSignIn {
                    Button(busy ? "Pairing…" : "Pair") {
                        pairDirect()
                    }
                    .buttonStyle(.borderedProminent)
                    .disabled(busy)
                    .keyboardShortcut(.defaultAction)
                }
            }
        }
        .padding(20)
        .frame(width: 400)
        .task {
            guard link.requiresSignIn else { return }
            do {
                challenge = try await TeamAPI.pairChallenge(httpBase: link.httpBase, code: link.code)
            } catch {
                self.error = error.localizedDescription
            }
        }
    }

    private func pairDirect() {
        busy = true
        error = nil
        Task {
            defer { busy = false }
            do {
                try await machines.pair(with: link, deviceName: Pairing.deviceName)
                dismiss()
            } catch {
                self.error = error.localizedDescription
            }
        }
    }

    private func pairWithSignIn(provider: SignInProvider, nonce: String) {
        guard let idp = IdentityProvider(rawValue: provider.provider) else {
            error = "Unsupported sign-in provider: \(provider.provider)"
            return
        }
        busy = true
        error = nil
        Task {
            defer { busy = false }
            do {
                let token = try await SignIn.idToken(
                    provider: idp,
                    nonce: nonce,
                    clientID: provider.clientId,
                    authority: provider.authority
                )
                let proof = SignInProof(provider: provider.provider, idToken: token)
                try await machines.pair(with: link, deviceName: Pairing.deviceName, proof: proof)
                dismiss()
            } catch {
                self.error = error.localizedDescription
            }
        }
    }
}
