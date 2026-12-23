# Card decks

Swipe through small images on the phone and label each one; the answers land in a file on the
Mac. Generic (any app can start one); first user: Pictor's spot review.

## Starting one (the Mac)

A folder with:

- `items.json`: `[{"id": "s-0001", "image": "0001.png", "context": "0001_ctx.png", "channel": "At488", "sample": "Biochain D"}, …]`.
  `context`, `channel` and `sample` are optional. Images are paths relative to the folder (PNG or JPEG, at most 2 MB each, at most 500 items).
- optional `deck.json`: `{"title": "Batch 12", "source": "Pictor", "reviewers": ["Anna", "Sam"]}`. Title falls back to the folder
  name; source to "Styrman". `reviewers` (optional, at most 100 distinct names of 1–40 characters) lists
  who should label the deck through a [link](#share-a-deck-by-link).

```
styr deck <folder> --labels right=real,left=false,up=skip [--json]
  → prints the deck id (with --json: {"id": "…"})
styr deck status <id> [--json]
  → {"id","title","source","folder","answered","total","state"}   state: open | done | cancelled
    plus, when there are any: "reviewers", "annotators": [{"by","answered","total","done"}],
    and (with reviewers) "pending": the reviewers who haven't labelled every card
styr deck list [--json]
styr deck cancel <id>
```

`--labels` needs `right` and `left`; `up` is optional. Without `--labels`: `right=yes,left=no,up=skip`. A deck is `done` when every item has a
label other than `unset` (skips count as answered).

## Answers

Appended to `<folder>/answers.jsonl` as you swipe, one line each:

```json
{"id": "s-0001", "label": "real", "at": "2026-12-07T14:31:05.123Z", "by": "Christoffer's iPhone"}
{"id": "s-0001", "label": "unset", "at": "…", "by": "…"}
```

Undo writes `unset`; the last line per id wins. `by` is the person's name in team mode, else the
device's name. The file is the source of truth: the daemon recounts it.

## HTTP for the app (device token)

- `GET /v1/decks` → `{"decks": [DeckSummary]}` (open ones first, then the latest 20 others)
- `GET /v1/decks/{id}` → `DeckDetail`
- `GET /v1/decks/{id}/items/{n}/image` (`?context=1` for the context image) → the image bytes
- `POST /v1/decks/{id}/answers` `{"id": "s-0001", "label": "real"}` (`label` is one of the deck's
  labels or `"unset"`) → `{"answered": 13, "total": 40, "state": "open"}`
- `POST /v1/decks/{id}/cancel` → `DeckSummary`
- `POST /v1/decks/{id}/share` `{"expires_days": 7}` (1–30, optional) → `{"url", "expires_ms", "funnel": "on"|"off"|"unknown"}` (owner only)
- `POST /v1/decks/{id}/unshare` → `{"revoked": true}` (owner only)
- `POST /v1/decks/share/funnel` → `{"funnel": "on"}`, or 409 `{"error", "url"?}` when Tailscale needs the admin to allow Funnel (owner only)

```json
{
  "id": "01M9…", "title": "Batch 12", "source": "Pictor", "folder": "/Users/me/HagaViewer/phone_review/b12",
  "state": "open", "answered": 12, "total": 40, "created_ms": 1765117000000,
  "labels": {"right": "real", "left": "false", "up": "skip"}
}
```

`DeckDetail` = `DeckSummary` plus
`"items": [{"n": 0, "id": "s-0001", "caption": "At488 · Biochain D", "has_context": true, "label": null}, …]`
(`label` is the current answer, so a deck can be continued where it was left).
Deck lists use the daemon's cached answers and refresh them in the background;
external edits can take a few seconds to appear. If a folder read times out or
is denied, the summary/detail includes an optional `notice` explaining that
styrd may need macOS Removable Volumes or Full Disk Access. The last readable
answers stay cached for this daemon run; after a restart, an unreadable folder's
answer count is unknown until the first successful refresh. Styrd primes all deck
folders at start and a list waits at most about 1 s in total for first reads. A folder
still unknown then keeps its numeric count at 0 for old apps but carries a `notice`
("Counting answers…", or the privacy notice if the read failed), and its state is never
derived from the unknown count.

A new deck sends a push with only `"<source> · <total> to review"`: no title, folder, names or
images. Category `DECK`, with `request` = the deck id in the payload; tapping opens the deck.

## Privacy

For paired phones, images travel from the Mac over Tailscale or the local-network TLS
fallback. The phone keeps them in memory only (no disk cache, never the photo library) and drops
them when the deck closes. Daemon logs name decks by id and counts, except a one-time warning naming
an unreadable folder. Deck images are never
result packages.

## Share a deck by link

From the app: open the deck and tap the share button, or long-press its card and
choose **Share link…** (**Stop sharing** revokes its links). Only the machine's owner
can (any paired phone in personal mode, an owner in team mode). Until the sharing
device below is set up, links work on the Mac only; the app then says so and
points to the setup step.

From the machine owner's shell, or a terminal opened from the app, use the ID of a
deck that isn't cancelled. Agent sessions are refused, also when an agent runs
inside such a terminal.

```sh
styr deck share <id> [--expires 7d] [--base-url URL] [--json]
styr deck shares [--json]
styr deck unshare <id>
styr deck share-node
```

### Links from outside: the sharing device

Links from outside go through a separate Tailscale device, `styrman-share`, with
Funnel on. Funnel is never turned on for the Mac's own Tailscale device: that
makes the Mac's name resolve to Tailscale's public servers, and phones that look
it up outside the tailnet can no longer reach the daemon.

Set it up once with `styr deck share-node` (needs the open-source daemon:
`brew install tailscale`). It makes `share-node/` in the data dir; the daemon then
keeps a `tailscaled` with userspace networking running for it (no extra network
interface on the Mac). The command logs the device in to the tailnet (open the
link it prints) and turns Funnel on for port 8443, forwarding to the deck share
listener on `127.0.0.1` (`STYR_SHARE_PORT` changes its port). The first time,
the tailnet admin may have to allow Funnel for the device; the command prints
that page. Limit the Funnel permission in the tailnet policy to `styrman-share`.

Links then use `https://styrman-share.<tailnet>.ts.net:8443`, or `--base-url` if
given. Keep the Mac awake while people label. To stop all outside access, delete
`share-node/` and restart the daemon, or
remove the device in the Tailscale admin console.

Anyone with the link can open the deck in a browser, type their name and
label it by swiping, tapping the buttons or using the arrow keys (Z undoes, C
shows the context image). Their answers land in `answers.jsonl` as
`"by": "<name> (link)"`.

With `reviewers` in `deck.json`, the page shows those names to pick from, plus a
text box for anyone else to add their own name (matching a listed name ignores
case; answers use the listed spelling). Extra people label like the others and
show in the progress, but only the listed reviewers keep the deck open: with a
reviewer list, a deck is done only once every listed reviewer has labelled every
card, and its answered count is the listed reviewers' average (rounded down).

To label such a deck in the app yourself, set your name once with
`styr config my-name <name>` (owner only; `off` clears it). On decks that list that
name (or, in team mode, your person's name), your app answers are saved as
`"<name> (link)"`, the same as through the link, so they count as that reviewer, and
the app shows only your own labels on those decks. `styr deck status <id>` then lists each annotator's progress
(`by`, answered, total, done: every card has their own label, skips included) and
`pending`, the reviewers not done yet, so a tool can wait for everyone.

Several people can use the same link, and each labels every card on their own:
the page shows only that name's answers and progress, and typing the same name
again picks up where it left off. Names aren't verified. Tools reading
`answers.jsonl` should group by `by` and take each person's last line per id. The
deck's own count (`styr deck status`, the phone) still takes the last line per
id from anyone, so it can reach `done` while annotators are still labelling.

A link expires after seven days by default. Set a shorter or longer lifetime in
hours or days (up to 30 days). A link keeps working once the deck counts as done.
Cancelling the deck makes its links unavailable, and `styr deck unshare <id>`
revokes all its links. `styr deck shares` lists link metadata. The token is
shown only when the link is created and the daemon stores only its hash.

## Tasks for people

A deck is a swipe task. Other task shapes use the same folder-backed contract, record
directory and answer log. Phase 1 is the CLI, daemon, and API; the generic phone
screens are phase 2. Existing decks and the existing deck screen/API are unchanged.
The existing agent-pipeline commands `styr task add|list|done|fail` also remain unchanged.

### Post and wait

```sh
styr task <folder> --type pick|compare|form|approve|swipe \
    [--to <person> | --team <workspace>] [--due <time>] \
    [--notify <session>] [--replaces <id>] [--json]
styr task wait <id> [--timeout <seconds>] [--json]
styr task cancel <id>
styr task return <id> --reason <text>
```

Posting prints the task id, or `{"id":"…"}` with `--json`. The folder contains
`items.json` and optional `task.json` (`{"title":"Batch 12","source":"Pictor"}`,
falling back to `deck.json`, then the folder name and "Styrman"). Keep each task's
folder and files stable while it is open; use a new folder for a new batch.
There are 1–500 items per task, and `items.json` may be at most 16 MB. Each needs a distinct nonempty string `id`
and can have a `prompt`. Paths are relative to the folder, must resolve inside
it, and images are PNG/JPEG, at most 2 MB each. The type is supplied by the CLI
(an explicit item `type`, if present, must match).

The new task command accepts `--labels` for swipe only; the same directions and
default labels as `styr deck` apply. A personal swipe posted without routing, due time, notification,
item prompts or `task.json` is also a legacy deck and works with the existing swipe screen.
Use `styr deck` to always post a legacy deck.

A due time is RFC 3339 including the timezone (e.g. `2026-12-12T09:00:00+01:00`),
or Unix epoch milliseconds. A task stays open when it becomes overdue. It expires
seven days after the later of creation and its due time. A task without a due
time expires seven days after creation.

Open tasks get a `TASK_DUE` push about one hour before they are due if they were
created more than an hour ahead. They get another when they become overdue.
Each notice is sent at most once across daemon restarts. The claimant receives
it when there is one. Otherwise, it follows the task's posting route and
recipient rules. `TASK` and `TASK_DUE` pushes carry the task ID in `request`.

The wait command polls the daemon and exits when all items are answered, a deck
is cancelled or expires, or its timeout elapses (default 600 seconds). It exits
0 when the task is answered, 3 when it was returned for revision, and 1 when it
was cancelled, expired or timed out. Only the owner's terminal and the posting
session see that a task was returned; to other local callers it is cancelled. Plain output includes a short list of current answers. With `--json`,
the task summary includes `answers_path` and an `answers` array containing the
objects from `answers.jsonl` in log order, including edits and undos.

`--notify <session>` must resolve the posting agent's own shared, prompt-capable
Styrman session. The daemon sends a prompt on completion, cancellation or expiry,
including if the posting tool edits the log itself. It also sends a one-time notice
if the task becomes overdue while open. Completion and overdue prompts include
the answer file path and up to about 4 KB of current answers. The daemon records
completion delivery and permanent failure (the session ended or disappeared).
The file and wait command remain the source of truth.

`styr task cancel <id>` closes an open task (owner or poster only).
`styr task return <id> --reason <text>` (owner's own terminal only) closes an
open compare, form or approve task that an agent session posted, and gives that
session the reason: through its `styr task wait`, as the `--notify` prompt, or,
when it did neither, as a prompt to the posting session. An older `styr task wait`
only says the task was cancelled, so its session gets the prompt too. Returning
releases any claim on the task.
`--replaces <id>` posts the revised version. The original must have been
returned, must have been posted by the same session (or post from the owner's
own terminal), and can have one replacement. Use a new folder without an
`answers.jsonl`. The replacement can be any type but swipe.
Closed tasks cannot be answered again. Closed task records and their
claims/notes are pruned after 30 days, leaving the original folder and
answer file intact.

### Items and answers

Each example is one entry of the folder's `items.json` array, followed by its
corresponding answer body. The phone supplies the item id and value, not the
person or timestamp.

**Pick** (one choice, or several with `multiple:true`):

```json
{"id":"color","prompt":"Which rendering?","multiple":true,"options":[{"id":"blue","text":"Blue","image":"blue.png"},{"id":"red","text":"Red"}]}
```

```json
{"id":"color","answer":["blue","red"]}
```

A pick has 2–100 options with distinct nonempty ids and nonblank text and/or an
image. Use a single option id string when `multiple` is false (the default),
or a nonempty array of distinct option ids when true.

**Compare** (A/B or same):

```json
{"id":"pair","prompt":"Which looks better?","a":{"image":"a.png","text":"A"},"b":{"image":"b.png","text":"B"}}
```

```json
{"id":"pair","answer":"same"}
```

Each side has text and/or an image; the answer is exactly `"a"`, `"b"` or `"same"`.

**Form** (1–50 distinct fields; `required` defaults to false):

```json
{"id":"survey","fields":[{"id":"note","label":"Notes","type":"text"},{"id":"count","label":"Count","type":"number","required":true},{"id":"quality","label":"Quality","type":"choice","options":["good","poor"],"required":true},{"id":"retry","label":"Try again?","type":"yes_no"}]}
```

```json
{"id":"survey","answer":{"count":3,"quality":"good","retry":false}}
```

The value is a JSON object keyed by field id. Text is a string, number a JSON
number, choice an exact string from the options list, yes/no a boolean.
Optional fields can be absent or null. Required fields must be present and
non-null (required text must also be nonblank). Unknown keys are rejected.

**Approve** (review a file or an immutable saved result version):

```json
{"id":"report","prompt":"Sign off report","file":"report.pdf"}
```

Or replace `file` with `"result":{"id":"result-id","version":2}`. Supply exactly
one target; files and result bytes may be at most 32 MB. A file is reviewed in
place; leave it unchanged during review. The result reference pins a specific
version. This is task sign-off in the answer file, not an implicit approval in
the separate result-package history.

```json
{"id":"report","answer":{"decision":"request_changes","comment":"Fix the legend"}}
```

The decision is `approve` or `request_changes`; the latter requires a nonblank
comment. A comment is optional for approve.

**Swipe** uses the original deck item format and labels. Via the new HTTP API,
send `{"id":"s-0001","answer":"yes"}`. The on-disk line is the original
`{"id":"s-0001","label":"yes","at":"…","by":"…"}` (unchanged for existing tools).

For the other types, the daemon appends exactly one line per accepted answer:

```json
{"id":"color","answer":["blue","red"],"at":"2026-12-10T14:31:05.123Z","by":"Pat"}
{"id":"color","answer":null,"at":"2026-12-10T14:32:05.123Z","by":"Pat"}
```

`null` undoes an answer while the task is open (swipe persists `label:"unset"`). The last validly
parsed line per id wins; an invalid value, undo, or unknown item does not
count. Every item with a valid answer counts once; request-changes and skip
count as answers. The daemon never stores a second copy of answers.

### Routing, claims and privacy

In personal mode, the default is your paired devices; named/workspace routing
requires team mode. In team mode, the default is the sole owner (if there are
several, specify `--to` after enabling routing). The owner must opt in from
their shell with `styr config tasks agents-to-people on` (default off).
`--to` requires a common workspace and `--team` requires the poster to be a
member of the selected workspace. A person or workspace is resolved by exact
name or id; ambiguous or missing names are rejected. Viewers may read eligible
tasks but cannot claim, answer, or hand off work. The team queue is for
members of the selected workspace. A named task or a claimed team task appears in that person's queue.
Claiming a shared task removes it from other teammates' queues; handoff records
the new claimant and optionally a note, using the existing Inbox claim store.
A named task can be handed to another team member; a workspace task can only
be handed to an eligible member of that workspace. Unclaim returns the task to
its original route. Claim before handing off (or use an approver/owner with
access). Legacy decks retain their original team visibility and claim kind.
If a claimant loses workspace membership or becomes a viewer, the claim no
longer restricts the original queue; an eligible member can claim the task again.

Run these commands from the owner's shell.

```sh
styr task queue [--json] [--closed N]
styr task claim <id>
styr task unclaim <id>
styr task handoff <id> --to <person name or id> [--note <text>]
```

In team mode these commands act as the sole or first owner, like the CLI morning
brief. The queue also works in personal mode. Claiming, unclaiming, and handing
off require team mode, and an agent session cannot run them. Quote person names and notes that contain spaces.
`--closed N` accepts 0–100 and lists the latest N tasks by close time. With
`--json`, the queue uses the same response shape as `GET /v1/tasks`.

The queue puts open tasks first, ordered by earliest due time (overdue first),
then creation time; tasks without a due time follow dated ones. A route may
hold at most 500 open tasks, with at most 100 open human tasks per poster
across routes. The queue includes up to 20 closed tasks by default.
Older closed tasks can be paged until their retention period ends. The morning brief and digest include tasks for
the authenticated person's queue; the CLI brief shows the sole or first owner's queue.
Task notifications coalesce posts per route for about two minutes, with a
shared collapse id. They contain only a generic "Styrman" title, a count of
visible tasks ("12 tasks") or generic handoff text and an opaque task id
(`TASK` category, `request` = id). Identified senders are excluded unless
the task is routed to themselves.
The morning push contains counts, not task content. Owners get the full
brief; team members and approvers get only counts of their own open tasks.
The daemon serves task assets only to eligible paired devices; `Cache-Control:
no-store` applies to every asset. A saved result must also belong to the
viewer’s workspace (and, for a non-owner viewing a team task, to the routed
workspace). The phone must keep assets in memory only
(the deck privacy rules above apply to all types).

### Additive HTTP and protocol (device token)

- `GET /v1/tasks` → `{"tasks":[TaskSummary]}` (my queue plus eligible unclaimed team tasks, including legacy swipe decks).
  Supply `closed_limit` (0–100, default 20) to page through closed tasks. When either
  pagination parameter is supplied, closed tasks are ordered newest first by close time,
  with the task id breaking ties. For older records without a stored close time, the
  creation time is used. If another closed page is available, the response also includes
  a `next_closed_before` string. Pass that string as the `closed_before` query parameter
  for the next page. All visible open tasks are included first on every page.
- `GET /v1/tasks/{id}` → TaskDetail; an inaccessible task is not found.
- `GET /v1/tasks/{id}/items/{n}/image?slot=0` → image bytes (n and slot are zero-based;
  swipe: image 0, context 1; pick: option index; compare: A 0, B 1).
  For approval, slot 0 returns the file bytes as an attachment.
- `POST /v1/tasks/{id}/answers` → `DeckProgress` (`answered,total,state`).
  Body `{"id":"item-id","answer":…}`. Invalid or unavailable task/answer returns 400.
- `POST /v1/tasks/{id}/claim` (no body) → InboxClaim.
- `POST /v1/tasks/{id}/unclaim` → `{"cleared":true}`.
- `POST /v1/tasks/{id}/handoff` `{"to_person_id":"p-2","note":"optional"}` → InboxClaim.
- `POST /v1/tasks/{id}/return` `{"reason":"Include the baseline"}` → TaskSummary. In
  team mode, only the owner's devices may. Returns 400 for anyone else, if the task is closed
  or can't be returned, or if the reason is empty or longer than 500 characters.
- WebSocket `{"type":"tasks_changed"}` (daemon → phone; optional `ids`, omitted when empty): the
  task queue changed (a task was posted, answered, claimed, released, handed off, cancelled,
  closed or deleted, or it became overdue or expired), so refetch `GET /v1/tasks`. It carries
  no task data and the daemon sends no ids, so a phone learns nothing about a task it may not see. The first change goes out
  at once, a burst is coalesced (at most about 2 per second). Older apps ignore the unknown type.

Claims are team-mode only; the existing claim/permission restrictions apply.
Task claims use `item_kind:"task"`; legacy decks use `deck`. They live in
the task summary rather than the legacy global claims list.

```json
{
  "id":"01M…","title":"Batch 12","source":"Pictor","type":"pick",
  "route":{"kind":"team","id":"workspace-id"},"due_ms":1796976000000,
  "created_ms":1796900000000,"state":"open","answered":1,"total":2,
  "claim":null,"labels":null
}
```

`route` is `{"kind":"me"}`, `{"kind":"person","id":"person-id"}`, or
`{"kind":"team","id":"workspace-id"}`. `due_ms` can be null; `claim` is an
InboxClaim or null; `labels` is DeckLabels for swipe and null otherwise.
Four optional fields are left out when they don't apply. `returnable:true` means this
viewer can return the task now. `returned` (`{"reason","by","at_ms"}`) is set on a
returned task, whose state is `cancelled`; `successor` is the id of its replacement.
`revises` (`{"id","reason"}`) is set on the replacement. The two links appear only to a
viewer who can see both tasks.
State is `open | done | cancelled | expired`. TaskDetail flattens this summary and adds
`items` (the type-specific specs above, each with its `type`) and `answers`
(a map of currently answered ids to their values):

```json
{"items":[{"id":"color","type":"pick","prompt":"Which?","multiple":false,"options":[{"id":"a","text":"A","image":null},{"id":"b","text":null,"image":"b.png"}]}],"answers":{"color":"b"}}
```

The item index is its position in this array; the phone fetches each asset by
index and slot, never by a caller-supplied path. Optional fields may be null or
absent. The summary contains no absolute folder path.
`Digest` and `MorningBrief` add an optional `tasks:[TaskSummary]` array of
open tasks; the morning brief keeps legacy decks in `waiting` as before.
Older clients may ignore these additive fields. `DeckSummary`, deck URLs and
swipe answer lines are unchanged. For older deck clients, an expired human
swipe is presented as cancelled; ordinary legacy decks do not expire.

### Post tasks over HTTP

From the machine owner's shell, create a named posting token for each integration.

```sh
styr task token create pictor
styr task token list
styr task token revoke pictor
```

Create prints a JSON object with `token` and `signing_key` once. Save the token
for API requests and the signing key for your callback receiver. List prints
active names. Revoking a name immediately invalidates its token for new API
requests. A replacement token with the same name starts with an empty task
scope. Existing tasks follow their normal lifecycle, but their callbacks stop:
once a token is revoked, no callback (including a pending retry) is sent for
any task it posted.

Send `Authorization: Bearer <token>` with each request to the daemon.

| Method and path | Response |
|---|---|
| `POST /v1/tasks` | `201` with the new TaskSummary |
| `GET /v1/tasks/{id}` | TaskSummary with an `answers` array |
| `DELETE /v1/tasks/{id}` | Cancels an open task and returns TaskSummary with an `answers` array. Repeated requests return the existing closed state. |

The posting token can read and cancel only tasks created with that same token.
An unknown or out-of-scope task returns `404`. Invalid or revoked posting
credentials return `401`. POST and DELETE also return `401` for paired device
credentials.

For retryable posts, send an optional `Idempotency-Key` header with 1–255
visible ASCII bytes. For 24 hours, resending the byte-identical body with the
same key and posting token returns the original `201` response and task ID,
even after a daemon restart or after the task closes. The retries use one open
task slot and create one task. Reusing the key with a different body returns
`409 Conflict`. A different posting token has its own keys.

The JSON body requires `type` (`pick`, `compare`, `form`, `approve` or
`swipe`), `title`, `source` and `items`. Use the item objects from
[Items and answers](#items-and-answers). Optional `files` maps relative paths to
standard base64 strings. Paths can include subdirectories. Metadata filenames
and `answers.jsonl` at the root are reserved. The request body is capped at
32 MB, including base64, with at most 256 files and 512-byte paths. The CLI's
limits apply to items and referenced files, including 1–500 items and at most
2 MB per image. Each token can have at most 50 open tasks; they do not count
against the owner's own `styr task` limit.

The optional fields `to` and `team` are mutually exclusive. `due` accepts
RFC 3339 with a timezone or Unix milliseconds as a number or string. `labels`
uses the same direction string as `--labels` for swipe tasks. The daemon routes
the task as a local owner-shell post, including the agents-to-people opt-in and
workspace membership rules. It writes the folder to
`<STYR_HOME>/posted-tasks/<id>/` and prunes it with the task record after 30 days
in a closed state.

```sh
curl -sS --fail-with-body "$STYR_URL/v1/tasks" \
  -H "Authorization: Bearer $STYR_TASK_TOKEN" \
  -H 'Content-Type: application/json' \
  -d '{
    "type": "pick",
    "title": "Select a rendering",
    "source": "Pictor",
    "items": [{"id":"render","options":[{"id":"a","text":"A"},{"id":"b","text":"B"}]}],
    "callback_url": "https://pictor.example/styrman/task-closed"
  }'
```

Set `STYR_URL` to the daemon's HTTP or HTTPS base URL and
`STYR_TASK_TOKEN` to the token from create. Omit `callback_url` if you
plan to poll.

#### Closure callbacks

The daemon sends an asynchronous JSON POST to the optional HTTP or HTTPS
`callback_url` when the task closes. The body contains `id`, `state` (`done`,
`cancelled` or `expired`), `title`, `answers` and `sent_ms` (when this
attempt was sent, in Unix milliseconds; it is covered by the signature, so
reject old values to stop replays). The latter contains the
`answers.jsonl` objects in log order, including edits and undos, as do the
posting-token GET and DELETE responses.

Verify `X-Styrman-Signature: sha256=<hex>` using HMAC-SHA256. Decode
`signing_key` from hex to bytes, calculate the HMAC over the exact request
body bytes before parsing the JSON, and compare the signatures in constant
time. Use HTTPS for a receiver across an untrusted network.

Return any 2xx status to acknowledge delivery. The daemon attempts delivery
at closure and retries a failure after about one minute and again nine minutes
later. Each request has a 10-second timeout. The daemon records delivery,
remaining retries or final failure across restarts. A crash during an
in-flight request records failure on restart because its outcome is unknown.
Deduplicate by task ID to account for a timeout or a lost response during
normal retries. Redirects are disabled.

### Later phases

Markup/drawing, watched drop folders,
quality controls (gold items, agreement, random order,
provenance), and the training loop with night runs remain follow-up work.

## Team pages: one link for many decks

`styr deck board` makes one link that lists every deck from the sources you name,
grouped, for a whole team to label:

```sh
styr deck board --title "Pictor decks" --theme haga \
  --group "Pictor=Point" --group "Pictor 2=Panorama"
```

- Each `--group "<source>=<label>"` is a section: decks whose `deck.json` `source`
  is exactly `<source>`, oldest first. New decks from those sources appear on
  their own; cancelled or expired decks drop off.
- The page asks who's labelling (the union of the decks' reviewer lists, or a
  typed name) and shows that person's own progress on each deck. Tapping a deck
  opens the usual deck page with that name; "← All decks" goes back.
- Answers are the same as through a deck's own link (`"<Name> (link)"`).
- `--theme haga` uses HagaViewer's look, also on the decks opened from the page.
  Decks whose source starts with "Pictor" always use it.
- Owner only, like `styr deck share`; links last up to 30 days (default 30d).
  `styr deck unshare board` turns team pages off.
- "Stop sharing" a deck (app or `styr deck unshare <id>`) also takes it off team
  pages until it's shared again. Revoking is owner-only, like sharing.
- Team links allow more requests per minute than single-deck links (many people
  use one link at once).
- Names aren't verified: anyone with a link can pick any name, including a listed
  reviewer's. "Done" means every listed name has answered every card, not that
  those people did. Use separate links per person if that matters.

## Links on your own domain

`styr config share-url https://decks.example.com` (owner only) makes new deck and
team links use that address instead of the sharing device's ts.net name; `off`
goes back. Point the address at the share listener (127.0.0.1:4722) yourself,
e.g. with a Cloudflare Tunnel whose ingress only passes `/s/` paths. Existing
links keep working on every address that reaches the listener.

