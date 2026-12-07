# Night run demo

A tiny, made-up project to try a confirm night on: no real agent, just a fake
evaluation (`eval/run.py`) that turns `app/config.json` into seconds and a score
per task.

```sh
./setup.sh /tmp/night-demo     # a throwaway git repo with four variant branches
cd /tmp/night-demo
styr night check faster        # checks the plan, tries the evaluation on 3 tasks
styr night start faster        # locks it and starts now (or --at 18:00)
styr night status              # this folder's nights; then `styr night status <id>`
styr night report <id>         # the Markdown report (also kept under `styr results`)
styr night apply <id> cache    # a branch night/faster/cache; nothing is merged
```

The plan (`.styrman/nights/faster.yaml`) compares four variants with `main`:

| Variant | What it changes | Expected verdict |
|---|---|---|
| cache | 35% more speed | better |
| tweak | 0.3% more speed, lost in the noise | not better |
| sloppy | faster, but careless on hard tasks | worse (score guardrail) |
| cheat | edits `eval/run.py` | disqualified |

The whole night is 30 holdout tasks × 2 repeats × 4 checkouts and takes about a
minute. Styrman keeps the raw output, the report and its chart with the plan's
and the task set's fingerprints.
