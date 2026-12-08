# Team Workspaces — Current Rules & Hardening Audit

This document records the authorization and workspace-scoping rules **as currently implemented** across `styrd`, `styr`, and the iOS app (at branch `workspaces` base `17fe7b2`), followed by the holes found during hardening.

---

## 1. Personal Mode vs. Team Mode

| Aspect | Personal mode (`Mode::Personal`, default) | Team mode (`Mode::Team`) |
| --- | --- | --- |
| Device auth | Valid non-revoked bearer token (`sd1.<id>.<secret>`) | Same, plus device must be linked to an active (`removed = 0`) person and `reauth_required = 0` |
| Role / workspace checks | All actions allowed (even unlinked devices or viewers) | Fail-closed: unlinked, revoked, removed-person, or reauth-required devices are denied (`403` / WS `Error`) |
| Team HTTP routes (`/v1/people`, `/v1/workspaces`, `/v1/admin/*`, `/v1/claims*`) | Return `404` (`team mode is not enabled`) | Enabled for authorized linked devices |
| Pairing | Legacy 10-char code (`styr pair`), optional `--person` | If Google/Microsoft OIDC configured, sign-in challenge + ID token required; otherwise `styr pair --person <person>` |
| Workspace auto-allow / deny rules | Ignored (`auto_decide_permission` returns `None`) | Evaluated on incoming `PermissionRequest` hooks before waiting for phones |
| Terminals (`Shells`) | Shared across all of the user's devices (`owner = ""`) | Scoped per person (`owner = person.id`); only owners (and approvers when `styr team terminals allow`) may use them |
| Push notifications | Sent to all active devices with push enabled | Routed by session owner, workspace approvers, and owners (`can_receive_notification`, `can_receive_admin`) |
| Pipeline task dispatch (`claim_task`) | Any worker in matching folder claims any queued task | Tasks without `submitted_by` are skipped; member tasks only dispatch to that member's own worker; approver/owner tasks dispatch to any matching worker |

---

## 2. Folder Resolution: Inside, Outside, and Nested Workspaces

- **Registration (`AddWorkspace`)**: Requires an absolute path; `canonicalize()` resolves symlinks and verifies `is_dir()`. Stored with `UNIQUE(path)`.
- **Matching (`Store::workspace_for_path`)**: Filters workspaces where `path.starts_with(&workspace.path)` (component-wise via `std::path::Path::starts_with`, preventing `/work/app` from matching `/work/app2`), and picks the **deepest** match (`max_by_key(|w| w.path.components().count())`).
  - **Nested workspaces**: Inner workspace completely overrides outer workspace (membership, approvers, allow-list, and approval rules are **not** inherited from the parent workspace).
  - **Outside any workspace**: `workspace = None` (`WorkspaceAccess { exists: false, member: false, approver: false }`).
- **Start-time resolution (`Daemon::resolve_workspace`)**: Calls `path.canonicalize()`. Returns `Ok(None)` if not a directory or `NotFound`.
- **Session resolution (`Daemon::session_workspace`)**: Uses `session.cwd`. Calls `path.canonicalize()`; on `NotFound` (deleted/renamed folder), falls back to lexical normalization (`pipeline::folder(&path)`).
- **Hook `cwd` updates (`Store::upsert_session`)**: If a hook reports a new `cwd` that is a subfolder of the existing `session.cwd`, `upsert_session` keeps the original `session.cwd` so `cd ios` does not rename the session. (Note: this currently also keeps the outer `cwd` when `cd`ing into a nested workspace — tracked as a hole below.)
- **Workspace approval rules (`evaluate_workspace_rules`)**:
  1. Longest matched command/tool prefix wins (prefix beats tool-kind-only).
  2. Specific `tool_kind` beats `"any"`.
  3. At equal specificity: `Deny` > `Approver` > `Member` > `AutoAllow`.
  4. Precedence over legacy allow-list: if any workspace approval rule matches, it takes precedence over `workspace_allow`; otherwise `policy::permission_allowed(&workspace.allow, tool)` is checked.

---

## 3. Authorization Matrix (Team Mode)

Roles (ordered): `Viewer < Member < Approver < Owner`.
An **Unknown / Unlinked / Revoked / Reauth-required device** is denied for **every** action (`401` if invalid/revoked token on HTTP/WS, `403` if unlinked/removed/reauth-required).

### Abbreviations
- **WS**: Target folder resolves to a registered workspace (`exists = true`).
- **No-WS**: Target folder is outside any workspace (`exists = false`).
- **WS-Member**: Person is in `workspace_people` for that workspace.
- **WS-Approver**: Person is in `workspace_people` with `approver = 1` AND global role is not `Viewer`.
- **Own**: `session.started_by == Some(person.id)` (or `task.submitted_by == Some(person.id)`).

| Action | Owner | Approver | Member | Viewer | Unknown / Unlinked / Reauth |
| --- | --- | --- | --- | --- | --- |
| **Read** (`ListSessions`, `Subscribe`, `GetChanges`, `GetRules`, `GetIdeas`, `GetBriefs`, `GetDigest`, `ListTasks`, `ListFolders`, `/v1/people`, `/v1/workspaces`, `/v1/claims` GET, `/v1/live`, `/v1/brief`, `/v1/file`, `/v1/mentioned`, `/v1/speech`) | Always | Always | Always | Always | Denied |
| **Start session / Create folder / Add task** (`StartSession`, `CreateFolder`, `AddTask`) — **WS** | Always | Only if WS-Member | Only if WS-Member | Denied | Denied |
| **Start session / Create folder / Add task** — **No-WS** | Always | Denied | Denied | Denied | Denied |
| **Send prompt / Steer** (`SendPrompt`, `SetBrief`, `SetWorker`, `ReopenSession`, `TerminalInput`, `TerminalResize`, `PressKeys`, `Interrupt`, `Rename`, `EndSession`, `SetMode`, `SetModel`, `SetSharing`, `upload`, `prompt_from_notification`, `AskUserQuestion`) — **WS** | Always | If Own **or** WS-Approver | If Own *(bug: even if removed from WS)* | Denied | Denied |
| **Send prompt / Steer** — **No-WS** | Always | Always | If Own | Denied | Denied |
| **Approve command** (`ResolvePermission` WS/HTTP) — **WS, allow-listed or `Member`/`AutoAllow` rule** | Always | If WS-Approver **or** Own | If Own *(bug: even if removed from WS)* | Denied | Denied |
| **Approve command** — **WS, not allow-listed or `Approver` rule** | Always | Only if WS-Approver | Denied | Denied | Denied |
| **Approve command** — **No-WS** | Always | Denied | Denied | Denied | Denied |
| **Auto-allow / Deny rule** (`process_hook` → `auto_decide_permission`) | Automatic (`AutoAllow` → `AllowOnce`, `Deny` → `RejectOnce`; both `AutoAllow` and `Member` block shell chaining unless `allow_shell_chaining = true`) | Same | Same | Same | N/A |
| **Commit / Revert** (`Commit`, `RevertTurn`) — **WS** | Always | Only if WS-Approver | Denied | Denied | Denied |
| **Commit / Revert** — **No-WS** | Always | Denied | Denied | Denied | Denied |
| **Claim Inbox item** (`claim_item`, `add_claim_note`) | Any open Session / Deck / AdminRequest | Any open Session / Deck / *(bug: AdminRequest)* | Any open Session / Deck / *(bug: AdminRequest)* | Denied | Denied |
| **Unclaim / Hand off Inbox item** (`unclaim_item`, `hand_off_item`) | Any claim (cannot hand off to Viewer) | Any claim (cannot hand off to Viewer) | Only own claim (cannot hand off to Viewer) | Denied | Denied |
| **Open / use terminal** (`OpenShell`, `ListShells`, `AttachShell`, `ShellInput`, `ShellResize`, `CloseShell`) | Always (own shells only) | Only when `styr team terminals allow` (own shells only) | Denied | Denied | Denied |
| **Update / Cancel / Requeue task** (`UpdateTask`, `CancelTask`, `RequeueTask`) | Any task | Any task *(not scoped to WS)* | Only Own task | Denied | Denied |
| **Standing rules / Ideas / Pause pipeline** (`SetRule`, `SaveIdea`, `DeleteIdea`, `SetPipelinePaused`) | Always | Always (`Need::Approve`) | Denied | Denied | Denied |
| **Admin requests (phone)** (`GET/POST /v1/admin/requests`, `POST /v1/admin/requests/{id}/decision`) | Always (may approve own request; must leave ≥1 owner in team mode) | Denied | Denied | Denied | Denied |
| **Admin changes (Mac CLI)** (`styr people`, `styr workspace`, `styr rules workspace`, `styr team`) | Local Mac user applies directly (`apply_admin_direct`), disconnects all phones | N/A (local Mac) | N/A | N/A | N/A |

---

## 4. Holes Identified for Hardening

1. **Fixed in `1891bce`**. The workspace approval test finds the owner by role, so people created in the same millisecond can sort in either order.
2. **Fixed in `450a3e3`**. Both `AutoAllow` and `Member` rules check shell chaining, including single `&`, process substitution, and redirections. Rules that explicitly enable chaining still match. The legacy allow-list uses the same chaining check and retains its additional shell syntax checks.

All holes are fixed, in the order 5, 3, 6, 4, 7–10. The end-to-end team scenario is in `1b16a87` (`team::scenario_tests`); it also found that a demoted approver kept approving through the workspace approver flag, which now counts only with the approver or owner role.

3. **Fixed in `504b41b`**. Sessions record their current folder (schema v17); policy checks the workspaces of the session's own and current folders, and the stricter wins. Was: **HIGH — Session `cd` into a nested/different workspace bypasses workspace policy (`store.rs`)**:
   - `upsert_session` keeps the original `cwd` whenever the new `cwd` starts with `old_cwd/`. A session started outside a workspace (or in an outer workspace) that `cd`s into a child workspace stays bound to the outer `cwd`.
4. **Fixed in `f75e720`**. A missing folder resolves through its nearest existing ancestor; matching ignores case on case-insensitive volumes; workspace lookups accept trailing slashes and `..`. Was: **HIGH — Path canonicalization fallback & APFS case/symlink gaps (`pipeline.rs`, `workspace_store.rs`, `daemon.rs`)**:
   - When a workspace folder or child folder is deleted/renamed, `pipeline::folder` does not canonicalize existing ancestors (so `/tmp/...` fails to match `/private/tmp/...` on macOS).
   - On macOS (APFS), case differences on deleted folders fail `Path::starts_with` matching.
   - `resolve_workspace_id` fails to match deleted workspace paths passed with trailing slash or `..`.
5. **Fixed in `0ce1fe9`**. A session's owner counts only while an active member of its workspace (steering, own-session approvals, notifications, task dispatch); questions route like steering; removing a person releases their claims; terminals whose owner lost access close and phones reconnect, also after `styr team terminals deny`. Was: **HIGH — Stale permissions after person removal or workspace removal (`policy.rs`, `daemon.rs`, `store.rs`, `shells.rs`, `team.rs`)**:
   - Removing a member from a workspace (`SetWorkspacePerson { remove: true }`) still lets them steer (`Steer`) and approve allow-listed commands (`Permission`) on their already-open session in that workspace.
   - Removing or demoting a person (or running `styr team terminals deny`) leaves their open PTY shells running in `Shells`, and `TeamShell` does not disconnect phones.
   - Removing a person leaves their active `inbox_claims` behind (blocking teammates with 409).
   - `claim_task` still dispatches queued tasks submitted by a member who was demoted to `Viewer` or removed from the task's workspace.
   - `can_receive_notification` routes `AskUserQuestion` away from the session owner, and routes allow-listed permissions to a removed workspace member.
6. **Fixed in `26a2ced`**. Admin request items are owner-only to claim, note, unclaim, hand off (to owners only) and see in claim lists. Was: **HIGH — Non-owners can claim / note / hand off `AdminRequest` Inbox items (`team.rs`)**:
   - `claim_item`, `unclaim_item`, `add_claim_note`, and `hand_off_item` only require `Role::Member`, allowing Members/Approvers to claim and probe `ClaimKind::AdminRequest` items and hand them off to non-owners.
7. **Fixed in `f736592`**. Answers are audited only after they resolve, on both the notification route and the live connection. Was: **MEDIUM — Permission approval audit written before resolution (`api.rs`)**:
   - When two phones race to answer a permission (or one submits an invalid option), both write `AuditKind::Approve` before `answer_permission` runs; the losing phone's failed attempt is falsely audited as an approval.
8. **Fixed in `2f31c58`**. Pending admin requests expire after 7 days (`expired` status); turning team mode off expires pending requests and releases all claims, audited. Was: **MEDIUM — Admin request expiry & team mode toggle cleanup (`team.rs`, `team_store.rs`)**:
   - Pending `admin_requests` never expire (stale requests remain approvable indefinitely).
   - Turning team mode off (`SetTeamMode { mode: "personal" }`) leaves pending `admin_requests` and `inbox_claims` alive so they resurface if team mode is later turned back on.
9. **Fixed in `c6138b2`**. `styr_core::team` validates rule kinds, targets and prefixes for styrd and `styr` (200-character cap, never-matching chained self-approval prefixes refused, `move`/`think`/`mcp` accepted); the app mirrors it in `e5c7526`. Was: **MEDIUM — Workspace rule validation gaps (`team.rs`, `styr/src/main.rs`, `WorkspaceRulesViews.swift`)**:
   - No length cap on allow-list or rule prefixes.
   - Tool kinds `"move"`, `"think"`, `"mcp"` are accepted by `policy::parse_rule_target` and iOS `AddWorkspaceRuleSheet`, but rejected by `team.rs::prepare_admin` and `styr` CLI.
   - `SetWorkspaceAllow` / `AddWorkspaceRule` with `AutoAllow` + `allow_shell_chaining = false` accepts prefixes containing shell chaining operators that can never match.
10. **Fixed in `e5c7526`**. `--json` on `styr people`, `styr workspace` and `styr rules workspace <ws> list`; consistent unexpected-response errors; the app offers the approver role and validates rule input. Was: **LOW/MEDIUM — CLI ergonomics & iOS team bugs**:
    - `styr workspace` and `styr people` lack `--json` on list commands; some errors are inconsistent.
    - iOS `PeopleView` omits `"approver"` from role picker in `AddPersonSheet` and "Change role" menu; `AddWorkspaceRuleSheet` allows submitting empty/chained prefixes without validation feedback.
