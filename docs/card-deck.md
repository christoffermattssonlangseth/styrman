# Card decks

Swipe through small images on the phone and label each one; the answers land in a file on the
Mac. Generic (any app can start one); first user: Pictor's spot review.

## Starting one (the Mac)

A folder with:

- `items.json`: `[{"id": "s-0001", "image": "0001.png", "context": "0001_ctx.png", "channel": "At488", "sample": "Biochain D"}, …]`.
  `context`, `channel` and `sample` are optional. Images are paths relative to the folder (PNG or JPEG, at most 2 MB each, at most 500 items).
- optional `deck.json`: `{"title": "Batch 12", "source": "Pictor"}`. Title falls back to the folder
  name; source to "Styrman".

```
styr deck <folder> --labels right=real,left=false,up=skip [--json]
  → prints the deck id (with --json: {"id": "…"})
styr deck status <id> [--json]
  → {"id","title","source","folder","answered","total","state"}   state: open | done | cancelled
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

A new deck sends a push with only `"<source> · <total> to review"`: no title, folder, names or
images. Category `DECK`, with `request` = the deck id in the payload; tapping opens the deck.

## Privacy

Images go only from the Mac to the paired phone, over Tailscale or the local-network TLS
fallback. The phone keeps them in memory only (no disk cache, never the photo library) and drops
them when the deck closes. Daemon logs name decks by id and counts only. Deck images are never
result packages.

## Where this goes: work for people

The deck is the first of a small set of human-task shapes. The plan, once the deck has been used
for real:

1. **Task shapes, one contract.** `styr task` with a `type`: `swipe` (today's deck), `pick` (one or
   several of N), `compare` (A/B or "same"), `markup` (tap/draw on the image), `form` (a few
   fields), `approve` (sign off a result package). Tools write items plus a type; Styrman draws the
   screen. `styr deck` stays as `type: swipe`.
2. **Ways in.** CLI, a watched drop folder, HTTP, and an agent tool, so an agent can ask the human
   mid-run ("label these 30 uncertain spots, then I'll retrain").
3. **Routing.** To you, a person, or a workspace's annotators; claim and hand off (idea 4); due
   times; the morning digest.
4. **Quality.** Gold items with known answers mixed in, a share answered by two people
   (agreement), random order and no model hints by default; every answer carries its deck and
   version, for training-data provenance.
5. **The loop with night runs.** The model flags uncertain items, a deck reaches the phone in the
   morning, answers retrain overnight, and the next confirm run checks it got better.
