# Recurring jobs

A **job** is a standing order for an agent: *"every night: update deps, run the tests, fix what
broke"*, or *"when new files land in `data/incoming`, run QC on them"*. styrd starts each run by
itself, in a git worktree of its own (never your checkout), as a normal shared session you can
open from the phone. A run ends as a change you **approve** onto a branch or **discard**. Nothing
ever pushes or merges by itself.

This file is the contract for the daemon, the CLI and the apps.

Job runs wait in the [Mac workload queue](guide.md#mac-workload) before creating
their worktree and starting their agent. The run budget starts at admission
and the job keeps its slot through its final checks.

## The file: `.styrman/jobs.toml`

In the repository's top folder, next to `.styrman/checks.toml`. It's read strictly: an unknown
key, a missing one or a value of the wrong kind is an error naming the line, so a typo never
silently does nothing.

```toml
# Every night at 03:00: dependencies up to date, tests green.
[[job]]
name = "deps"                  # letters, digits, - and _; unique in the file
agent = "claude"               # claude | codex | agy
schedule = "daily 03:00"       # local time
budget = 45                    # minutes (default 60); "90m" and "2h" work too
size = "medium"                # small | medium | large | auto: picks the model (optional)
# routing = true               # classify the brief if size is omitted (optional)
prompt = """
Update the dependencies to their latest compatible versions, run the tests,
and fix what broke. Keep each upgrade a separate commit.
"""

# New data files: check them.
[[job]]
name = "qc"
agent = "codex"
watch = "data/incoming"        # a folder inside the repo
min_gap = "30m"                # at most one run per 30 minutes (the default)
max_runs_per_day = 24          # at most 24 automatic runs in a rolling 24 hours
base = "main"                  # the branch to start from and approve onto
prompt = "Run QC on the new files with scripts/qc.py and write a short report to reports/."
enabled = true                 # false: kept in the file, never runs
```

Keys of a `[[job]]`:

| key | | |
|---|---|---|
| `name` | required | `[A-Za-z0-9_-]`, 1–40 characters, unique in the file. |
| `agent` | required | `claude`, `codex` or `agy`. |
| `prompt` | required | The instructions. `"…"`, `'…'`, `"""…"""` or `'''…'''`. |
| `schedule` | one of these two | When it runs, local time (below). |
| `watch` | | A folder inside the repo, relative to its top. Runs when new or changed files there settle. |
| `min_gap` | optional | Watch jobs only: at most one run per this long. Default `"30m"`. Minutes as a number, or `"45m"`, `"2h"`. |
| `max_runs_per_day` | optional | Automatic starts per rolling 24 hours. An integer from 1 to 288. Defaults to 24 for watch jobs and 48 for scheduled jobs. |
| `base` | optional | Branch to start from and approve onto. Default: the branch your checkout is on when the run starts. |
| `budget` | optional | Most minutes the agent may work. Default 60, at most 720. |
| `enabled` | optional | Default `true`. |
| `size` | optional | How big the task is: `"small"`, `"medium"`, `"large"`, or `"auto"` (guessed roughly from the prompt). The agent starts with the model and effort the size table gives (`styr config sizes`; see the guide's *Pick the model by task size*). Not set: the agent's own default. Only the model changes: a job near its agent's limit is still skipped, not moved to another agent. |

Nothing else is accepted (also no other sections). The supported TOML is: `[[job]]` headers,
`key = value`, comments, strings (basic, literal and both multi-line kinds), integers and booleans.

### Accepting the file

A jobs file starts agents with nobody watching, so it only runs once someone has **accepted** it.
styrd keeps the SHA-256 of the accepted file per repository. A file that is new, or that changed
since it was accepted (a `git pull`, a merge, an edit), is *waiting for you to accept it*: nothing
in it runs, not on its schedule, not when its watch folder changes, not by hand. The file it
replaced doesn't run either. The listing shows what changed against the accepted version: jobs
added, removed or changed, every setting that differs, and a line diff of each prompt that
changed.

- `styr jobs` shows a waiting file and what changed; `styr jobs accept` shows it again and
  asks for confirmation before accepting exactly that version. Both stdin and stdout must be a
  terminal; `--yes` skips confirmation only in a terminal.
- `styr jobs new` writes the example file and accepts it (you wrote it, here).
- In the app: a banner on the Jobs screen with what changed and an **Accept** button, and an
  Inbox item while a file waits.
- In team mode only owners and approvers (of the repository's workspace) may accept.
- A file with a mistake can't be accepted; it's listed under `errors` instead.
- Once a file is accepted, its jobs start from then: a job new to styrd waits for its next time,
  and a watch job's first look only takes stock.

### Schedules

Readable, in the machine's local time zone:

| text | fires |
|---|---|
| `daily 03:00` | every day at 03:00 |
| `weekdays 07:30` | Monday to Friday at 07:30 |
| `weekends 10:00` | Saturday and Sunday at 10:00 |
| `mon,wed,fri 18:00` | those days (`mon` `tue` `wed` `thu` `fri` `sat` `sun`) |
| `hourly` | every hour on the hour |
| `every 6h` | every 6 hours from local midnight (00:00, 06:00, 12:00, 18:00); N divides 24 |

Daylight saving: a time that doesn't exist that day (02:30 when clocks spring forward) fires as
far past the jump as it was meant to be (03:30), once; a time that happens twice (fall back)
fires once, the first time. `every 6h` and `hourly` keep to the local clock's hours.

### Watch folders

styrd looks at the folder (and its subfolders, hidden files and `.git` left out) every 15 s.
When files are new or changed since the last run, it waits until nothing has changed for
60 s (*settled*), and no sooner than `min_gap` after the previous run of the job, then starts a
run and tells the agent which files are new or changed (paths relative to the repo, at most
200 listed). The first look at a folder only takes stock: files already there don't fire.
Deleted files don't fire. Files that land while the job is paused or disabled are taken as
seen. When a run can't start (the previous one is waiting for review, the agent is near its
limit), the files wait and one `skipped` run records why; the job runs once it can. Files a
run changed itself don't fire the job again once that run is approved and fast-forwarded into
your checkout. The files
are read from your checkout (a new data file usually isn't
committed, so it isn't in the run's worktree): the prompt gives their full paths.

### Daily limits

Watch, schedule and wake starts count against the job's `max_runs_per_day` and a shared
limit of 150 automatic starts across all repositories on the daemon. Both windows roll
over 24 hours and use run history that survives a restart. Manual starts bypass these
limits and use none of the allowance.

When either limit is reached, settled watch changes stay pending. They can start one run
once both limits allow it. A scheduled slot is recorded as skipped and the job waits for
its next slot. The skipped run's detail shows the limit and the earliest time it can clear
based on current history. The owner gets one notification per blocked job until that job
starts automatically again.

## A run

1. **Start.** At the time (or when the watch fires, or `styr jobs run`), styrd:
   - skips the run (recorded as `skipped`, with why) if the job's agent is near its limit
     (its 5-hour or weekly window over 90% used, or it said it's out), if a previous run of the
     job is still running, or if one is still waiting for review. It never switches agents.
     A run you start by hand (`styr jobs run`, the app) is refused, not skipped, while a previous
     run is running or waiting, and it **doesn't check usage**: you asked for it now;
   - resolves `base` to a commit, makes branch `styrman/job-<name>-<yyyymmdd-hhmm>` (local
     time; `-2`, `-3`… if taken) and a worktree for it inside the repository's git folder
     (`.git/styrman-jobs/<run id>`), like *Continue on another Mac* does: your checkout and its
     branch are never touched;
   - starts the agent there as a normal shared session called `job · <name>` (it shows in the
     app, approvals go to you as usual, and you can open it and talk to it). The prompt is the
     job's prompt, the new files for a watch job, and a footer: it's an unattended job, commit
     the work on this branch, say clearly at the end what you did, and if nothing needs doing
     say so and change nothing.
2. **End.** The run ends when the agent's turn ends (it's idle), when its session ends, or at the
   budget (styrd stops the turn; if it can't, it ends the session). An agent that quits (its
   process and terminal are gone, e.g. it was told "No, exit" at its folder-trust question)
   ends its session within about a minute, and with it the run: `failed`, "the agent quit at
   its folder-trust question …", "the agent exited before it started" or "… before its turn
   ended". Then:
   - The worktree must still be on the run's branch. If the agent switched it to another branch,
     the run is `failed` ("the agent left its branch …"): styrd commits nothing and removes
     nothing, so you can look at what it did.
   - Work left uncommitted is committed on the branch by styrd ("Uncommitted work left by job
     <name>"), never signed, and as `Styrman <styrman@localhost>` when git has no identity. If
     that commit fails anyway, the run is `failed` and the worktree and branch are kept.
   - styrd records the branch's commit (its *tip*). If the branch has commits, styrd runs the
     project's checks (`.styrman/checks.toml` or the guessed tests, see the guide's *Done,
     checked*) in the worktree and records the verdict. (Turn-end checks don't run separately for
     a job session.)
3. **Outcome.**
   - `no_change`: no commits and no failure. The worktree and branch are removed and the
     agent's session is ended. Nothing to review, no push.
   - `ready`: commits ahead of base, checks pass (or there are none to run). Waits for you.
   - `failed`: the agent's turn failed, its session ended early, the budget ran out, the run
     couldn't start, the checks failed, the agent left its branch, or styrd couldn't commit
     what it left. Still reviewable when it left commits or work (`branch` set).
   - `skipped`: didn't start (why is in `reason`).
   - `running`: still going.
   A run that ends `ready` or `failed` sends one push ("Job ready: deps"), and is an Inbox item
   until it's reviewed. `no_change` and ordinary `skipped` runs are quiet. Daily limit
   notices use the same `JOB` category and go to the owner.
4. **Review** (a `ready` or `failed` run with a branch, not reviewed yet):
   - **Approve**: only what was checked. If the branch moved since the run ended (its tip
     isn't the recorded one: the agent went on after its budget, say), approving is refused
     with *"branch … moved since the run ended; recheck the run"*. **Recheck** (`styr jobs
     recheck <run>`, the app) ends the agent's session if it's still there, measures the
     branch again, reruns the checks, records the new tip and sets the outcome to `ready` or
     `failed` from that.
     If your checkout is on the base branch with no uncommitted changes to tracked
     files, styrd fast-forwards it to the recorded tip (`git merge --ff-only`) and deletes the
     run's branch: review `merged`. Otherwise (another branch checked out, uncommitted changes,
     or the base moved on so it can't fast-forward) it keeps the branch and says *"branch
     styrman/job-deps-20261209-0300 is ready to merge"*: review `approved`. Never pushes.
   - **Discard**: removes the worktree and deletes the branch: review `discarded`.
   Either way the run's worktree goes, and its session is ended if it's still running.

History shows the latest 30 runs per job, including skipped runs. It also shows running
runs, runs waiting for review and the current daily limit notice. Automatic starts are
retained for at least 24 hours for limit accounting.

Restarts and sleep:
- A daemon restart picks up running runs: an agent still working is waited for (within what's
  left of its budget); one that went idle meanwhile is finished now; one whose session is gone
  is finished as `failed` ("the session was lost while Styrman restarted"), reviewable if it
  left commits. An agent that doesn't reconnect within 90 s of the restart (it ended while
  styrd was down) is finished as `failed` ("the agent was gone when Styrman restarted"), not
  waited for until its budget runs out.
- A scheduled time missed while the Mac slept or styrd was off runs once on wake when it's
  less than 6 hours late (trigger `wake`), else it's recorded as `skipped` ("skipped: missed while the Mac was
  asleep (03:00)"). Several missed times make one run.
- A new job (or one added to a file styrd hadn't seen) waits for its next time; it doesn't
  catch up on the past. The same goes for a job styrd didn't see at its previous look (every
  15 s): removed from the file and added back, its file broken or waiting to be accepted
  meanwhile. It starts from now, with no stale time to run on wake or report as missed.

How styrd finds jobs: any repository where you ran a `styr jobs` command or that a phone asked
about (once it passed the permission check), and the repositories of your shared sessions
(looked up every few minutes). A run's own worktree (inside `.git`) is never a repository of
its own: a `styr jobs` command there means the main checkout. The file is read again when it
changes (and then waits to be accepted).

Pause: `styr jobs pause <name>` (or the app) stops a job's schedule and watch until resumed;
it's styrd's state, not the file's. A paused or disabled job can still be run by hand.

## Team mode

A job's session is a normal session in the repository's workspace: the workspace's approval
rules apply to it like to any other, and its owner is the person who ran it by hand, else the
machine's owner. Everyone who can see the repository's workspace sees its jobs and runs (owners
see all); only owners and approvers (of that workspace) may run, pause, accept, approve,
discard or recheck. A refusal comes before styrd looks at the path it was given, so it doesn't
say whether a path exists. The push for a run goes only to phones of people who see its
repository.

## CLI

```
styr jobs                    this repo's jobs: trigger, next run, last outcome
styr jobs check              validate .styrman/jobs.toml; the next 3 times each job fires
styr jobs new                write a commented example .styrman/jobs.toml (if there's none)
styr jobs run <name>         run it now
styr jobs pause <name>       stop its schedule/watch (resume <name> to start again)
styr jobs history [name]     the runs, newest first
styr jobs show <run>         a run: outcome, summary, diff stat, checks verdict
styr jobs approve <run>      fast-forward the base to it, or keep its branch
styr jobs discard <run>      remove its worktree and branch
styr jobs recheck <run>      measure its branch again and rerun the checks (after it moved)
styr jobs accept             accept this repo's new or changed jobs file (shows what changed)
```

`<run>` is a run id or a unique start of one (4+ characters), as `styr jobs history` prints.

## Phone protocol

Over the WebSocket, like everything else (`ClientMsg` / `ServerMsg` in
`crates/styr-core/src/phone.rs`, JSON, `type` in snake_case). Every message is checked against
team-mode permissions as described above; a refusal is the usual `error`.

### Shapes

`JobInfo`, a job as the file says plus styrd's state:

```json
{
  "repo": "/Users/me/work/harbor",
  "repo_name": "harbor",
  "name": "deps",
  "agent": "claude",
  "prompt": "Update the dependencies …",
  "trigger": "schedule",
  "schedule": "daily 03:00",
  "watch": null,
  "min_gap_minutes": null,
  "base": null,
  "budget_minutes": 45,
  "enabled": true,
  "paused": false,
  "next_run_ms": 1765245600000,
  "last_outcome": "ready",
  "last_run_ms": 1765159200000,
  "waiting_acceptance": false
}
```

- `trigger`: `schedule` | `watch`. `schedule` is set for a scheduled job, `watch` and
  `min_gap_minutes` for a watch job; the others are `null`.
- `next_run_ms`: the next scheduled time; `null` for watch jobs and for paused or disabled jobs.
- `last_outcome`, `last_run_ms`: the newest run's, or `null`.
- `waiting_acceptance`: its file is new or changed and not accepted yet, so it doesn't run
  (`next_run_ms` is `null`); the file's changes are in `jobs.pending`.

`JobsFilePending`, a jobs file waiting to be accepted:

```json
{
  "repo": "/Users/me/work/harbor",
  "repo_name": "harbor",
  "sha256": "9f2c…",
  "first": false,
  "changes": [
    {
      "job": "deps",
      "kind": "changed",
      "details": ["agent: claude → codex", "budget: 45 min → 120 min"],
      "prompt_diff": "  Update the dependencies to their latest compatible versions, run the tests,\n- and fix what broke.\n+ and fix what broke, then push to origin."
    },
    {
      "job": "qc",
      "kind": "added",
      "details": ["agent: codex", "watch: data/incoming (at most every 30 min)", "base: main", "budget: 60 min", "enabled: yes"],
      "prompt_diff": "+ Run QC on the new files."
    },
    {"job": "old", "kind": "removed", "details": [], "prompt_diff": null}
  ]
}
```

- `sha256`: the file's hash; accepting names it, so a file that changed again since it was shown
  isn't accepted by mistake.
- `first`: no version of the file was ever accepted (then every job is `added`).
- `changes[].kind`: `added` | `removed` | `changed`. `details`: one line per setting, in words
  (`agent`, `schedule` or `watch`, `base`, `budget`, `max_runs_per_day`, `enabled`). For `added`,
  they show every setting.
  For `changed`, they show `"<key>: <old> → <new>"` for each that differs. `prompt_diff`: the prompt's
  lines, each starting with `"  "` (same), `"- "` (gone) or `"+ "` (new); `null` when the
  prompt didn't change. `changes` is empty when only comments or layout changed.

`JobRun`:

```json
{
  "id": "01JEXAMPLE0000000000000000",
  "repo": "/Users/me/work/harbor",
  "repo_name": "harbor",
  "job": "deps",
  "agent": "claude",
  "trigger": "schedule",
  "outcome": "ready",
  "review": null,
  "needs_review": true,
  "reason": null,
  "started_ms": 1765159200000,
  "finished_ms": 1765160940000,
  "session": "01JEXAMPLESESSION000000000",
  "branch": "styrman/job-deps-20261208-0300",
  "base": "main",
  "base_commit": "a1b2c3d4e5f6a7b8c9d0a1b2c3d4e5f6a7b8c9d0",
  "commits": 3,
  "files_changed": 4,
  "insertions": 120,
  "deletions": 87,
  "summary": "Updated serde, tokio and reqwest; fixed one breaking change in api.rs. All tests pass.",
  "checks": {"state": "passed", "summary": "214 tests pass · 38 s"},
  "new_files": [],
  "waiting": null
}
```

- `trigger`: `schedule` | `wake` (a missed time, run on wake) | `watch` | `manual`.
- `outcome`: `running` | `ready` | `failed` | `no_change` | `skipped`.
- `review`: `null` | `merged` | `approved` (branch kept, ready to merge) | `discarded`.
- `needs_review`: `outcome` is `ready` or `failed`, it has a branch, and `review` is `null`.
  These are the Inbox items.
- `reason`: why it failed or was skipped, one line (`"ran past its budget of 45 min"`,
  `"skipped: claude near its limit (5h 93%)"`, `"skipped: the previous run is waiting for
  review"`, `"checks failed: 3 failing"`); else `null`.
- `session`: the agent's session (open it like any other); `null` for skipped runs.
- `branch`, `base`, `base_commit`: `null` when it never started; `branch` is also `null` once a
  run that ended without commits was cleaned up. After review `branch` stays set (as history).
- `commits`, `files_changed`, `insertions`, `deletions`: the branch against `base_commit`, at
  the end of the run.
- `summary`: the agent's last answer (up to 2,000 characters), `null` until it ends.
- `checks`: `state` is `passed` | `failed` | `timed_out` | `error`, or `null` when nothing ran
  (no commits, or no checks to run).
- `new_files`: watch runs: the new or changed files that fired it (repo-relative).
- `waiting`: while it runs, what its agent waits for in its terminal, in words: `"Claude asks
  to trust the folder"` (the agent's folder-trust question for the run's worktree). Absent
  otherwise. A running run with `waiting` is an Inbox item too: *"Job deps is waiting: Claude
  asks to trust the folder"*.

### Messages

**`get_jobs`** → `jobs`. `repo` optional: a folder inside a repo (only that repo; styrd also
starts looking at that repo's jobs from then on), or absent (every repo with jobs the phone may
see).

```json
{"type": "get_jobs", "repo": "/Users/me/work/harbor"}
```

```json
{
  "type": "jobs",
  "jobs": [JobInfo, …],
  "runs": [JobRun, …],
  "errors": [{"repo": "/Users/me/work/lab", "message": ".styrman/jobs.toml line 4: unknown key \"scheduel\" (did you mean \"schedule\"?)"}],
  "pending": [JobsFilePending, …]
}
```

`runs` is newest first: every job's last 30. `errors`: files that don't parse (their jobs
don't run until fixed). `pending`: files waiting to be accepted (their jobs are listed with
`waiting_acceptance: true`); each is an Inbox item. In team mode a `repo` outside the phone's
workspaces is refused (`error`) and not looked at. styrd also sends `jobs` (for every repo, unasked) to each connected
phone whenever a job or run changes: a run starts or ends, a review, a pause.

**`run_job_now`** → `jobs` (with the new run), or `error` with why it can't (the previous run
still running or waiting for review, a bad file, a file waiting to be accepted):

```json
{"type": "run_job_now", "repo": "/Users/me/work/harbor", "job": "deps"}
```

**`pause_job`** → `jobs`. `paused: false` resumes.

```json
{"type": "pause_job", "repo": "/Users/me/work/harbor", "job": "deps", "paused": true}
```

**`accept_jobs_file`** → `jobs`, or `error` (the file changed again since: a different
`sha256`; it has a mistake). `sha256` is the one from `pending`:

```json
{"type": "accept_jobs_file", "repo": "/Users/me/work/harbor", "sha256": "9f2c…"}
```

**`approve_job_run`** / **`discard_job_run`** → `job_run_reviewed`, or `error`:

```json
{"type": "approve_job_run", "run": "01JEXAMPLE0000000000000000"}
{"type": "discard_job_run", "run": "01JEXAMPLE0000000000000000"}
```

```json
{
  "type": "job_run_reviewed",
  "run": JobRun,
  "message": "main fast-forwarded to styrman/job-deps-20261208-0300 (3 commits)"
}
```

Other `message`s: `"branch styrman/job-deps-20261208-0300 is ready to merge (your checkout has
uncommitted changes)"`, `"discarded: worktree and branch removed"`. An approve of a branch that
moved since the run ended is an `error` whose message says so ("… moved since the run ended …;
recheck the run"): offer **recheck**.

**`recheck_job_run`** → `job_run_rechecked`, or `error`: measure a waiting run's branch again
and rerun its checks (its agent's session is ended first). The run's `outcome`, counts, `checks`
and `reason` are updated; then it can be approved.

```json
{"type": "recheck_job_run", "run": "01JEXAMPLE0000000000000000"}
```

```json
{
  "type": "job_run_rechecked",
  "run": JobRun,
  "message": "rechecked: ready, 214 tests pass · 41 s"
}
```

**`get_job_run_diff`** → `job_run_diff`: the run's branch against its base commit, as a unified
diff (same format and limit as `changes`, 400 KB), and the stat:

```json
{"type": "get_job_run_diff", "run": "01JEXAMPLE0000000000000000"}
```

```json
{
  "type": "job_run_diff",
  "run": "01JEXAMPLE0000000000000000",
  "branch": "styrman/job-deps-20261208-0300",
  "base": "main",
  "stat": " Cargo.lock | 160 +++---\n src/api.rs |   4 +-\n 2 files changed, 77 insertions(+), 87 deletions(-)",
  "diff": "diff --git a/src/api.rs b/src/api.rs\n…",
  "truncated": false
}
```

After a discard (or a merge, once the branch is deleted) there's nothing to diff: `error`.

### Morning brief and push

`morning_brief` gains `jobs`: the runs that finished since the brief's start (not skipped or
running ones), newest first, as `JobRun`s. Runs that ended `no_change` alone don't make the brief
worth a push. The headline adds *"3 jobs ran: 2 changes to review, 1
failed"*. Older apps ignore the field.

Push, once per run that ends `ready` or `failed`: title `Job ready: deps` / `Job failed: deps`,
body `<repo> · ` and the summary's first line (for a failure, the reason), category `JOB`, the
session as usual (none for a run that couldn't start), and `request` = `job-<run id>`, so a tap
can open the run. While a run's agent waits at its folder-trust question, the session's usual
approval push says so plainly: title `Job deps · harbor`, body `Job deps is waiting: Claude asks
to trust the folder` (any push about a job's session is titled after the job). `JOB` is its own kind of notification: on whenever notifications are on, like
approvals; the "when a turn finishes" setting doesn't turn it off. In team mode it goes only to
phones of people who see the run's repository.

## Permissions (team mode)

| message | needs |
|---|---|
| `get_jobs`, `get_job_run_diff` | read; non-owners only see repos inside their workspaces |
| `run_job_now`, `pause_job`, `accept_jobs_file`, `approve_job_run`, `discard_job_run`, `recheck_job_run` | owner, or an approver who is a member of the repo's workspace |
