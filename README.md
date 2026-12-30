<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/logo/styrman-glyph-light.svg">
    <img src="assets/logo/styrman-glyph.svg" alt="Styrman" width="120">
  </picture>
</p>

<h1 align="center">Styrman</h1>

<p align="center"><b>Leave your desk. Stay at the helm.</b></p>

<p align="center">
  Claude Code, Codex and Antigravity in your pocket.<br>
  See which agent needs you, approve the command it's waiting on, and send the next prompt,<br>
  while the work keeps running on your Mac.
</p>

<p align="center">
  Free · Open source · No account · Runs on your own tailnet
</p>

<p align="center">
  <img src="site/images/app-list.webp" alt="Every agent in one list" width="260">
  &nbsp;
  <img src="site/images/app-claude.webp" alt="A Claude Code session on the phone" width="260">
  &nbsp;
  <img src="site/images/app-codex.webp" alt="Approving a Codex command" width="260">
</p>

---

Your agents work for an hour, then stop for ten seconds of your attention: *"Allow `cargo test`?"* If you're not at the terminal, they sit there and wait. Styrman sends that question to your phone, so you can answer it from the sofa, the coffee queue or a walk.

## Give the Lead a goal

Run `styr lead` and send `Take this goal: …` in the Lead session. The Lead records the goal, delegates scoped work, gets a cross-family review, and runs checks. Lead goal limits default to $2, $8, or $20 by size with a 25% review reserve. Allow the goal's permit once, and its Claude helpers edit and commit in their own worktree and run the named checks without asking each time; everything else still asks. [Lead goals in the guide](docs/guide.md#give-the-lead-a-goal)

## What you get

- **🧭 Every agent, one list.** Claude Code, Codex and Antigravity side by side, across all your repos — and across several machines if you pair more than one, each session tagged with its machine. Where an agent last answered or asked you something goes on top, and each agent's helpers stay under it.
- **Projects.** Pin folders and repos on each machine, filter sessions by project, and start an agent from a project on iPhone, iPad, or Mac. [Guide](docs/guide.md#projects)
- **Lead across repos.** Run `styr repos` for one digest grouped by repository, or `styr lead` for a shared agent that reports on the work and starts helpers when you ask. You can also hold **+** in the app and choose **Start Lead**. [Guide](docs/guide.md#lead-across-repos)
- **✅ Approve the exact command.** The card shows what the agent will run, word for word. Allow once, always, or deny. The first answer wins, from the phone or the keyboard.
- **See why a request was decided.** Permission cards show which Styrman rule or policy applied, its scope, and who can change it. Tap a workspace or learned rule to open its settings.
- **🧠 Approvals that learn.** Allowed `cargo test` in a repo five times and never denied it? The app offers one tap: *Always allow it here?* Accept, and Styrman answers those requests "allow once" for you, with a line in the conversation saying so. Your rules are listed in Settings › Notes & rules (swipe to remove) and in `styr allow`. Never offered for deletes, chained commands, or risky ones like `rm`, `git push` or `curl` ([guide](docs/guide.md#approvals-that-learn)).
- **🙋 Don't ask me this again.** **Always for this repo** on an approval makes the always-allow rule at once. On a multiple-choice question it keeps your pick, and the next helper that asks the same question in that repo, with the same options, gets your answer, with a line in the conversation and an **Undo**. Never for yes/no confirmations, questions about pushing, deleting, installing or sending, or typed answers. Listed in Settings › Notes & rules and in `styr answers list` ([guide](docs/guide.md#dont-ask-me-this-again)).
- **💬 Keep it moving.** Read the live conversation (replies in serif or sans, at your phone's text size) and every tool call, and send the next prompt. It's typed into the real terminal session. Drafts and unsent messages survive reconnects, and prompts queued for an agent survive a daemon restart.
- **🖼️ See what they made.** Agents can show you a plot, a screenshot or a PDF right in the conversation (`styr show`), and any PDF or image named in a reply opens on tap. Zoom, share or save.
- **🔔 Only the pings that matter.** A notification when an agent needs approval or finishes a long turn, with Allow and Deny — or a reply when a turn finishes — right on it. Long-press one on the iPhone to read the whole answer and tap a next step, see the full command before allowing it (or deny and say why), or pick an answer to a question; the card fetches it straight from your Mac, so the push itself carries only an id. A widget shows who's working (and a Live Activity, if you switch it on).
- **Now, in a round-up, or never.** Pick when each kind of alert comes: right away, counted in one notification at times you choose, or not at all. Off for a walk? **Bundle finishes for 30 minutes** gives you one count at the end ([guide](docs/guide.md#using-it)).
- **Notify on every reply.** Turn this on in a session’s menu to get a push for its short replies too, even while the app is connected.
- **Slack notifications.** Send approval, question, error, and job alerts to a Slack channel, with one thread per session. Optionally let listed people send prompts and answer one-time approvals in Slack. [Setup and privacy options](docs/guide.md#slack-notifications).
- **🎙️ Talk, listen, or go hands-free.** Dictate a prompt on a walk, and have replies read aloud, each agent in its own voice. For natural voices, run `styr voice setup`: the open-source [Kokoro](https://huggingface.co/hexgrad/Kokoro-82M) model then reads English replies, made on your Mac (Apple Silicon). Turn on **Walk mode** (headphones only) to stay hands-free: replies are read aloud, dictation starts and sends after a pause. Say `cancel` to drop the draft, `stop` to interrupt, `read again` to repeat, or `next` to hear which other session needs you. Enable **Approve by voice in Walk mode** in Settings › Voice to use `approve` or `deny` for eligible one-time approvals. Walk mode reads your choice back and gives you time to say `cancel`. **Walk mode in the Inbox** reads each card that needs you aloud and takes `approve`, `deny`, an option number, `next`, `repeat` or `stop walking`; risky and free-text cards are left to the screen.
- **⌨️ Your own terminal.** Open a shell on any of your machines from the app, in a session's folder or at home, with esc, tab, ctrl and the arrows a tap away. It's yours alone: not shared with agents or other people, and the Styrman audit log excludes what you type. Your shell keeps its normal command history.
- **📁 Browse your files.** Look through a machine's folders from the app, read-only: git badges, code with syntax colouring, Markdown, images, PDFs and CSV tables. Share a file, copy its path, or tap **Ask about this** to put `@file` in the session's message box. Secrets like `.env` and SSH keys are never shown; in team mode people see only their workspaces.
- **🚀 Start from anywhere.** Pick a machine (when you've paired several), an agent and a folder, and it opens in a new terminal tab, already on your phone.
- **🌿 Give an agent its own branch.** Start a session in a separate Git worktree, then review and apply or discard its branch from the phone or with `styr branch`. ([guide](docs/guide.md#agents-in-their-own-worktrees))
- **Shared-checkout warnings.** See when another visible session is already working in the checkout you’re about to use. Continue there or start in its own branch. Run `styr status --checkout` to see sessions grouped by worktree. ([guide](docs/guide.md#agents-in-their-own-worktrees))
- **Tiered code review.** `styr review <branch|session>` uses a cheap first-pass reviewer, with a stronger review only for security-sensitive, large or uncertain changes. See the findings, removals, tier reasons and estimated cost before Apply. ([usage guide](docs/usage.md#tiered-code-reviews))
- **Continue on another Mac.** Review the goal, handoff notes, Git changes and unpushed commits, then start a fresh agent session in its own worktree on your other Mac.
- **🤝 Agents that consult each other.** Ask Claude to get a second opinion from Codex (`styr ask codex …`), or tap **Ask another agent** from a session's menu, also to an agent working in another repo. Helper answers appear in the parent timeline, with a tap to open the helper's session. When a helper needs your approval, it shows on its lead's card and in the lead's conversation, so you never have to dig for it.
- Agents started directly by a shared session are shared and shown under that session when their hooks report. Turn this off with `styr config auto-helpers off`.
- **☀️ Morning brief.** One card on what every agent did overnight, what waits for you and what broke, each row a tap from the session or deck; optionally pushed at a time you pick (`styr brief`, `styr config brief-time 08:00`).
- **Read-only mail.** See unread mail that needs you in the morning brief, and approve Gmail or Outlook search and reading per agent session. [Mail setup](docs/guide.md#mail-read-only)
- **📥 One Inbox for everything waiting.** Every agent's open question, approval or latest answer across all your repos and Macs, answered right there. Back after a while, it opens with what each agent did meanwhile. When there's a real choice, an answer ends in up to three next steps as buttons.
- **💥 Crash cards.** When the app crashes, one Inbox card says where, in which build and how often ("iPhone app crashed · SessionListView.apply · build 99f365e1 · 2× today"), with the stack, and **Fix it** starts a small helper on it. Before any install, a crash rehearsal taps through the app in the simulator against a misbehaving fake Mac and refuses the install on a crash or hang (owner only, see the [guide](docs/guide.md#crash-cards)).
- **🛟 After a crash.** When the Mac (or Styrman) went down mid-work, the next start lists what was interrupted: each session's repo, branch, uncommitted files and goal with a suggestion (resume, handoff or nothing), and the build-queue items, marked interrupted and never re-run. The Lead gets the list once (or the next Lead does), your phone one push and a Recovery card with **Resume**; `styr recover` prints it. Styrman only reports (see the [guide](docs/guide.md#after-a-crash)).
- **🩺 A health score for every app build.** The Mac counts, per build of the app, how often the connection dropped while the app was in the foreground, how long reconnecting took, missed heartbeats, crashes and failed launches (14 days). `styr builds` lists each build next to the one before it and flags one that is clearly worse; you get one push when a fresh build is. `styr builds verdict <commit>` answers with its exit code (0 healthy, 1 worse, 2 not enough data), for an install script to ask before a build becomes the known-good one (see the [guide](docs/guide.md#build-health)).
- **🚢 Ship it.** Finished features gather on one Inbox card. One tap merges them, runs the checks, backs up, installs and checks health with the steps in `.styrman/ship.toml`, and undoes the install by itself if the health check fails (owner only, see the [guide](docs/guide.md#ship-it)).
- **🔁 Recurring jobs.** Standing orders for an agent in `.styrman/jobs.toml`: *every night, update the deps, run the tests, fix what broke*, or *when new files land in `data/incoming`, run QC on them*. Each run works in a worktree and branch of its own as a normal session you can open, gets the project's checks, and ends as a change you approve or discard from the phone; nothing is pushed or merged by itself. Runs skip agents near their usage limit and show in the Inbox and morning brief (`styr jobs`, see the [guide](docs/guide.md#recurring-jobs)).
- **Saved run forms.** Publish a form in `.styrman/forms/` so people can fill in inputs and start a session from iPhone, iPad, or Mac. Owners review and accept file changes with `styr forms accept`. Each run records the inputs, the final instructions, and who started it. See [saved run forms](docs/forms.md).
- **Apps that run agents through Styrman.** Let an app such as Lunta run Claude or Codex in one folder you pick: you allow it once in Styrman, and its token can reach only that folder's sessions. Its actions are audited, and its approvals still reach your phone. You can revoke it in `styr devices`. See [apps](docs/apps.md).
- **🧪 Done, checked.** When an agent ends a turn that changed code, Styrman runs the project's own tests itself and puts the verdict under the reply: **✓ Checked: 214 tests pass · 38s** or **✗ Claims done, tests fail: 3 failing**, with the output a tap away. It reads what to run from `.styrman/checks.toml`, or guesses it conservatively (cargo, npm, pytest, go, `make test`); a failing result also shows in the Inbox and the morning brief (`styr checks`, see the [guide](docs/guide.md#done-checked)).
- **📝 Review a change from the phone.** In a session's Changes, tap a line of the diff (click on the Mac; long-press or right-click for several lines) and leave a comment: "rename this", "why?". Comments collect across files as a pending review, kept on the device until you send it. **Send review** hands them to the agent as one message, like a pull-request review: each comment with its file, line and quoted code, plus an optional overall note, as **Request changes** or **Just questions** (see the [guide](docs/guide.md#review-a-change)).
  **Mark reviewed** bookmarks the current version so **Since your last review** can show just the later edits and flag older check results.
- **↩️ Undo a turn.** Before each turn Styrman quietly saves the folder (including new files, never touching your git history, index or stash). **Revert this turn** shows what would change, including any later turns or other agents' edits it would also undo, and a revert can itself be undone.
- **📓 Shared notes for all agents.** One notebook per repo (and one for everywhere) that every agent, Claude, Codex or agy, is given when it starts: decisions, gotchas, commands that must not be run, each with who added it and when, pinned ones first. Agents keep it too: when one learns something later agents should know, it suggests a note (`styr notes propose`), and the phone shows it in the Inbox (*Claude suggests a note for styrman*) with Add, Edit then add, or Dismiss. Nothing an agent suggests reaches another agent until you add it (`styr notes`, see the [guide](docs/guide.md#shared-notes)).
- **Work strip.** A session that starts helpers shows the features it is working on above its conversation ("3 in progress · 1 ready to install"); tap for each one's stage, note, helpers and commit. Agents move them along with `styr work set`. A **Work** row in the session list opens all of it at once, across sessions and Macs, with job and night runs. [Guide](docs/guide.md#work-strip)
- **🧑‍✈️ See the crew.** When agents ask each other for help, a strip at the top of the session shows the lead and its helpers, with a dot travelling along the line as they talk; tap one to switch, and the view slides the way they sit. On the Mac and iPad a Fleet view shows every machine, session and helper at a glance.
- **🗂️ A tidy list.** Sessions nobody has touched for a couple of hours fold into **Quiet**, a tap away, so the list shows what's moving.
- **🔬 Night runs.** *Explore* nights send several agents (or your ideas) off on a direction, each on its own branch with a budget, started inside their own sandboxes, with their approvals answered from the plan's rules (nothing reaching outside the attempt's worktree) so nobody has to be awake; the morning brings a notebook of leads with evidence and dead ends with reasons, all marked exploratory, and per lead Confirm tonight, Apply or Discard. *Confirm* nights lock a plan (goal, metric, test set, budget, stop time): Styrman runs the evaluation in its own checkouts, compares the variants with confidence intervals, and has a verdict and a chart ready in the morning (`styr night`, see the [guide](docs/guide.md#night-runs)).
- **📦 Results, kept with what made them.** Every figure, report or PDF an agent shows is saved with its inputs, code version, command, agent and time; browse a repo's results, compare versions and approve one (`styr results`).
- **🃏 Card decks.** Label images from your phone: point Styrman at a folder with `items.json` and swipe through; answers land in `answers.jsonl` for the agent or tool that asked (`styr deck`).
  Share an open deck with a browser link using `styr deck share <id>`. [Share a deck by link](docs/card-deck.md#share-a-deck-by-link)
- **Human tasks (daemon/CLI).** Post pick, compare, form, approval or swipe tasks from a folder, and wait for answers with `styr task`. Tasks go to the machine owner by default; the owner can enable routing to other people or workspace teams with `styr config tasks agents-to-people on` (off by default; workspace membership required). The generic app screens are a follow-up; see [task contract](docs/card-deck.md#tasks-for-people).
  Use `styr task queue [--json] [--closed N]` to see the owner's queue. In team mode, use `styr task claim <id>`, `styr task unclaim <id>`, or `styr task handoff <id> --to <person name or id> [--note <text>]`. See [routing, claims and privacy](docs/card-deck.md#routing-claims-and-privacy).
  Integrations can also post tasks over HTTP with a token from `styr task token create <name>` and receive a signed callback when a task closes. [HTTP posting and callbacks](docs/card-deck.md#post-tasks-over-http)
  Send an agent's compare, form or approve task back with **Return for revision** and a reason; the agent gets the reason and can post a linked replacement. [Return a task for revision](docs/guide.md#return-a-task-for-revision)
- **⛵ A boat to sail.** Tap the little boat over a chat for a sailing game you steer with the ship's wheel; in team mode each workspace keeps a leaderboard.
- **🎯 Goals, tasks and ideas.** Give several agents one goal and see their answers side by side, or run the same task on two agents. Queue tasks per folder for worker sessions, and jot down ideas offline.
- **👥 Team mode.** Share a Mac or server with colleagues: people with roles (owner, approver, member, viewer), workspaces with per-command/tool approval levels (auto-allow, member, approver-only, deny) and "Always allow in this workspace", **claim and hand off** on Inbox items with teammate notes and Mine/Unclaimed/All filtering, approvals routed to the right people, an audit log of who did what, and a sailing leaderboard per workspace for the game behind the boat over each chat (`styr team on`, see the [guide](docs/guide.md#team-mode)).
- **Daemon health.** `styr health --json` shows how close the daemon is to its limits. At 70% it warns in `styr status` and `styr doctor`. At 90% open-file use or sustained event bus pressure, the owner gets a push and a warning in Settings. See [Daemon health](docs/guide.md#daemon-health).
- **🖥️ Keep working with the laptop closed.** Run the daemon on a Linux server or VPS (x86_64 or arm64) and the app treats it as one more machine. One command installs it from the release, as a systemd user service: `curl -fsSL https://raw.githubusercontent.com/christoffermattssonlangseth/styrman/main/packaging/install-linux.sh | sh` (see [Server mode](docs/guide.md#server-mode-linux)).
- **💻 Also on your Mac.** The same app builds for the Mac (Mac Catalyst), with the session list on the left and the open session on the right. Return sends, Shift-Return adds a new line, `⌘N` starts a session and `⌘,` opens settings.
- **🩺 A Mac that stays reachable.** The daemon watches load, memory, swap and disk. When the Mac is strained it holds new builds and tells the agents; when it gets critical you get one push with the causes, and can end idle helpers or shut down unused simulators from the phone (`styr machine`, see the [guide](docs/guide.md#when-the-mac-is-strained)).
- **🛟 Agent updates, checked.** When Claude Code, Codex or agy updates, Styrman checks the new version on its own, approval menus included, and tells you before a changed screen leaves you stuck (`styr agents`).
- **📊 Check your headroom.** With Karv on your Mac, see how much of each plan is left and when it resets.
- **🔀 Route work by budget.** `styr usage` shows each agent's 5-hour and weekly room (from Karv, Codex's logs and limit messages). When an agent runs out mid-session you get one push and a **Continue with Codex** button; `styr handoff` and `styr new auto` hand work to whoever has room.
- **💳 API-billing warning.** If a shared Claude session switches from your subscription to an API token or key (usage billed to Claude Console), you get one push telling you to run `/login` in that session. Styrman also won't start a new Claude session while `claude auth status` shows an API-key sign-in (you, not an agent, can start it anyway with `styr new --allow-api-billing`). Both are quiet on machines that haven't used a subscription login in the last 30 days.
- **🎨 Looks.** Settings → Look: Classic (as before), Night Bridge (depth from tone, glass on what floats) or Harbour (deep navy). Try toggles beside it switch single changes on and off: a system font for labels, a cleaner set of text sizes, a live countdown on approvals, and more. All start off.
- **🔁 Restart over SSH.** `styr service restart` over SSH asks the running styrd to restart itself (after checking the new binary starts) instead of stopping something it can't start again.
- **Handoff notes and context packs.** Carry recent task context to a new agent in the same repository and area, or prepare a bounded strong-model context pack for a lighter worker (`styr notes handoff`, `styr pack`, `styr new --pack`). See the [usage guide](docs/usage.md#handoff-notes).
- **Usage balancing.** Check reading freshness, reserve Claude for your own work, defer large starts until reset, and see approximate cost by task size. See the [usage guide](docs/usage.md).
- **Work-kind routing.** An editable policy classifies briefs and auto-sized work, leaning light for everyday tasks and stronger for design and security. Named agents stay pinned; only an `auto` start can select a provider by rule (otherwise it picks the agent with most room). Starts without a brief or explicit size/model/effort use agent defaults. Unsized jobs/nights opt in with `routing = true` / `routing: true`. Explicit models pin their provider and effort-only starts keep the agent’s default model. See [routing and sizing](docs/usage.md#routing-and-cheaper-defaults). Usage substitutions are recorded separately.
- **📏 Pick the model by task size.** `styr new claude --size small "rename …"` starts Claude on haiku at low effort, `--size large` on opus at high; agents starting helpers judge the size themselves, `auto` guesses it from the prompt, jobs take `size = "…"`, and the app's New session has a Size picker. The model goes in through the agent's own launch flags (never `/model`); `styr config sizes` shows and changes the table and `--stats` how each size's runs went.

## Nothing changes at your desk

Keep using `claude`, `codex` and `agy` exactly as you do now. Sessions stay private until you type one command in them:

```
/styr        share this session with your phone
/styr off    stop sharing
```

## Private by design

- **Your Mac, your tailnet.** The phone talks straight to your Mac over Tailscale. There's no Styrman server, no account and no cloud copy of your code.
- **Short push alerts.** Apple's push service sees "Claude · repo", and nothing more unless you turn details on. If you configure Slack, Slack also receives the alerts you enable.
- **Fails open.** If Styrman is down, your agents behave exactly as they would without it.
- **Nothing is approved behind your back.** Every permission waits for a real answer, unless you made a rule for it yourself; each one is visible, removable, and noted in the conversation when it answers.

The full list is in the [security section of the guide](docs/guide.md#security).

## Get started in three minutes

You need an Apple Silicon Mac, and Tailscale on the Mac and the phone.

```sh
brew tap christoffermattssonlangseth/styrman
brew trust christoffermattssonlangseth/styrman
brew install styrman
styr setup      # one step: hooks, service, routing, then scan the QR code with your phone
styr doctor     # checks everything; `styr doctor --fix` repairs what it finds
```

Then type `/styr` in a session and pick up your phone.

**The apps.** The iPhone app is coming to TestFlight soon; until then, build it from `ios/` with Xcode. The Mac app builds from source the same way (`cd ios && xcodegen`, open `Styrman.xcodeproj`, scheme **Styrman**, destination **My Mac (Mac Catalyst)**), and pairs by clicking the `styrman://pair` link that `styr pair` prints. The Android app builds from `android/`. All three are explained in the [guide](docs/guide.md).

**A second machine.** Run the same install on another Mac (such as a remote or work Mac), then pair it from **Settings → Add a machine…** (Settings keeps one section per machine). Make sure the machine's firewall allows incoming connections to `styrd`, and pass `styr pair --url <ws://…>` if its Tailscale name isn't detected.

## Learn more

- **[Guide](docs/guide.md):** installing from source, push notifications, each agent's quirks, the phone, the CLI, and security.
- **[Development](docs/development.md):** building, testing, repository layout, and adding support for a new agent.
- **[Design](docs/design.md):** how it works and why.

<p align="center"><sub><i>Styrman</i> is Swedish for "helmsman". MIT licensed.</sub></p>
