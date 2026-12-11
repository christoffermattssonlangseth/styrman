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

## Routing and cheaper defaults

New sessions and helpers with a brief, and forms, use a shared work-kind
routing policy. The classifier is local and heuristic: it does not call an
agent. With the default light bias, routine edits use the small or medium
rung; design, architecture, security work and very long briefs use the large
rung. The judgment rung is Opus at medium effort, between Sonnet and Opus high.
A plain start with no brief or explicit size/model/effort passes no model or
effort flags: the agent uses its own defaults.

Jobs and exploratory nights without a size stay on their configured agent's
own defaults, without classification. Opt in per job with `routing = true` (or `ladder = true`)
in `.styrman/jobs.toml`, or per exploratory night with `routing: true` (or `ladder: true`) in
`.styrman/nights/<name>.yaml`. Alternatively specify `size = "small"` (TOML)
or `size: small` (YAML); `small`, `medium`, `large` and `auto` all apply
the routing/size policy. These settings never replace the job's or attempt's
named agent.

Run:

```sh
styr config routing
styr config routing set hands-on-code codex default medium
styr config routing set docs-tests-small-fix claude haiku low
styr config routing reset
styr config sizes bias
styr config sizes bias light     # or balanced / strong
styr new auto --size auto "Implement the new parser option"
```

The default Claude rungs are drive (Opus medium), plan-design and
security-review (Opus high), first-pass-review and hands-on-code (Sonnet
medium), re-review and context-pack (Opus medium), docs-tests-small-fix and
classify-route (Haiku low). Other agents use their equivalent size or judgment
rungs; the routing table displays the Claude examples for unedited rules.

A **named agent wins over routing rules**: a rule's model and effort are used
only if the rule names that same agent. This applies to sessions started from
the CLI or phone, helpers, jobs, nights (including comparisons) and forms.
Only `styr new auto` lets an explicit rule override choose the provider;
without a matching override it picks the installed, verified agent with the
most usage room, just as before. An unavailable rule provider falls back to an
installed, verified agent. An explicit size selects the corresponding work
kind without guessing (`auto` size classifies the brief).

An explicit model pins its provider: `styr new auto --model opus` uses
Claude. Conflicting named agent/model pairs are rejected rather than passing
the model to the wrong agent. With no size, a named model or effort bypasses
classification; `--effort high` alone uses the agent's own default model
with high effort. With a size, explicit model/effort values win over the
selected rung. Routing edits reject unknown agents, invalid model IDs for
that agent and invalid effort levels before saving. Use `default` to leave
the model or effort at the agent's own default.

`balanced` uses the previous size heuristics for routine work; `strong` leans
towards medium or large. The named design, review and judgment rules still
apply. Resetting routing removes overrides without changing the bias. Existing
queued starts retain the rule and model they were created with even if the
routing settings are edited before launch.

The session's size record carries the original routing reason separately from
any usage substitution, so a quota fallback does not erase the rule's choice.
A fallback for a judgment rule uses the receiving provider's judgment rung.
Usage balancing still applies after a sized/routed choice, separately
from routing. A named model prevents automatic near-limit switching; if a
queued substitution is chosen, its record explains that the original
model could not be used on the substitute.
The same record is surfaced in `styr status` and the session summary. The
rules have no effect on already running agent sessions or the user's own
agent settings; the model and effort are passed only as native launch flags.

## Handoff notes

Handoff notes are requested explicitly, only from a waiting, shared
repository session that accepts prompts. End and Continue with another agent
never wait for a handoff note, and an exited agent's last reply is not saved
as one. A busy session refuses the request.

- `styr notes handoff <session>` asks now.
- `styr notes handoffs --dir <repo> --area <path-or-name>` lists recent context.
- `styr new claude --area daemon "finish the tests"` starts a session with notes
  from that area.

The Git common directory identifies the repository (including linked worktrees).
An area is an exact name or repo-relative path; if omitted it is the current
folder relative to the checkout root, or `.` at the root. Use the same area
when starting a related session. Only immediate new sessions from the phone
or `styr new` receive recent handoff notes; resumes, usage-queue relaunches,
and other launches do not. Notes are offered newest first as Styrman background,
labelled with their source session and age, not as the user's words.
Notes older than 30 days are skipped and at most 20 are kept per repo and area.
Area mappings for sessions ended over 30 days ago are removed. The combined context
is limited to 6,000 UTF-8 bytes (roughly 1,500 tokens, not an exact tokenizer
count). These are historical task context, not approved shared rules.

## Context packs

- `styr pack <repo> --area <path-or-name>` prepares or prints a cached context
  pack using an installed strong agent through the usage queue, in a detached
  tmux session (no visible terminal). Only one pack per repo and area may be
  prepared at a time; concurrent requests for that repo and area wait for
  and share its result. If the queue cannot start it within the request
  timeout, the pending start is canceled.
- `styr new claude --area src --pack "implement the change"` prepares or reuses
  that pack and includes it as Styrman background in the new agent's first
  prompt with the task (not on a usage-queue relaunch). If the pack fails or
  times out, the session starts without it and shows a Styrman notice
  explaining why. If the requested area cannot be resolved, the session
  starts without the area as well. The worker defaults to small unless you
  specify a size, model or effort. The explicit `--area` and `--pack` flags
  currently apply to ordinary starts, not `--worktree` starts.

The pack contains relevant files and functions, how they fit together, repo
rules, the test command, and pitfalls. It is capped at 8,000 UTF-8 bytes
(roughly 2,000 tokens). Packs are keyed by repo and area and record their Git
commit. For a path area, a change to any file under that path, any AGENTS.md,
or the standard repo check configuration/script invalidates the cached pack.
Changes to full repository-relative file paths explicitly named in the pack
also invalidate it, even outside the area.
An area that is a name rather than a tracked repo-relative path invalidates
against the whole repository. Untracked files do not count as dirty; changes to
tracked files generate fresh context without caching it. A clean checkout can
reuse its previous pack.
Packs are not used automatically by jobs, nights or escalation ladders; a ladder carries a short note of the earlier attempt instead.

## Transcript token accounting

`styr usage sessions --today` lists sessions ranked by estimated equivalent API
cost since midnight UTC; `--week` (the default) covers the past seven days.
Use `--json` for the counters and per-model breakdown. Input excludes cache reads
and writes, and output includes reasoning tokens when the agent includes them
in its output counter. Unknown prices are reported as unpriced, not zero. Mixed-price
sessions show the estimated priced portion and flag unpriced models; all-zero
models are ignored.
These costs are estimates, **not subscription charges**. `styr usage history`
also reports averages from completed sessions with transcript measurements
alongside the older approximate usage-window deltas.

Styrman reads only the transcript paths reported for its known sessions, never
the entire agent history directory. Claude assistant message IDs are deduplicated,
Codex cumulative token snapshots are differenced, and agy planner response
counters are read when available. SQLite keeps the file cursor and token records
with turn and model numbers. A background pass imports known historical transcripts;
after that, live and recently ended sessions are refreshed about every 15 seconds.
Missing transcripts or token counters do not imply zero usage. Subagent transcripts not reported as separate sessions are not counted.

Edit `token-prices.toml` in Styrman's data directory (under `STYR_HOME` when set).
The daemon creates it with estimated USD rates per million tokens. Each table
uses a model ID (or a model prefix) with `input`, `output`, `cache_read`, and
`cache_write` fields. More specific model IDs override generic prefixes. Prices
are cached and reloaded when the file changes, and applied when viewing records, so changing a price also changes past estimates.
Session summaries include optional transcript totals for future app consumers.

## Quiet repository checks

In a repository with `.styrman/checks.toml`, run `styr check` from any
subdirectory. It executes the configured checks from the repository root,
honors their shared timeout and prints only failure diagnostics and one
summary per check. Exit status is 1 if any check fails or times out, and 2 for
missing or invalid configuration (including disabled checks or running outside a repo).
Full stdout/stderr logs live under `check-logs` in Styrman's data directory;
each summary includes its log path. The newest 50 runs are retained, and long
panic diagnostics are truncated in the summary, not the full log. Unlike
automatic checks, this explicit command uses the invoking shell's environment. Styrman adds a short hint to
the initial prompt of sessions it launches in repositories with enabled checks.
The hint is labelled as a Styrman note and shown separately from the user message,
even when the initial prompt also includes handoff notes or a context pack as
Styrman background.

## Tiered code reviews

```sh
styr review my-branch
styr review 01JQ9ABC12345678       # session ID, or a unique part of it
styr config review
styr config review large-lines 800
styr config review on_apply true   # false to turn it off
```

A review always starts with the `first-pass-review` routing kind (Sonnet or
Codex medium by default). It returns findings with repository-relative
file, line, issue, severity (critical/high/medium/low) and certainty
(sure/unsure). Styrman starts a separate strong review only when the diff:

- touches a path containing permissions, policy, gatekeeper, sandbox, auth,
  idp, ipc, or night_ (including deleted or renamed paths): `security-review`;
- exceeds the configured number of added plus deleted lines (default **more
  than 800**): `re-review`; or
- has any first-pass finding marked unsure: `re-review`.

Security takes precedence if several conditions hold; the report lists every
reason. Malformed findings fail the review instead of silently treating them
as clean. An empty valid findings array means no findings. Review rules are
editable using the usual `styr config routing set` commands. Reviews support
Claude and Codex (other providers are not currently supported for read-only
review) and follow the usage queue, including supported-provider substitutions.

For an isolated session Styrman uses the recorded branch base; other local
branches use the merge base with origin/HEAD, main, or master. A named branch
reviews committed changes, with no checkout or branch changes. A session
with working changes includes staged, unstaged and non-ignored untracked
files in its snapshot; Styrman rejects a report if the working snapshot changed
while it ran. The diff is bounded to 512 KB of text; oversized diffs fail
explicitly rather than being partially reviewed. Binary changes are indicated
in the patch without their binary content. Claude gets plan mode with read
tools only; Codex uses its native read-only sandbox and no approval escalation.
Neither reviewer is instructed to run checks or project code. As with other
normal agent launches, installed hooks and agent integrations may still run.

Each tier runs as its own detached Styrman session. The report includes the
tier, reason, actual model/provider, session ID, estimated equivalent USD
from transcript token accounting (or cost unavailable), findings, and a
separate **Removals and hides** section from Styrman's own
`scripts/check removals` for that comparison. Costs are estimates, not a
subscription bill. Reports and per-tier token snapshots are recorded by the
daemon; review sessions also appear in usage history.

The session menu's **Review the changes** action asks the current agent to run
`styr review <session>`. Automatic review on Apply is off by default. With
`styr config review on_apply true`, branch Apply and night lead Apply run the
review after the existing checks. Apply returns the report and proceeds in the
same request unless the review finds a sure high or critical issue. If it does,
fix the issue and recheck, or Apply again to proceed with the same checked
commit. A complete review of the same base, commit and large-diff threshold can
be reused. If the branch or its worktree changes during review, recheck it first.
A review that fails to complete stops Apply. For a comparison-night review
branch, run `styr review <branch>` before merging it yourself.

## In the app

Settings, under each machine, has **Usage** and **Routing** (on the native Mac,
tabs in the Settings window).

- **Usage** shows the estimated spend for today and the last 14 days (days start
  at the phone's midnight), a bar per day, totals per model, and the dearest
  sessions today and this week, with the routing reason when there is one. A
  session's details (the menu in a conversation, the Mac inspector) show a quiet
  “≈ $1.20 estimated”. All figures are API-rate estimates, not a bill; a trailing
  `+` means some tokens had no configured price.
- **Routing** lists each work kind's agent, model and effort, and the bias
  (light, balanced, strong). Tap a rule to change it, or reset to the defaults;
  the daemon's validation message is shown as it is. Changing rules needs the
  same permission as editing Model by task size.

The protocol is additive: `get_usage_report`, `get_routing`, `set_routing_rule`,
`set_routing_bias`, `reset_routing`, answered with `usage_report` and `routing`.

## Escalation ladder

For a task started by Styrman, a ladder can spend one more attempt on a
stronger rung when the routed attempt couldn't finish. It never starts a
third attempt. Use:

```sh
styr new claude --ladder "Fix the parser typo"
styr new auto --ladder --stuck-minutes 10 --base main "Implement the parser option"
```

`--ladder` requires a brief and a Git repository; it implies an isolated
worktree. It uses the normal routing table and bias (light by default).
`--size`, `--model` and `--effort` still select the original model. The
retry uses the next distinct rung for that same provider: small → medium →
judgment → large, skipping identical model/effort pairs. If already on the
largest rung, it records the result without retrying.

For recurring jobs, opt in per job in `.styrman/jobs.toml`:

```toml
ladder = true
ladder_stuck_minutes = 15
```

For exploratory nights, opt in per plan in `.styrman/nights/<name>.yaml`:

```yaml
ladder: true
ladder_stuck_minutes: 15
```

Jobs and nights remain off by default; opting in also enables routing for
otherwise unsized starts. Confirm nights run fixed evaluation commands, not
agent attempts. Accepted run forms use the ladder by default, using their
configured agent, size and first-start worktree setting; set
`ladder_stuck_minutes` in a form definition to override 15 minutes.

A retry is considered when the configured repository checks fail or time
out, when three distinct failures repeat the same error, when no progress
event arrives for 15 minutes (configurable as above), or when the agent
ends its reply with the Styrman technical-inability marker
`[styrman: cannot complete]`. Waiting for an explicit approval, an interrupted
turn, a denied permission, or a check that cannot run is not itself grounds
for escalation. A ladder runs only explicit `.styrman/checks.toml` checks
from the original repository, including on no-change completions. Night
checks still run confined, with the night's existing restrictions.

The first attempt's terminal is stopped before its retry opens. The retry
uses a new worktree from the exact original base commit, never copies the
failed attempt's edits, and receives bounded Styrman background with its
recent actions/last reply and failure reason. The first attempt's work is
kept for inspection. Forms explicitly configured to run in the checkout
still start there; only their retry is isolated. Other ladder attempts
are isolated from the start. Jobs and nights retain their existing time and
unattended permission limits across both attempts.

A retry waits in the existing Usage queue if the same agent is near its
limit (or at the unattended reserve). It does not substitute a different
provider. A queue row can be canceled through the existing usage controls.
Usage is rechecked at reset; unknown reset times are polled. A restart during
a launch fails closed, so Styrman does not start a second copy.

Both session summaries contain the ladder steps, their model/effort, reason,
outcome, branch/worktree, and transcript token totals through the attempt's
finish time with estimated equivalent
API cost when available. These are the same accounting estimates as
`styr usage sessions`, not subscription charges. An unavailable transcript
has no recorded cost, not a zero cost. See the escalation in the session's
model menu, `styr status` (including `--json`), or
`styr show --session <id>`.

## Long sessions and fresh handoffs

When a shared agent finishes a turn, Styrman checks the latest measured
request's input plus cache-read and cache-write tokens against the model's
context window. It also checks the estimated cost of the complete last
measured turn (all its API requests, at the configured token prices), not the
session's lifetime total (priced portion when some models are unpriced). It offers **Start fresh with a handoff note** when
either measure is over 60% of the window or $2.00 per turn, respectively.
There is no offer mid-turn; a warning is recorded once until both measures
fall back below their thresholds. Unknown windows or missing measurements
do not count as zero or trigger a guessed threshold.

**Dismiss** hides a plain warning (it is not offered on cache, preparing or
replacement states). A dismissed context warning returns only once the context
has grown a further 20 percentage points of the window (dismissed at 62%, next
warning above 82%); dropping back under the threshold, for example after a
fresh start, resets it. A dismissed cost warning stays dismissed for that
session. Dismissal is per session, survives a daemon restart, and also holds
back automatic fresh starts until the new level is crossed.

If the measured context is larger than the configured window for the model,
the window table is wrong for that model: Styrman logs it once, and gives no
context warning and no automatic fresh start for that session. Fix it with
`styr config long-session window <model> <tokens>`; cost warnings still apply.

```sh
styr config long-session
styr config long-session context-percent 60
styr config long-session cost-per-turn 2.00
styr config long-session window claude-sonnet 200000
styr fresh <session>
styr fresh <session> --confirm <replacement>
```

The editable `long-session.toml` in Styrman's data directory contains the
thresholds and estimated model windows (longest model prefix wins; a model
with a larger context tier can have its own entry). They are Styrman estimates,
not the provider's context-limit settings. Changes take effect on the next
measurement or prompt.

Fresh asks the idle agent for the explicit handoff note, including the plan
and log file paths, and launches the same agent in the same folder with that
note as its first-message background. It moves the crew to the replacement
without classifying it as a child of the original lead. The original stays
open until the replacement has actually received the note and you separately
confirm ending the original. If the original receives new work in the
meantime, confirmation is refused. Where the original cannot be ended from
the app (e.g. an unwrapped Claude), quit it in its terminal instead.
Styrman-started helpers automatically freshen between tasks once a threshold
is crossed, provided they have nothing queued and neither side is waiting
for a peer reply. A session merely asked to review by another agent is not an
automatically managed helper.

Lead sessions require explicit per-session opt-in for automatic fresh:

```sh
styr fresh --auto <session> on
styr fresh --auto <session> on --state <dir>
styr fresh --auto <session> off
```

When enabled the replacement inherits the setting, takes over its crew, and
Styrman ends the idle original automatically after the replacement receives the
handoff. Without opt-in the lead still needs confirmation. With a state folder,
the handoff request asks the agent to update `HANDOFF.md` in that folder,
and the replacement's first message asks it to read that file and `log.md`
first and restart its background waits. Relative state folders are relative to
the session's working directory. Styrman passes these directions to the agent;
it does not write the agent's state files itself.

## Cache-aware resume and prompt batching

Claude's prompt-cache lifetime is assumed to be five minutes by default
(or set it to 60 for the one-hour cache). Codex's assumed lifetime is
configurable separately. When an idle session with more than 50,000 context
tokens is about to receive a prompt after that lifetime, Styrman holds the
prompt and shows a choice in its conversation:

- **Resume** — re-read the context at full input price (estimated from the
  last request's context count and configured token prices).
- **Start fresh with a handoff note** — collect the note, start the new
  session with the held prompt and note, then separately confirm ending the old
  session. If the handoff or launch fails, the held prompt resumes in the
  original session.

Unanswered offers resume after two minutes. Additional ordinary prompts for
the same session remain queued during the offer; several queued prompts for
an idle session are delivered together in FIFO order (within the prompt size
limit), with separate prompt IDs in the history. Peer asks, pipeline tasks
and handoff requests remain separate so that their reply/assignment tracking
isn't broken. For automatically managed sessions the immediate cheaper cold
cache choice is resume: collecting a handoff would itself re-read the same
cold context, and also pay for writing and reading the note. The independent
long-session threshold still freshens such sessions between tasks.

```sh
styr config long-session large-context-tokens 50000
styr config long-session claude-cache-minutes 5  # or 60
styr config long-session codex-cache-minutes 5
```

Cache lifetimes and estimated prices are heuristics; the provider may evict
or retain a cache for a different time. This affects only prompts delivered
through Styrman, not text typed directly in an agent's terminal.
