# Night runs: explore and confirm

Design for Styrman's overnight experiments. Two kinds of run, kept apart on purpose:

- **Explore**: wide and cheap. A direction and a budget; agents try many things, everything is
  logged (dead ends too), and the morning brings a lab notebook of leads. Its results are labelled
  exploratory and can never be called a win.
- **Confirm**: narrow and locked. A plan fixed before the run; Styrman (not an agent) runs the
  evaluation; the morning brings a verdict with confidence intervals. Only a confirm run says
  "B wins".

Rhythm: explore one night, confirm the next ("Confirm tonight" on a lead pre-fills a plan).

## The plan

A plan is a YAML file in the folder, `.styrman/nights/<name>.yaml`, so it lives with the code and
shows up in review. Locking it stores the file's bytes and SHA-256 in the daemon; the run uses the
stored copy, and the report quotes the fingerprint.

```yaml
kind: confirm            # or explore
title: Faster agent, not worse
goal: Make the agent faster without it getting worse, on real tasks.
baseline: main           # branch or commit; resolved to a commit when locked
variants:                # confirm: given (branch/commit), or built by an agent from a brief
  - name: A
    ref: exp/cache-prompts
  - name: B
    ref: exp/smaller-model-for-tools
  - name: C
    brief: Batch the file reads.   # an agent builds it in its own worktree first
evaluation:
  command: python eval/run.py --tasks {tasks} --out {out}   # run by styrd in each variant's checkout
  tasks: eval/tasks.jsonl          # fingerprinted when locked
  holdout: { fraction: 0.3, seed: 7 }   # judged only on these; variants never see them
  repeats: 3
  seeds: [1, 2, 3]
  protected: [eval/]               # a variant that changes these is disqualified
  timeout_per_task: 300s
metrics:
  primary: { name: seconds, better: lower }
  guardrails:
    - { name: score, better: higher, margin: 0.01 }   # "not worse" = lower CI bound of Δ > -margin
alpha: 0.05
budget:
  stop_at: "07:30"
  max_agent_usage: 60%     # of each agent's window; the runner waits for windows, never exceeds
start_at: "18:00"
```

Explore plans have `direction`, `agents` (which and how many), `budget`, optionally an
`evaluation` used only to score leads, and no `metrics` verdict.

Data analysis confirm plans use `checks` instead of (or with) metrics; each is a command that
writes pass/fail and values:

```yaml
checks:
  - { name: seeds, command: "python analyse.py --seed {seed}", seeds: [1,2,3,4,5], agree_within: 0.02 }
  - { name: perturb, command: "python analyse.py --threshold {x}", values: [0.45, 0.5, 0.55] }
  - { name: controls, command: "python controls.py --out {out}" }   # known positives/negatives
  - { name: fresh, reproduce: true }   # rerun from a clean checkout and compare outputs' hashes
```

## The evaluation output

The command writes JSON Lines to `{out}`, one line per task and repeat:

```json
{"task": "t-0042", "repeat": 1, "seed": 1, "metrics": {"seconds": 41.2, "score": 1.0}, "ok": true}
```

Missing tasks, crashes and timeouts count as failures for that task, not as skipped.

## The runner (styrd)

A persisted state machine per run, so it survives restarts, crashes and usage limits:

`planned → locked → building (explore / brief variants) → frozen → evaluating → analysing → reported`
(or `stopped` at the budget, with a partial report).

- **Checkouts**: every variant and the baseline get their own git worktree at their resolved commit
  under the daemon's data dir. Nothing touches the user's checkout.
- **Freeze**: after building, each variant is a commit. Its `protected` paths are compared with the
  baseline's (tree hashes); a difference disqualifies the variant and says which file.
- **Evaluate**: styrd runs the command itself (not an agent) in each checkout, same environment,
  each repeat and seed, with per-task timeouts. Raw output is kept.
- **Analyse**: per variant against the baseline, on the holdout tasks only, paired by task:
  - primary metric: mean Δ with a 95% bootstrap CI (10,000 resamples, fixed seed);
  - guardrails: not-worse when the CI's bad-side bound stays within the margin;
  - flaky tasks (outcome differs across repeats of the same commit) listed separately and left out
    of the verdict;
  - several variants: Holm correction across them.
  - Verdict per variant: *better*, *not better*, *worse*, *disqualified*, *incomplete*.
- **Report**: Markdown plus a chart (PNG), saved as a **result package** (provenance: plan
  fingerprint, commits, task-set fingerprint, raw outputs). A morning notification links to it.
  "Apply B" creates a reviewable change (branch/patch); nothing is merged on its own.

## Explore mode

Built. An explore plan (`styr night new --explore <name>` writes a commented template):

```yaml
kind: explore
title: Faster tool loops
direction: Make tool loops faster without losing edit quality.
agents: { claude: 2, codex: 1 }    # attempts per agent on the direction
ideas: [3, 7]                      # optional: ideas from `styr ideas`, one attempt each
baseline: main                     # optional: what attempts branch from (default: checked out)
eval: python eval/quick.py         # optional: run in each worktree at the end
budget:
  per_agent_minutes: 60            # each attempt stops after this (default 60)
  total_minutes: 240               # agent-minutes for the whole night
  max_agent_usage: 80%             # skip or stop an agent past this much of its window (default 90%)
  stop_at: "07:30"                 # everything stops; the notebook is written
unattended: { allow: [inside_worktree, "cargo test"], also: workspace_rules, otherwise: deny_and_log }
```

Parsing is strict (unknown keys are errors) and `styr night check` names the mistakes: a direction
without `agents`, confirm-only keys (`variants`, `evaluation`, `metrics`, `checks`, `alpha`),
more than 12 attempts, budgets out of range, risky commands in the allow list (`git push`, `rm -rf`,
…, which are never allowed at night), `also`/`otherwise` values it doesn't know, ideas that don't
exist. Its notes say how the night will run (attempts, minutes, base).

The run (styrd, `crates/styrd/src/night_explore.rs`):

- At start every attempt is launched as an **own-branch session** (the same machinery as
  `styr new --worktree`): branch `night/<name>/<n>-<agent>` from the base, its own worktree, a
  normal shared session called `night <name> · <title>` you can open from the app.
- The agent's prompt is the direction (or the idea's text) plus a footer: an unattended
  exploratory night, nobody watching; its own branch and worktree only; try things and commit each
  attempt; keep a short log in **`.styrman/attempt.md`** (what was tried, what happened, the
  evidence, and a last line `Outcome: lead` or `Outcome: dead end` with why); show figures with
  `styr show` so they become result packages; never claim a win; what's allowed unattended; its
  minutes; the eval command if any.
- Budgets: an attempt past `per_agent_minutes`, the night past `total_minutes` (agent-minutes
  used) or `stop_at`: its turn is stopped and the session ended. An agent at `max_agent_usage` of
  its usage window isn't started (the attempt is `skipped: codex near its limit (5h 93%)`) or is
  stopped if running. Attempts start together; the state is saved after every change, so a
  restarted styrd picks up the running night (attempts whose agent is gone count as ended).
- When an attempt ends, styrd reads and removes the log (it stays out of the branch), commits
  what the agent left uncommitted ("Night: what the attempt left uncommitted"), runs the
  project's checks on the branch if it has commits, and runs `eval` in the worktree (its
  numbers are kept: a JSON object (the whole output or its last such line), else `name: value` or
  `name=value` lines, with the base's numbers from the same command
  run once on the base). An attempt without commits is a dead end and its branch is discarded.
- Leads: attempts whose log says lead (or, with no verdict in the log, that left commits),
  ranked by evidence: checks passed, commits, figures, eval numbers, a log. Dead ends
  with the log's reason (or "no commits", "skipped: …").

## Ideas as the night's work

An explore night can take its directions from the folder's ideas (the 💡 list):

- `ideas: [3, 7]` uses the numbers `styr ideas` shows. Each idea is one attempt, done by the agent
  the idea names ("(Codex, M)"; when it names none, the first of `agents`, else Claude), in its
  own worktree.
- The notebook has one entry per idea (a lead or a dead end), with its branch, checks, figures.
- The idea shows the try: "tried 9 Dec, branch ready" (or "dead end", "discarded"), in
  `styr ideas` and the app. It is marked done (removed) only when its branch is applied.
- Competing ideas can go to "Confirm tonight" to be measured.

## Approvals at night

Nobody is awake to press Allow, so the plan says what agents may do unattended:

```yaml
unattended:
  allow: [inside_worktree, "cargo test", "cargo build", "xcodebuild", "python eval/"]
  also: workspace_rules        # the workspace's Always allow rules (team), or your own for this folder
  otherwise: deny_and_log      # never wait; the notebook lists what was refused
```

While the night runs, styrd answers every permission request from **that night's own sessions**
itself (hooks and screen-detected prompts alike), never waiting for a human; other sessions are
untouched. In order:

1. Writes (edit, delete, move) outside the attempt's own worktree: always refused.
2. Risky commands (`git push`, `rm -rf`, `sudo`, …): refused, "never at night".
3. A workspace `deny` rule matching it: refused.
4. The allow list: `inside_worktree` (edits and reads inside the worktree), a command prefix
   (`cargo test` matches `cargo test -q`, as Always-allow rules match), a path prefix ending in
   `/`, or a tool name.
5. `also: workspace_rules`: the workspace's (or your folder's) Always allow rules.
6. Otherwise refused and logged.

Every answer is recorded with the attempt and why; the notebook lists what was refused
("refused: git push (never at night)") and counts what was allowed. Nothing a night does touches
the user's checkout or any branch but its own.

## Morning notebook

When every attempt has ended (or at `stop_at`, or on `styr night stop`), styrd writes the
notebook: stored with the night (`notebook` in `NightDetail`), written as a Markdown result package
(`.styrman/nights/<name>.notebook.md`, its `report_result_id`), pushed as "Night <name>: 3 leads,
5 dead ends", and listed in the morning brief. Wording everywhere is exploratory: leads are worth
confirming, never a win or "better".

Per lead:

- **Confirm tonight** (`styr night confirm <id> <lead>`, `POST /v1/nights/{id}/confirm`): writes a
  draft confirm plan `.styrman/nights/<name>-lead-<n>.yaml` with the base as baseline and the
  lead's branch as variant (the explore eval command, if any, noted in a comment). It isn't locked or
  started; fill in the evaluation and `styr night check` it.
- **Apply** (`styr night apply <id> <lead>`, `POST /v1/nights/{id}/leads/{n}/apply`): the
  own-branch apply, same rules: fast-forward only when the base is checked out and clean, and
  failing checks stop the first apply (apply again to go ahead). Applying an idea's lead marks the
  idea done.
- **Discard** (`styr night discard <id> <lead>`, `POST /v1/nights/{id}/leads/{n}/discard`; a dead
  end's branch with `--dead-end` / `/dead_ends/{n}/discard`): removes the branch and worktree.

## Interfaces

- CLI: `styr night new [--explore|--confirm] <name>` (writes a plan template),
  `styr night check <name>` (validates; for confirm, dry-runs the eval command on 3 tasks),
  `styr night lock <name>`, `styr night start <name> [--at 18:00]`, `styr night status [<id>]`
  (explore: attempts and the notebook), `styr night stop <id>`, `styr night report <id>`,
  `styr night apply <id> <variant|lead>`, `styr night confirm <id> <lead>`,
  `styr night discard <id> <lead> [--dead-end]` (leads numbered from 1).
- HTTP for the app: `GET /v1/nights`, `GET /v1/nights/{id}` (plan, state, per-variant progress, verdicts),
  `POST /v1/nights/{id}/{lock|start|stop}`, `POST /v1/nights/{id}/apply {variant}`,
  `POST /v1/nights/{id}/confirm {lead}` (explore → a confirm plan draft),
  `POST /v1/nights/{id}/leads/{n}/{apply|discard}`, `POST /v1/nights/{id}/dead_ends/{n}/discard`.
- App: a "Night runs" place.
  - The tonight view is a timeline like a night sky, 18:00 to 08:00: each variant (confirm) or
    attempt (explore, with its agent, idea and minutes) a bar filling as it works, then the stages.
  - The plan, shown locked, with its fingerprint.
  - The morning verdict, with a chart and confidence intervals, or the notebook.
  - Apply (confirm); per lead Confirm tonight / Apply / Discard (explore), each lead with its
    evidence, exploratory eval numbers, figures, branch and log; dead ends; refused actions.

## Wire shapes (JSON, snake_case)

`GET /v1/nights` → `{"nights": [NightSummary]}`; `GET /v1/nights/{id}` → `NightDetail`.

```json
{
  "id": "01J…", "name": "faster-agent", "title": "Faster agent, not worse",
  "kind": "confirm", "folder": "/Users/me/work/harbor", "machine": "studio",
  "state": "evaluating",
  "plan_sha256": "9f2c…", "locked_ms": 1765123200000,
  "start_at_ms": 1765126800000, "stop_at_ms": 1765175400000,
  "started_ms": 1765126805000, "finished_ms": null,
  "variants": [
    {"name": "baseline", "commit": "a1b2c3d", "state": "evaluating", "progress": 0.62,
     "tasks_done": 744, "tasks_total": 1200, "verdict": null, "disqualified": null},
    {"name": "B", "commit": "e4f5a6b", "state": "done", "progress": 1.0,
     "tasks_done": 1200, "tasks_total": 1200,
     "verdict": "better",
     "primary": {"metric": "seconds", "delta": -9.4, "ci_low": -11.0, "ci_high": -7.9, "relative": -0.23},
     "guardrails": [{"metric": "score", "delta": -0.004, "ci_low": -0.008, "ci_high": 0.001,
                     "margin": 0.01, "ok": true}],
     "disqualified": null},
    {"name": "C", "commit": "c7d8e9f", "state": "disqualified", "progress": 0.0,
     "tasks_done": 0, "tasks_total": 1200, "verdict": "disqualified",
     "disqualified": "changed eval/score.py"}
  ],
  "stages": [
    {"name": "build", "started_ms": 1765126805000, "finished_ms": 1765130000000},
    {"name": "evaluate", "started_ms": 1765130000000, "finished_ms": null},
    {"name": "analyse", "started_ms": null, "finished_ms": null}
  ],
  "flaky_tasks": 12, "holdout_tasks": 360,
  "report_result_id": null,
  "notebook": null
}
```

- `kind`: `confirm` | `explore`.
- `state`: `planned` | `locked` | `building` | `frozen` | `evaluating` | `analysing` | `reported` |
  `stopped` | `failed`.
- `verdict`: `better` | `not_better` | `worse` | `disqualified` | `incomplete` | null.

`NightDetail` adds `"plan_yaml": "…"` (the locked text). Explore runs have empty `variants`,
stages `explore` and `notebook`, `state` `building` while attempts run and `analysing` while
the notebook is written, and `attempts`:

```json
[{"index": 0, "agent": "codex", "title": "Cache tool schemas", "idea_id": "i9", "idea_number": 3,
  "session": "01J…", "branch": "night/wide/1-codex", "state": "running",
  "started_ms": 1765126805000, "finished_ms": null, "minutes": 60, "progress": 0.4,
  "note": null, "outcome": null}]
```

`state`: `waiting` | `running` | `done` | `stopped` | `skipped` | `failed`; `outcome`: `lead` |
`dead_end` once ended. The `notebook`:

```json
{"headline": "Night wide: 1 lead, 1 dead end, 1 action refused",
 "leads": [{"title": "Cache tool schemas", "evidence": "2 commits · checks passed · …",
            "result_ids": ["…"], "branch": "night/wide/1-codex", "attempt": 0, "agent": "codex",
            "session": "01J…", "commits": 2, "checks_state": "passed", "checks": "…",
            "eval": [{"name": "score", "value": 0.81, "base": 0.77}], "log": "…",
            "idea_id": "i9", "review": null}],
 "dead_ends": [{"title": "Smaller model for edits", "why": "score dropped 6 points", "attempt": 1,
                "agent": "claude", "branch": null, "log": "…", "idea_id": null, "review": null}],
 "refused": [{"at_ms": 1765130000000, "attempt": 1, "agent": "claude", "action": "git push",
              "why": "never at night"}],
 "allowed": 14}
```

`review` records what was done with it: `applied`, `kept` or `discarded`.

Actions:
- `POST /v1/nights/{id}/lock`, `/start`, `/stop` → `NightDetail`.
- `POST /v1/nights/{id}/apply {"variant": "B"}` → `{"branch": "…"}`.
- `POST /v1/nights/{id}/confirm {"lead": 0}` → `{"name": "…", "plan_yaml": "…", "path": "…"}`, a
  draft confirm plan (leads 0-based over HTTP).
- `POST /v1/nights/{id}/leads/{n}/{apply|discard}`, `/dead_ends/{n}/discard` →
  `{"message": "…", "night": NightDetail}`.

The morning brief has `nights: [{id, name, title, kind, state, headline, result_id, finished_ms}]`;
an idea a night tried has `tried: "tried 9 Dec, branch ready"`.

## Build order

1. Confirm runs with given variants (branches/commits): plan, lock, checkouts, freeze, evaluate,
   analyse, report, CLI, API. (Claude)
2. App: Night runs place, timeline, plan, verdict, apply. (agy, against fixtures from step 1's types)
3. Agents in their own worktrees (idea 5). (Codex)
4. Explore mode on top of 3: plans, own-branch attempts, unattended answers, the notebook and
   lead actions, the app's attempts and notebook. Built. (Brief variants for confirm nights and
   data-analysis checks are still to do.)
5. Schedules (idea 8) for `start_at` and recurring nights.
