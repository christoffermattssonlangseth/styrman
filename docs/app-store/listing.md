# Styrman — App Store Listing

Everything ready to copy-paste into App Store Connect.

## Metadata

| Field | Value | Notes |
| --- | --- | --- |
| **App Name** | `Styrman` | 7 / 30 chars. Fallbacks if taken: `Styrman — Agent Helm` (20), `Styrman: Agent Remote` (21), `Styrman Mobile` (14), `Styrman for Mac Agents` (22). |
| **Subtitle** | `Steer your Mac's coding agents` | 30 / 30 chars. |
| **Primary Category** | Developer Tools | |
| **Secondary Category** | Productivity | |
| **Copyright** | `© 2026 Christoffer Mattsson Langseth` | |
| **Support URL** | `https://getstyrman.app/support.html` | |
| **Marketing URL** | `https://getstyrman.app` | |
| **Privacy Policy URL** | `https://getstyrman.app/privacy.html` | |
| **Bundle ID** | `com.christoffermattssonlangseth.styrman` | From `ios/Signing.xcconfig`. |
| **Supported Platforms (iOS)** | iPhone only (`TARGETED_DEVICE_FAMILY = 1,6`) | No native iPad target; iPad screenshots are not required. |

### Promotional Text (156 / 170 chars)

```text
Approve commands, reply by text or voice, review card decks, and follow Claude Code, Codex, and Antigravity running on your Mac — straight from your iPhone.
```

### Keywords (98 / 100 chars)

```text
coding,agent,developer,terminal,shell,remote,mac,approval,voice,code,review,cli,companion,diff,dev
```

*(No competitor or third-party trademarks included.)*

### Description

```text
Styrman lets you steer Claude Code, Codex, and Antigravity agents running on your Mac from your iPhone. Leave your desk while your agents keep working, and step in only when they need you.

WHAT YOU CAN DO
• One list for every agent: See which sessions are working, waiting for approval, waiting for a reply, or done across your Macs.
• Approve exact commands: Review the command an agent wants to run and allow once, always, or deny — from the app or directly from an interactive notification.
• Reply by text or voice: Send follow-up prompts, tap suggested next steps, dictate messages with on-device speech recognition, or listen to replies read aloud with a distinct voice per agent.
• Follow a crew of helpers: Watch a lead agent coordinate helper sessions across Claude Code, Codex, and Antigravity, and jump between them in one tap.
• Swipe review card decks: Triage plots, images, or outputs with quick keep, reject, or skip gestures, and inspect results and file diffs in context.
• Open a terminal when needed: Check logs or run a quick command in your own login shell on your Mac (owner-only, off for others by default).
• Try it right away: Tap "Try a demo" on the first screen to explore simulated sessions, approvals, card decks, and a simulated terminal completely offline.

PRIVATE BY DESIGN
• Direct to your Mac: Your iPhone connects straight to your Mac over your own Tailscale network (WireGuard) or local network. Nothing goes through our servers except optional push notifications if you choose the Styrman push relay — and those carry only a short alert like "Codex · harbor needs your approval", never your code, commands, or replies.
• No account required: Personal use needs no sign-up or login. Pair with a one-time QR code from your Mac.
• Opt-in per session: Sessions stay invisible to your phone until you type /styr in them.

REQUIREMENTS
Styrman on iPhone pairs with the free, open-source Mac companion (styrd), installed via Homebrew:

  brew install christoffermattssonlangseth/styrman/styrman
  styr setup

Requires a Mac running macOS with Claude Code, Codex, or Antigravity, and Tailscale (or the same local network) to connect.
```

## Age Rating

Answer **None** to all content descriptors in App Store Connect:

- Cartoon or Fantasy Violence: None
- Realistic Violence: None
- Prolonged Graphic or Sadistic Realistic Violence: None
- Profanity or Crude Humor: None
- Mature/Suggestive Themes: None
- Horror/Fear Themes: None
- Medical/Treatment Information: None
- Alcohol, Tobacco, or Drug Use or References: None
- Simulated Gambling: None
- Sexual Content and Nudity: None
- Graphic Sexual Content and Nudity: None
- Contests: None
- Gambling: No
- Unrestricted Web Access: No
- User-Generated Content: No (app only connects to the user's own Mac)

Resulting rating: **4+**

## App Privacy

**Answer in App Store Connect:** **Data Not Collected**

### Verification & Reasoning

Verified against the iOS app source (`ios/Styrman/`, `ios/Shared/`, `ios/StyrmanNotify/`, `ios/Styrman/PrivacyInfo.xcprivacy`):

1. **No analytics, tracking, or ads:** `PrivacyInfo.xcprivacy` declares `NSPrivacyTracking = false` and `NSPrivacyCollectedDataTypes = []`. No third-party analytics, crash-reporting, or advertising SDKs are linked (only `SwiftTerm` for terminal rendering).
2. **All session data stays on the user's Mac:** Conversations, prompts, diffs, files, and results travel directly between the iPhone and the user's own Mac (`styrd`) over Tailscale/LAN. Nothing is sent to developer-operated servers.
3. **Diagnostics go only to the user's own Mac:** `Diagnostics.swift` subscribes to Apple's `MXMetricManager` (MetricKit) for crash, hang, and memory exit reports and uploads them exclusively via `POST /v1/diagnostics` to the user's paired Mac (`styr diagnostics`), never to us.
4. **Team sign-in tokens go only to the organisation's Mac:** In Team mode, `SignIn.swift` performs OpenID Connect (PKCE) via `ASWebAuthenticationSession` directly with Google or Microsoft and sends the resulting `id_token` directly to the organisation's own Mac (`styrd`). We never receive or store any identity data or tokens.
5. **Voice stays local:** `Voice.swift` requests on-device speech recognition (`requiresOnDeviceRecognition = true` when supported) and uses `AVSpeechSynthesizer` (or optional local voices on the user's paired Mac).
6. **Optional push relay:** The iOS app registers its APNs token only with the user's own Mac. If the Mac owner opts into the optional Styrman push relay (instead of supplying their own APNs key), the Mac forwards the APNs token and a short, code-free alert string (e.g., `"Codex · harbor needs your approval"`) through the relay to Apple APNs. Under Apple's App Privacy definitions, ephemeral real-time forwarding initiated by the user's Mac with no persistent user data or linking does not constitute developer data collection from the app.

## App Review Notes

Paste the following into the **App Review Information → Notes** field in App Store Connect:

```text
DEMO MODE (NO MAC OR ACCOUNT NEEDED)
Tap "Try a demo" on the first screen to open Demo Mac. Everything runs locally and offline on the iPhone with no Mac, pairing code, or account required:
- View the session list with working, needs-approval, waiting, and done sessions.
- Open "Reconnect tests" (Codex) to approve or deny a command, or "Offline indicator" (Claude) to answer a multiple-choice question.
- Open "Upload retries" (Claude) to see a lead agent with its crew of Codex and Antigravity helpers.
- Open "Release notes" (Antigravity) to try a conversation with suggested Next buttons.
- Tap "Review fluorescence spots" on the session list to swipe through the review card deck (Keep / Reject / Skip).
- Open the More (⋯) menu in any session or on the list to open the simulated terminal.
- Tap "Pair your Mac" in the top Demo banner to return to the pairing screen.

HOW THE APP WORKS
Styrman is a companion app for a free, open-source daemon (styrd, installed via Homebrew) running on the user's own Mac. The iPhone connects directly to the user's Mac over their own Tailscale network or local network after scanning a one-time QR code. No Styrman account is needed or offered.

TERMINAL ACCESS ("YOUR OWN TERMINAL")
The standalone login shell feature connects only to the user's own paired Mac. It is strictly owner-only by default; in Team mode, members and viewers can never open a terminal, and approvers only if the Mac's owner explicitly enables it on the Mac.

TEAM SIGN-IN & GUIDELINE 4.8 (SIGN IN WITH APPLE)
Personal use of Styrman has no account and no login at all. The app includes optional OpenID Connect sign-in with Google and Microsoft Entra ID solely for organisations running styrd in Team mode on their own Mac, where the organisation requires employees to authenticate with their existing work account to pair with that company Mac. The ID token is sent directly to the organisation's Mac — Styrman itself creates no user account and runs no authentication server. Under Guideline 4.8, Sign in with Apple is not required because (1) personal use has no account/login, and (2) Team mode is an enterprise/business workflow requiring sign-in with an existing organisation account.
```

## Screenshots (6.9" iPhone — 1320 × 2868)

Captured from the iPhone 18 Pro Max simulator in Light Mode with clean status bar (`9:41`, full battery/signal), using Demo Mac:

| # | File | Caption |
| --- | --- | --- |
| 1 | `screenshots/01-session-list.png` | Every coding agent on your Mac, in one live list. |
| 2 | `screenshots/02-approval.png` | Approve or deny exact commands with a single tap. |
| 3 | `screenshots/03-next-steps.png` | Follow replies and send suggested next steps on the go. |
| 4 | `screenshots/04-crew.png` | Watch a lead agent coordinate a crew of helpers. |
| 5 | `screenshots/05-card-deck.png` | Swipe through review card decks to keep, reject, or skip. |
| 6 | `screenshots/06-terminal.png` | Drop into a full terminal on your Mac whenever you need it. |
