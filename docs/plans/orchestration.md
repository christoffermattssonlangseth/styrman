# Rules and a task pipeline

Two features that make Styrman the one place that steers the agents:

1. **Rules**: standing instructions you write once, given to every agent Styrman
   starts or wraps (helpers too).
2. **Pipeline**: a queue of tasks per folder. When an agent that takes tasks is
   free and your usage allows, Styrman gives it the next one.

Decisions (2026-12-03): Styrman assigns by simple rules (no lead agent); it only
uses agents that are already running and marked as workers (it doesn't start
new ones yet).

## 1. Rules

**Store** (styrd, SQLite `rules` table): `scope` (`""` = everywhere, else an
absolute folder path), `text`, `updated_ms`. One row per scope.

**Delivery**: at `SessionStart` the hook asks styrd; styrd answers with the
rules that apply to the session's cwd: the global text, then each folder rule
whose path is the cwd or one of its parents (outermost first), joined under a
heading "Rules from Styrman (the user's standing instructions):".

- Claude: hook stdout `{"hookSpecificOutput":{"hookEventName":"SessionStart","additionalContext":"…"}}`.
- Codex: the same JSON shape on its SessionStart hook, verified in the
  [Codex hook documentation](https://developers.openai.com/codex/hooks).
  Scratch runtime verification is part of live testing. Compact events do
  not reload rules during a running session.
- agy: the [CLI hook documentation](https://antigravity.google/docs/hooks?tab=cli)
  specifies `injectSteps` with a `systemMessage` at SessionStart. Styrman uses
  that output without typing a first prompt. Runtime confirmation is part of
  live testing.
- Rules change while a session runs: they apply from its next start (the app
  says so). No mid-session injection.

**Phone protocol** (styr-core `phone.rs`, ios `Protocol.swift`):

- `ClientMsg::GetRules` → `ServerMsg::Rules { rules: [Rule] }`
- `ClientMsg::SetRule { scope, text }` (empty text deletes) → `ServerMsg::Rules`
- `Rule { scope: String, text: String, updated_ms: i64 }`

**CLI**: `styr rules` (print what applies here), `styr rules set [--folder P] <text>`.

## 2. Pipeline

**Store** (`tasks` table): `id` (ULID), `folder`, `text`, `state`
(`queued | assigned | done | failed | cancelled`), `assignee` (session id),
`created_by` (`phone:<device>` / `agent:<session>` / `mac`), `created_ms`,
`assigned_ms`, `finished_ms`, `result` (the worker's last reply, trimmed),
`position` (order within a folder).

**Workers**: a session takes tasks only when marked as a worker
(`sessions.worker` flag; set from the phone or `styr worker on|off`). Your own
sessions are never handed a task unless you mark them.

**Dispatch** (styrd, a task that runs on every session status change and every
60 s):

- A worker is free when its status is `Waiting`, it has no queued prompts, and
  it has no `assigned` task.
- The next task for it: the first `queued` task (by `position`) whose folder is
  the worker's cwd or a parent of it.
- Usage guard: the worker's provider (Claude / Codex / agy, from the Karv
  snapshot `usage::read()`) must be under the limits in settings (defaults:
  5-hour window < 90 %, weekly < 85 %). No snapshot for a provider: allowed, with
  a warning on the phone.
- Global pause switch (settings `pipeline_paused`), off by default only once the
  user turns the pipeline on (it starts paused).
- Assigning: state → `assigned`, then the task text is sent to the worker as a
  prompt labelled "Task from Styrman's pipeline (id …):" through the same path as
  phone prompts (`prompts.submit`), so it shows on the phone like any message.
- Done: when the worker's turn ends after the task was delivered, state → `done`
  with its last reply as `result`, unless the agent marked it otherwise with
  `styr task fail <id> <why>` / `styr task done <id> [summary]`. A worker that
  ends or errors fails its task (`result` says why); the task can be requeued.
- At most one assignment per worker at a time; never two workers on one task.

**Phone protocol**:

- `ClientMsg::ListTasks` → `ServerMsg::Tasks { tasks: [Task], paused: bool }`
- `ClientMsg::AddTask { folder, text }`, `UpdateTask { id, text?, position? }`,
  `CancelTask { id }`, `RequeueTask { id }`, `SetPipelinePaused { paused }`,
  `SetWorker { session, on }` → each answered with `ServerMsg::Tasks`; styrd
  also pushes `ServerMsg::Tasks` to every phone when anything changes.
- `SessionSummary` gains `worker: bool` (default false; older apps ignore it).
- `Task { id, folder, text, state, assignee?, created_by, created_ms,
  assigned_ms?, finished_ms?, result? }`

**CLI** (so agents can feed the pipeline when the user asks them to):
`styr task add [--folder P] <text>`, `styr task list`, `styr task done|fail <id>`.

### Rust implementation details

- The pipeline uses the existing hook or terminal prompt queue. An idle Claude
  without a wrapper can receive tasks while its Stop hook is waiting.
- An assignment survives in SQLite, but a daemon restart marks an unfinished
  assignment failed and discards its pending pipeline prompt. A restart cannot
  prove whether an already-handed-off prompt ran. The task can be requeued.
- Cancelling removes a pending prompt. If the agent already received it,
  cancelling the task does not interrupt the agent's turn.
- Queue positions are zero-based among queued tasks in the same folder and are
  represented by list order on the phone. Usage thresholds are read from
  `pipeline_limit_5h` and `pipeline_limit_weekly` metadata when present.
  Missing usage produces a warning in the assigned session's conversation.
- Outside a wrapper, use `styr worker on --session <id>` to mark a shared session.

## 3. App

- **Settings → Rules**: the global rules, and a rule per folder (folder picker as
  in New session). Multi-line editor; a note that rules apply from an agent's
  next start.
- **Pipeline screen** (list toolbar on iPhone, sidebar bottom bar on the Mac):
  pause switch, the queue per folder (drag to reorder, swipe to cancel), running
  tasks with their worker (tap → the session), finished ones with results.
  "Add task" sheet: folder + text.
- **Session ⋯ menu**: "Takes tasks from the pipeline" toggle; a small badge on
  worker sessions in the list.
- Several machines: rules and tasks belong to a machine; the app shows each
  machine's, labelled as sessions are.

## Order of work

1. styrd + styr-core + CLI: rules (store, hook delivery for Claude and Codex,
   protocol, CLI) with tests. (Codex)
2. styrd: tasks, workers, dispatcher, protocol, CLI, with tests. (Codex)
3. App: Rules settings, Pipeline screen, worker toggle, against the protocol
   above. (agy, in parallel with 1–2)
4. Review, live test with a scratch session, install. (Claude)
