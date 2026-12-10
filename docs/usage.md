# Usage balancing

Run `styr usage` to see each agent's usage windows, reset times, reading sources,
and ages. `styr usage --json` includes the reading confidence. The Usage screen
in Styrman shows the same budget readings. Karv's own charts can also appear on
the phone.

## Readings and probes

Styrman reads the Karv snapshot, Codex's rate-limit logs, and quota errors from
agents. A window whose reset time has passed shows an assumed 0% until a newer
reading arrives. An agent's active quota error takes precedence over Karv.
After that error's reset, a successful run supersedes an older Karv reading that
still reports the agent as out. When the error has no reset time, a later success
can clear it immediately. HTTP 429 alone does not establish an exhausted quota.

For a medium or large start with an assumed reading, a reading over two hours
old, or no reading, Styrman can ask an installed agent to reply “OK”
in a scratch directory. A probe uses the existing login, times out after 30
seconds, and runs at most once per agent per 30 minutes after a definite result.
An unknown result can be retried after five minutes. Styrman's hooks ignore
these probe sessions via `STYR_PROBE=1`. Other user-configured hooks may still run. A successful response
confirms the agent can answer. A quota error records the reported reset time
when available. Percentages still come from the meters.

## Claude reserve

When reported weekly Claude usage is above 70%, Styrman holds back Claude
helpers, scheduled jobs, and night attempts. Your own Claude sessions and manual job runs remain available.
Set the threshold with `styr config usage reserve 70`. A threshold of 100
leaves the full weekly window available to unattended work.

## Deferred starts and substitutions

If a large request, job, or night attempt hits a hard limit, Styrman can wait
for the requested agent or ask you to choose a substitute. Jobs, night attempts,
and `styr new --size large --wait-ok` automatically wait for a known reset
within the configured wait limit. For other large starts, interactive
`styr new` asks in the terminal and unattended starts ask on the phone.
Depending on the available information, you can wait for the reset, use the
suggested substitute, or cancel. With no answer, Styrman applies and records the
suggested choice. The default is to use the available substitute, wait if only a
reset time is known, or cancel if neither option is available. Terminal asks default to waiting for a known reset or canceling. Ctrl-C and closing terminal input cancel the queued start.

- `styr config usage` shows the current values.
- `styr config usage wait-minutes 180` sets the automatic wait limit.
- `styr config usage timeout-minutes 10` sets the decision deadline.
- `styr status` shows queued starts and recent decisions. Use `styr status --queued --json`
  for scripts or `styr status --cancel-start <id>` to cancel.
- In the app, queued starts appear beside sessions and in Usage. Open a row's
  Actions menu to answer or cancel it.

Queued jobs also appear in their job run history. The queue survives a daemon restart. If a launch was already in progress when
the daemon stopped, Styrman marks it for inspection to avoid starting it twice.
The launch output and session show the requested agent, the substitute and its
model, and the reason for the switch.

## Cost history

`styr usage history` shows approximate changes in percentage points per
completed session, grouped by agent and task size. `--json` includes sample
counts for each usage window. A sample requires comparable readings from the
same source and reset period, close to the session's start and end. Concurrent
usage can contribute to the change, and sessions without comparable readings
still count toward the group total.

## Handoff notes

Styrman asks a waiting, reachable session it started for a brief account of what
was done, what remains, and key files when you End it or hand it over to another
agent. If the agent has already exited, its last completed reply is saved as
fallback context, explicitly labelled as such. Busy or unreachable sessions
are not held up for a note. To request one while the agent is still running:

- `styr notes handoff <session>` asks now.
- `styr notes handoffs --dir <repo> --area <path-or-name>` lists recent context.
- `styr new claude --area daemon "finish the tests"` starts a session with notes
  from that area.

The Git common directory identifies the repository (including linked worktrees).
An area is an exact name or repo-relative path; if omitted it is the current
folder relative to the checkout root, or `.` at the root. Use the same area
when starting a related session. Recent notes are offered in the first prompt,
newest first, labelled with their source session and age. The combined context
is limited to 6,000 UTF-8 bytes (roughly 1,500 tokens, not an exact tokenizer
count). These are historical task context, not approved shared rules.

## Context packs

- `styr pack <repo> --area <path-or-name>` prepares or prints a cached context
  pack using an installed strong agent through the normal launcher.
- `styr new claude --area src --pack "implement the change"` prepares or reuses
  that pack and includes it in the new agent's first prompt with the task. The
  worker defaults to small unless you specify a size, model or effort. The
  explicit `--area` and `--pack` flags currently apply to ordinary starts,
  not `--worktree` starts.

The pack contains relevant files and functions, how they fit together, repo
rules, the test command, and pitfalls. It is capped at 8,000 UTF-8 bytes
(roughly 2,000 tokens). Packs are keyed by repo and area and record their Git
commit. For a path area, a change to any file under that path, any AGENTS.md,
or the standard repo check configuration/script invalidates the cached pack.
Changes to full repository-relative file paths explicitly named in the pack
also invalidate it, even outside the area.
A named area covers the entire repository. Dirty checkouts generate fresh
context without caching it; a clean checkout can reuse its previous pack.
Packs are not yet used automatically by jobs, nights or escalation ladders.
