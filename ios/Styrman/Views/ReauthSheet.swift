// Calm reauthentication banner and sheet when a team-mode device must sign in again
// (e.g. after a role change or device relink).

import SwiftUI

/// Compact inline banner shown at the top of the list/settings when a machine needs reauth.
struct ReauthBanner: View {
    let connection: DaemonConnection
    let onSignIn: () -> Void

    var body: some View {
        HStack(spacing: Theme.Spacing.md) {
            Image(systemName: "person.badge.key.fill")
                .font(.title3)
                .foregroundStyle(Theme.attention)
            VStack(alignment: .leading, spacing: 2) {
                Text("Sign in again to keep using \(connection.host)")
                    .font(.subheadline.weight(.semibold))
                    .foregroundStyle(Theme.textPrimary)
                Text("Your role or device link changed on this Mac.")
                    .font(.caption)
                    .foregroundStyle(Theme.textSecondary)
            }
            Spacer(minLength: Theme.Spacing.sm)
            Button("Sign in", action: onSignIn)
                .buttonStyle(StyrmanPrimaryButtonStyle())
                .fixedSize()
        }
        .padding(Theme.Spacing.md)
        .styrmanCard(accentBar: Theme.attention)
    }
}

/// Interactive reauthentication sheet: POST /v1/reauth/challenge -> OIDC sign-in -> POST /v1/reauth.
struct ReauthSheet: View {
    let connection: DaemonConnection
    @Environment(\.dismiss) private var dismiss
    @State private var challenge: SignInChallenge?
    @State private var loading = false
    @State private var working = false
    @State private var error: String?
    @State private var customClientIDs: [String: String] = [:]

    var body: some View {
        NavigationStack {
            ScrollView {
                VStack(spacing: Theme.Spacing.lg) {
                    VStack(spacing: Theme.Spacing.sm) {
                        WheelMark(size: 52)
                        Text("Sign in again to keep using \(connection.host)")
                            .font(.title3.weight(.semibold))
                            .foregroundStyle(Theme.textPrimary)
                            .multilineTextAlignment(.center)
                        Text("Sign in with the same account linked to this device. Styrman will replace this device’s token automatically.")
                            .font(.footnote)
                            .foregroundStyle(Theme.textSecondary)
                            .multilineTextAlignment(.center)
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

                    if loading {
                        ProgressView("Starting sign-in…")
                            .padding(.vertical, Theme.Spacing.lg)
                    } else if let challenge {
                        VStack(spacing: Theme.Spacing.sm) {
                            ForEach(challenge.providers) { offer in
                                if let idp = offer.identityProvider {
                                    let resolved = resolvedClientID(for: offer, idp: idp)
                                    if resolved == nil {
                                        TextField("\(idp.displayName) OAuth Client ID", text: Binding(
                                            get: { customClientIDs[offer.provider] ?? "" },
                                            set: { customClientIDs[offer.provider] = $0 }
                                        ))
                                        .textInputAutocapitalization(.never)
                                        .autocorrectionDisabled()
                                        .font(Theme.mono)
                                        .padding(Theme.Spacing.sm)
                                        .background(Theme.bubble, in: RoundedRectangle(cornerRadius: Theme.Radius.control, style: .continuous))
                                    }
                                    Button {
                                        Task { await reauth(offer: offer, idp: idp, nonce: challenge.nonce) }
                                    } label: {
                                        if working {
                                            ProgressView().tint(Theme.onSolid)
                                        } else {
                                            Label("Sign in with \(idp.displayName)", systemImage: idp == .google ? "g.circle.fill" : "building.2.fill")
                                        }
                                    }
                                    .buttonStyle(StyrmanPrimaryButtonStyle(fullWidth: true))
                                    .disabled(working || resolvedClientID(for: offer, idp: idp) == nil)
                                }
                            }
                        }
                    } else {
                        Button("Try again") {
                            Task { await loadChallenge() }
                        }
                        .buttonStyle(StyrmanSecondaryButtonStyle(fullWidth: true))
                    }
                }
                .padding(24)
                .frame(maxWidth: 520)
                .frame(maxWidth: .infinity)
            }
            .background(Theme.canvas)
            .navigationTitle("Sign in again")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) { Button("Close") { dismiss() } }
            }
            .task {
                if challenge == nil { await loadChallenge() }
            }
        }
        .presentationDetents([.medium, .large])
    }

    private func resolvedClientID(for offer: SignInProvider, idp: IdentityProvider) -> String? {
        let fromServer = offer.clientId.trimmingCharacters(in: .whitespacesAndNewlines)
        if !fromServer.isEmpty { return fromServer }
        if let fromBundle = SignIn.clientID(for: idp) { return fromBundle }
        let fromUser = (customClientIDs[offer.provider] ?? "").trimmingCharacters(in: .whitespacesAndNewlines)
        return fromUser.isEmpty ? nil : fromUser
    }

    private func loadChallenge() async {
        guard let creds = connection.credentials else { return }
        loading = true
        error = nil
        defer { loading = false }
        do {
            challenge = try await TeamAPI.reauthChallenge(creds)
        } catch {
            self.error = error.localizedDescription
        }
    }

    private func reauth(offer: SignInProvider, idp: IdentityProvider, nonce: String) async {
        guard let creds = connection.credentials else { return }
        working = true
        error = nil
        defer { working = false }
        do {
            let token = try await SignIn.idToken(
                provider: idp,
                nonce: nonce,
                clientID: resolvedClientID(for: offer, idp: idp),
                authority: offer.authority
            )
            let updated = try await TeamAPI.reauth(creds, proof: SignInProof(provider: offer.provider, idToken: token))
            try connection.replaceCredentials(updated)
            dismiss()
        } catch SignInError.cancelled {
            // Cancelled by user; keep challenge intact.
        } catch {
            self.error = error.localizedDescription
            // A failed proof consumes the challenge per the guide: fetch a fresh one.
            challenge = nil
        }
    }
}
