# Two-phase delivery: don't mark mail read until the model has it (MAR-79)

**Designed in MAR-79; built for Claude in MAR-82 (see [What MAR-82 built](#what-mar-82-built) at the
end).** Josh's answers (2026-11-09): read the transcript; re-offer after 6 h; Claude first, with Codex
as its own story; upstream-ready, but built and proven on the fork first.

## The gap

A Claude session's mail is marked read when it's *handed to Claude Code*, not when the model has it.
In between, it can be lost.

`claude-hook wait` (the `asyncRewake` hook on SessionStart and Stop) holds a `/hook/wait` long-poll the
whole time the session lives, including while a turn is running. When mail arrives it writes the inbox
block to stderr, posts `/hook/ack` with the message ids, and exits 2 (`codex_hook.rs`, `wait_for_mail`).
The daemon then records a `MessageRead`. Claude Code doesn't show a rewake's output until the running
turn ends, and then starts a new turn with it.

So for a busy session the message is marked read at once, and the model sees it only when the turn
ends, which can be minutes or hours later. MAR-70's first check 4 showed it: a token's `MessageRead`
came 0.2 s after the send, while the session was mid-turn, and the session showed it six minutes later
(cutover-test-session.md (d)).

**Where it's lost.** Anything that ends the session, or drops the held output, between the ack and the
start of the rewake turn: a crash, a kill, `/exit` mid-turn, a terminal closed, Murph rebooting, or
Claude Code discarding a rewake (for example when two land together, or on `/clear` or compaction, which
we haven't characterised). The message is then read in the daemon and was never seen. Nothing retries
it, MAR-42 moves only *unread* mail to a successor, and the sender's `recipient.read` says it was read.

**What's already safe.** The daemon acks only after its own write succeeded and leases surfaced mail for
60 s, so a lost HTTP response re-offers it (`hooks.rs`, `HookOutcome`, `Leases`). The shim acks only
after its own stderr write succeeded. The gap is the step after that, inside Claude Code, which no ack
covers today.

## Proposal: offer, then confirm from the transcript

Split today's ack in two.

1. **Offer.** When the waiter hands mail on, it posts `/hook/ack` with `phase: "offered"`. The daemon
   records a durable `MessageOffer { session_id, message_id, offered_at }`, not a `MessageRead`. An
   offered message isn't surfaced again to that session while its offer stands. (Today's in-memory
   60 s lease still covers the time before the offer arrives.)
2. **Confirm.** Every later hook from that session (PostToolUse, Stop, UserPromptSubmit, SessionEnd)
   gets the session's `transcript_path` from Claude Code in its input. The shim reads the tail of that
   file and looks for the offered messages, which the inbox block names by id
   (`<marshal_inbox ids="…">`, a new attribute). An id that appears in the transcript has reached the
   model's context, so the shim posts `/hook/ack` with `phase: "seen"`, and only then does the daemon
   record the `MessageRead` and drop the offer.

The transcript is the one record of what the model was shown, and it's on the same machine as the
hook, so this checks the fact itself rather than inferring it from hook order. Inferring it is
fragile: the Stop that ends the turn the mail arrived *during* fires before the model has seen it.

**Which records count.** Claude Code writes a held rewake to the transcript *before* the model sees
it, as a `queue-operation` record with `operation: "enqueue"`, and writes it again, as a `user` record
or an `attachment` (`hook_success`, `hook_additional_context`, `queued_command`), when it goes to the
model. A count over one live session's transcript on Murph (2026-11-09, Claude Code 2.1.319) found
inbox blocks in 22 `enqueue` records, 8 `remove` records, 14 `user` records, 26 `attachment` records
and 31 `api-request-blob` records. So the confirm must match only records that went to the model,
never `queue-operation`. An `enqueue` is exactly the held state this design exists to tell apart. This
is Claude Code's internal format and could change, so the shim's matcher needs a test against a real
transcript captured from each Claude Code version we run, and the confirm timeout (below) is the
backstop if the format moves.

**If it's never confirmed.**
- **SessionEnd, or the session reaped** with offers outstanding: the offers are dropped, and the
  messages are unread again. A resumed session gets them on its next hook. A successor gets them by
  MAR-42, which moves unread mail. Nothing new is needed there, as long as an offer doesn't count as
  read.
- **A long-running session that never confirms** (a transcript the shim can't read, or a Claude Code
  change that stops writing the block): after 6 h the offer stands no longer, and the mail is
  **offered again** (Josh's answer; the design first proposed marking it read). That can mean a
  duplicate, but never a loss.

**Duplicates.** Before handing on mail that was offered and never confirmed (after a restart, say),
the shim checks the transcript first. An id that's already there is confirmed, not shown again. So the
same session doesn't see a message twice, which keeps MAR-3's "never offered twice" for the model's
view. A successor in a new transcript can see mail its predecessor saw but never confirmed. That's
at-least-once, which is the right side to err on.

## Codex

Codex's MCP shim registers no session, and its hook injects the inbox as `additionalContext` in the
turn it runs in (`codex_hook.rs`). So the model has it in that turn, and the gap is smaller: only a
hook response lost after the shim's ack. The same split applies, with the confirm sent from Codex's next
hook (its turn has completed). The app-server bridge (`codex_bridge.rs`), which injects through
`turn/start`, can confirm on the turn's completion event. Codex can come second.

## What changes

| Where | Change |
|---|---|
| entities | `MessageOffer` (persisted, so a daemon restart keeps it). `AckMessages` takes a phase. Mail is unread until seen. Reads only for `seen`, or on the confirm timeout |
| daemon `hooks.rs` | `/hook/ack` with `offered` / `seen`. `surface_unread` leaves out mail with a standing offer to that session. The inbox block carries `ids="…"`, escaped like a handle. SessionEnd and the reaper drop that session's offers. A sweeper applies the confirm timeout |
| daemon `cleanup.rs` / succession | Offers drop with the session row. MAR-42 then moves the mail as unread |
| shim `codex_hook.rs` | The waiter acks `offered`. Every hook reads `transcript_path`'s tail (bounded, for example the last 2 MB) for outstanding ids and acks `seen`. Delivery checks the transcript first |
| roster / `read_messages` | A sender's `recipient` gains `offered` beside `read`, so "offered, not yet seen" shows |
| MAR-73 | M3's "taken" splits into offered and seen. Seen-but-late becomes a measure, and confirm timeouts a new M2 line |

## Tests it would need

- A daemon test: mail offered and never confirmed, then SessionEnd. The message is unread again, and
  the successor gets it (MAR-42's cell, with an offer outstanding).
- A shim test with a transcript captured from Claude Code (not a hand-written one): an id in a `user`
  or `attachment` record is acked `seen`; an id only in a `queue-operation` `enqueue` isn't; an id
  not there isn't; and mail already seen isn't delivered again.
- MAR-70's check 4 again, plus a new check 5: send while the session is busy, kill the session before
  the turn ends, start it again, and see the mail arrive once.
- A conformance cell for the confirm timeout.

## Questions for Josh

1. Is reading the transcript acceptable? It's the session's own file, read locally by its own hook,
   and only for the inbox's `ids` attribute, never sent anywhere. It also ties the shim to a Claude
   Code file format that isn't documented. The alternative is hook-order inference, which "Proposal"
   shows is wrong for a busy session.
2. The confirm timeout: 6 h, or another value? Or never time out, and alert instead?
3. Claude first and Codex after, or both together?
4. Fork-only, or written so it can go upstream (Muster has the same gap)?

## What MAR-82 built

For Claude, as above, with these specifics:

- **`MessageOffer`** (entities, persisted with Postgres and the file store): `<message>::<session>`,
  `offered_at`. `AckMessages` takes `phase: "offered"`, which writes offers and no read. No phase, or
  any other phase, is today's read, and it also drops that session's offer for the message. So a
  shim from before MAR-82 behaves as before.
- **Daemon.** `/hook/ack` passes `phase` through. `surface_unread` skips mail with an offer to that
  session younger than 6 h (`MARSHAL_OFFER_SECS` overrides it, for tests). The inbox opening tag
  carries `ids="…"`, naming ids that are plain (hex and `-`, up to 64, as `SendMessage` mints them);
  any other id stays offered until the 6 h re-offer. `/hook/offers` returns a session's standing
  offers as a JSON list. SessionEnd drops the session's offers, and `phase: "withdrawn"` drops the
  named ones, with no read either way. The cleanup sweeper removes offers whose message is gone or
  that are past the 6 h, when they no longer hold anything back, including the one a succession
  leaves on the old session.
- **Shim.** The waiter (`claude-hook wait`, and `watch`) acks `offered` and writes a marker,
  `offered-<session>`, in its config directory. Every Claude hook (`claude-hook prompt-submit`,
  `post-tool-use`, `pre-tool-use`) and each new waiter, at Stop or SessionStart, then confirms. Only
  when the marker is there does it ask `/hook/offers`, look for those ids in the transcript, and ack
  the ones found as seen. The marker goes once nothing is outstanding, and only if it's older than
  that `/hook/offers` request, so an offer a waiter wrote meanwhile isn't left unconfirmed. Before
  handing mail on, the waiter checks the transcript too: mail already seen is acked and not shown
  again.
- **A crash, then the same session again.** A `kill -9` or an OOM sends no SessionEnd, so its offers
  stand. The waiter that SessionStart starts in the new process confirms what the transcript shows
  and **withdraws** the rest, so that mail is offered at once, not in 6 h. A waiter started at Stop
  doesn't withdraw anything, since it's the same process and an unseen offer may still be held.
- **The matcher** (`crates/shim/src/transcript.rs`) reads the last 4 MB of `transcript_path`. It takes
  ids only from the `ids="…"` attribute of a `<marshal_inbox …>` opening tag, split on `,` and matched
  exactly, in a JSON line whose top-level `type` is `user` or `attachment`, never `queue-operation`.
  It skips anything inside a tool call or tool result (`tool_use`, `tool_result`, `toolUseResult`),
  since a session that reads a log or a transcript gets inbox blocks back as tool output, and that
  isn't delivery. Only the daemon can write that tag: it escapes `<` in every body and handle.
  Anything it can't read or parse counts as not seen.

**Deploying and rolling back.** Deploy the daemon and the shim together; either order is safe. An old
shim sends no phase, which is today's read. A new shim with an old daemon gets its phase ignored, which
is also today's read. Rolling the daemon back past MAR-82 on Postgres, as Murph runs, is safe: myko
skips an item type it has no parser for (`No parser for entity type: MessageOffer`, a warning), so
offered mail is just unread to the old daemon and is offered again. That can mean a duplicate, never a
loss. With the file store (`MARSHAL_PERSIST`) an older daemon refuses to start on a kind it doesn't
know, so remove the offers from `store.jsonl` first (`grep -v '"MessageOffer"'` to a new file, then
move it into place, with the daemon stopped).

**Not yet:** Codex (its own story); a sender's `recipient.offered` in `read_messages`; and splitting
MAR-73's M3 into offered and seen.

## Check 5, run live on Murph (2026-11-09)

MAR-79's check 5, after MAR-82 was deployed (marshal-daemon and marshal-shim on ae24d3b, restarted by
the lamplighter at 18:05:10, PID 3506578, with nothing new in the journal). It used a disposable kit
session (`~/src/marshal-check5`, cutover-test-session.md's wiring, its own tmux socket), and read the
`marshal` database read-only.

| Step | What happened |
|---|---|
| Session | sincere-brook (`b633e7f7-28f8-4e91-a06b-47d39ab01d7c`) on Marshal, `wake: waiting`. Its first turn `cat`ed a file holding an inbox block (recorded as the `tool_result` fixture) |
| Busy | A foreground loop of 30 × 10 s |
| Send | 18:07:03.82, `Message` event 1742 (`01a1c290-ad0f-7970-ae9a-049b4cc79d15`); `MessageOffer` event 1746 at 18:07:03.99, **no `MessageRead`**. The session didn't show it: it was held for the end of the turn |
| Kill | 18:07:20.07, `kill -9` of the session's `claude` (PID 3533146), mid-turn. Afterwards: the offer stands, still no `MessageRead`, and no waiter is left |
| Resume | 18:07:52.50, `claude --resume b633e7f7-…` in the same directory. 18:07:52.85: `MessageOffer` DEL (event 1747), with the journal's `client withdrawn 1 message(s)`, then `MessageRead` SET (event 1748), with `client acked 1 message(s)`. The SessionStart waiter withdrew the unseen offer, and the SessionStart hook handed the now-unread mail to the model as hook context |
| Seen once | Asked to quote what it had received since resuming, the session quoted the token exactly, once, with its inbox tag (`ids="01a1c290-…"`), said it came "in the SessionStart hook context", and named the `cat`ed block separately as tool output, not a delivery. The db has exactly one `MessageRead` for it |
| Teardown | `/exit`, its tmux server killed, the directory's three kit files removed |

Before MAR-82, the waiter's ack would have marked the message read at 18:07:03, and the kill would have
lost it.
 The matcher's tests include records
recorded from a disposable test session on Claude Code 2.1.321 and scrubbed to their shapes
(`crates/shim/tests/fixtures/claude-code-2.1.321`). They confirm the design: each delivery's first
record is a `queue-operation` `enqueue`, written while the rewake is held, and the model-bound ones
follow when the next turn starts (`api-request-blob` with `attachment`/`queued_command` for mail sent
while busy, and `api-request-blob` with `user` for mail sent while idle). A test fails if Claude Code
changes those shapes, which is the cue to re-record.


## What a sender is told (MAR-149, 2026-12-18)

From rugged-gull's 0xF findings M5–M7. Two problems: a send said `"delivered": true` for mail nobody had seen,
and the states that were true (`live_push: unavailable`, `wake: unobserved`) read like failures.

- **A send says how the message gets there, not that it got there.**
  - The send tool's JSON has `persisted: true` and a new `reaches` field. `delivered` and `delivery` are gone.
    No consumer parsed them: Rally, the cockpit (YggdrasilSystem), marshal-launch and the three plugins were
    checked on 12-18. `delivered_live` stays for compatibility.
  - The values of `reaches`:
    - `live`: the push landed;
    - `waiter`: an idle recipient's waiter holds `/hook/wait` and starts a turn with it;
    - `next_hook`: the recipient's hooks read its mail within the last 10 minutes
      (`recipient_heard_secs_ago`, from its `last_heard_at`, MAR-134), so it reads this at its next tool call
      or prompt;
    - `unknown`: neither. Its hooks may not be installed, or it may be stuck. The output's `next_step` says
      not to resend and to tell the operator: nothing arrives until someone prompts it (a1's 13 hours, 12-16).
  - The daemon sends `recipientHeardAt` beside the old fields. An older shim ignores it, and a newer shim
    reading an older daemon gets `unknown`. `WakeStatus` gained no variant, because an older shim couldn't
    parse one.
- **Whether it was seen is the sender's view.** `marshal://messages?sent=true` gives each direct message's
  recipient `offered` (handed over by its waiter and not yet confirmed in its transcript) and `read` (seen).
- **A broadcast counts `members`, not deliveries.** The tool's `delivered_count` is now `members`, with a
  `reaches` line. Room mail reaches members as a DM does (MAR-108), except `everyone`, which stays ambient.
  The plugins' broadcast text now says "stored for its N members (not yet seen)" instead of "delivered N/M".
- **"Stop hook blocking error" (M7) is Claude Code's label, not Marshal's.**
  - The waiter is an `asyncRewake` hook: it writes the inbox to stderr and exits 2. That's the only documented
    way for a hook to start a turn in an idle session.
  - Claude Code's hook docs call what the model gets "a system reminder". The words "Stop hook blocking error
    from command …" are the harness's rendering of a Stop-registered hook's exit 2, and no documented field
    changes them. Stop's `additionalContext` is "non-error feedback", but it isn't a wake.
  - So the label stays. The block it wraps starts with `<marshal_inbox …>` and the peer-message notice, which
    say what it is.
