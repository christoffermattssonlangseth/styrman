# Styrman: notes for agents

Styrman shares coding-agent sessions (Claude, Codex, agy) with a phone/Mac app: approvals, prompts, status, push. Rust workspace plus a SwiftUI app. Read this before exploring; most questions are answered below. Deeper docs: `docs/design.md` (architecture, protocol), `docs/development.md`, `docs/guide.md`, `docs/jobs.md`, `docs/night-runs.md`, `docs/card-deck.md`.

## Rules

- Work in your own git worktree. Never edit the main checkout. Use your own `CARGO_TARGET_DIR` (e.g. `/private/tmp/<you>-target`; delete it when done) and, for Xcode, your own `-derivedDataPath` (outside the repo).
- Never build iOS into `ios/build` (it was committed once). `DerivedData/` and `ios/build/` are git-ignored but keep build output out of the repo anyway.
- **Never run `hook_e2e`** (`crates/styr/tests/hook_e2e.rs`): it drives a real agent and hangs. Also skip `live_claude` and `wrapper_e2e` unless asked. That is why the check commands use `--exclude styr` plus `-p styr --bins`.
- Tests must not start real agents or touch `~/.claude`, `~/.codex`, `~/.gemini` or the real Styrman data dir. Use `styr-testkit` (in-process daemon, `STYR_HOME` in a tempdir, fake agent/phone) and record fixtures under `tests/fixtures/`. Slash commands in live sessions can change the user's real config.
- Commits: plain messages, no AI attribution lines (no `Co-Authored-By`, no "Generated with"). Do not push or merge unless asked.
- Keep old apps working: the protocol is additive (see below).

## Run tests: `scripts/check`

Prints only failing tests (with panic/assert lines), compiler errors with file:line, and one summary line per suite. Exit non-zero on failure.

```sh
scripts/check          # Rust tests: cargo test --workspace --exclude styr, then -p styr --bins
scripts/check build    # compile only (cargo test --no-run; add `app` to also build the app)
scripts/check app      # iOS unit tests (xcodegen if needed, available iPhone simulator, $DERIVED_DATA or a temp dir)
```

Honors an existing `CARGO_TARGET_DIR`. Run a single test with plain `cargo test -q -p styrd <name>`.

## Crates

| Crate | What it is |
|---|---|
| `crates/styr-core` | Shared types, no I/O logic: event model (`event.rs`), status reducer (`status.rs`), adapter trait, local IPC (`ipc.rs`), **phone protocol** (`phone.rs`: `ClientMsg`, `ServerMsg`), plus shared data models (budget, night, jobs, deck, results, team, size). `tests/wire_shape.rs` pins the JSON shapes. |
| `crates/styrd` | The daemon (library + `main.rs`; tests run it in-process). SQLite store, permission broker, phone API (HTTP/WebSocket), push, jobs, nights. |
| `crates/styr` | The CLI users and hooks call: launcher/wrapper (`launch.rs`, `pty.rs`), `hook.rs`, pairing, service install, `show`, `deck`, `night`, `jobs`, `notes`. Talks to styrd over a unix socket. |
| `crates/styr-testkit` | Test helpers: in-process daemon, hook runner, `styr-fake-agent`, `styr-fake-phone`. |
| `crates/adapters/*` | `claude`, `agy`, `codex` (hook/protocol → events), `pty` (stub). |
| other | `plugins/` (Claude plugin), `ios/` (app), `android/`, `relay/` (push relay), `site/`, `packaging/`. |

## styrd modules by area (`crates/styrd/src`)

| Area | Modules |
|---|---|
| Daemon core, sessions | `daemon.rs` (registry, status, event bus; biggest file), `store.rs` (SQLite), `agent_watch.rs`, `resume.rs`, `handoff.rs`, `follow.rs`, `live.rs` |
| Launcher, terminals | `launcher.rs` (start sessions from the phone), `terminals.rs` (agents inside `styr <agent>` wrapper), `shells.rs` (user's own shell), `prompts.rs` (phone prompts via wait hook), `quick.rs`, `models.rs` |
| Permissions, policy, learning | `permissions.rs` (blocking broker), `gatekeeper.rs`, `policy.rs` (team modes/roles/actions), `learn.rs` + `learn_store.rs` (approvals that learn), `auth.rs`, `idp.rs` (OIDC) |
| Jobs | `jobs.rs` (scheduler/runs), `jobs_config.rs` (`.styrman/jobs.toml`), `jobs_store.rs`, `jobs_watch.rs` |
| Nights | `night.rs`, `night_plan.rs`, `night_guard.rs`, `night_sandbox.rs`, `night_explore*.rs`, `night_store.rs`, `night_stats.rs`, `night_chart.rs`, `night_api.rs` |
| Worktrees, branches | `worktrees.rs` (git ops for jobs/isolated sessions), `session_branches.rs` + `branch_store.rs`, `checkpoints.rs`, `changes.rs` |
| Budget, usage, sizes | `budget.rs`, `usage.rs`, `sizes.rs` + `size_store.rs` (model by task size) |
| Deck | `deck.rs`, `deck_api.rs` (card decks) |
| Results | `results.rs`, `results_store.rs`, `results_api.rs`, `shown.rs` (`styr show`) |
| Team, workspace | `team.rs` (largest), `team_store.rs`, `workspace_store.rs`, `claim_store.rs`, `peers.rs` |
| Push | `push.rs` (APNs, relay), `fcm.rs`, `digest.rs`, `morning.rs`, `briefs.rs` |
| Checks, notes | `checks.rs` + `checks_store.rs` ("Done, checked"), `notes.rs` + `notes_store.rs`, `ideas.rs`, `diagnostics.rs`, `files.rs`, `uploads.rs`, `speech.rs`, `sail.rs` |
| IPC, API | `ipc.rs` (unix socket for `styr`), `api.rs` (phone API: `/v1/health`, `/v1/pair`, `/v1/ws`, HTTP endpoints), `lan.rs` (LAN fallback) |

Integration tests live in `crates/styrd/tests/` (shared setup in `tests/common`).

## Adding a phone protocol message, end to end

1. `crates/styr-core/src/phone.rs`: add a variant to `ClientMsg` (phone → daemon) and/or `ServerMsg` (daemon → phone). Serde is `tag = "type"`, snake_case. New fields on existing variants must be `#[serde(default)]` (plus `skip_serializing_if` for options) so old apps and old daemons still parse.
2. `crates/styrd/src/api.rs`: for a `ClientMsg`, add its policy need in `need()` (~line 2915), an audit entry in `audit_entry()` if it steers an agent, and the handler arm in `handle_client()`. Reply with the `ServerMsg`. Large features get their own module and store (see the table) and are called from there. HTTP-style endpoints (decks, results, nights) live in `*_api.rs`.
3. `ios/Styrman/Model/Protocol.swift`: add the case to `ClientMsg` (Encodable) and/or `ServerMsg` (Decodable; unknown `type` already decodes to `.unknown`, so never remove or rename existing cases). Bigger features have their own file in `ios/Styrman/Model/` (`*Protocol.swift`) and `Services/*API.swift`. Handle the new `ServerMsg` in `Services/DaemonConnection.swift`.
4. Tests: a Rust test in `crates/styrd/tests/` (in-process daemon + fake phone), a shape test if it is wire-critical, and a Swift test in `ios/StyrmanTests/` (e.g. `ProtocolTests.swift`). Android (`android/`) ignores unknown messages.
5. Document user-visible features in `README.md` / `docs/guide.md`.

## iOS / Mac app (`ios/`)

- Targets: `Styrman` (iOS + Mac Catalyst), `StyrmanMac` (native Mac, `ios/Mac/`), `StyrmanNotify`, `StyrmanNotifyUI`, `StyrmanWidgets`, tests `StyrmanTests`, `StyrmanMacTests`. Schemes `Styrman`, `StyrmanMac`.
- `ios/Styrman/Views/` SwiftUI views; `Model/` protocol types and view-models; `Services/` connection, APIs, voice, pairing; `App/` entry point; `ios/Shared/` code shared with extensions and Mac; `ios/Mac/` native Mac views.
- The Xcode project is **generated**: edit `ios/project.yml`, then `cd ios && xcodegen`. Sources are picked up by folder, so adding a Swift file means re-running xcodegen. `Styrman.xcodeproj/project.pbxproj` is committed, but regeneration produces noisy diffs: if you added no files, `git checkout ios/Styrman.xcodeproj`. If you did add files, commit the regenerated project.
- Signing comes from `ios/Signing.xcconfig` (override in git-ignored `Signing.local.xcconfig`).
- Tests: `scripts/check app`, or `xcodebuild -scheme Styrman -destination 'platform=iOS Simulator,name=<an available iPhone>' -derivedDataPath <own dir> test`.
