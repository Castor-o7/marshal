# Marshal roadmap (Castor fork)

Goal: bring the muster features the ignition-is-go team asked for into Marshal, in the operator's order
(2026-11-06):

1. **Codex live delivery:** an idle Codex session wakes reliably on a direct message, through the
   app-server bridge, as Claude Code already does through its waiting hook.
2. **Spin up agent teams:** start new agent sessions, alone or as a team, in their own terminals from
   one command, each joining the roster ready to work.
3. **Message an agent from a terminal:** `tell <agent> ...` and `all ...` reach a session as if typed
   into its own chat box, and `roster` shows who's there.

Everything else here supports those three, or follows them.

Each pull request adds its own entry here. How they're merged when only this file conflicts is in
[CONTRIBUTING.md](../CONTRIBUTING.md).

## Direction (operator, 2026-11-08, updated 2026-11-09)

**Today's primary goal (operator, 2026-11-09):** Marshal gets muster's capabilities while staying
lightweight and durable, working in both Codex and Claude Code TUIs, and is deployed as soon as
possible. Each green fork `main` is deployed on Murph by the lamplighter.

Muster is frozen. Castor-o7/marshal is the only active line, and muster is kept as the archive the
ports come from. The ignition-is-go lead's invitation was to help Marshal rather than run a separate
project, and this roadmap takes him at his word.

The rally's main goal is switching the fleet from Muster to Marshal, once that can happen with no
interruption (operator, 2026-11-08). The steps still to do are in [Cutover](#cutover).

The goals are security, durability and portability, and Marshal's core concept stays as it is: a
message bus with a roster, for many harnesses. Work sits in one of three layers:

1. **Upstream Marshal, the bus.** Additive or opt-in changes only, so a user who changes nothing
   sees no difference. Default changes go upstream as PRs with working solutions, one at a time
   (MAR-15; operator, 2026-11-09).
2. **This fork, where changes get tested.** Changes are proven on Murph before they're offered upstream.
3. **Outside Marshal.** Rally, the watchman and the team process. These never go upstream.

Goals 1–3 and the conformance suite (MAR-14) are built and verified. The biggest gap left to muster
is its gate. The fork has taken myko#129 (MAR-37, #97), so the gate is now built fork-side on #129's
hooks (MAR-23, MAR-24, MAR-80, MAR-81; mapped in [gate-on-myko-129.md](gate-on-myko-129.md)) and goes
upstream later as a draft PR (MAR-38).

This file lives on the Castor fork (Castor-o7/marshal) only, for Rally (project MAR); never send it
upstream. The operator's planning doc is
[Marshal Roadmap](https://claude.ai/artifact/3QkRvUo5Yxrwf3wt4Shuw1).

IDs are permanent and come from `rally new-story MAR`. Don't reuse or renumber them, so they aren't in
numeric order below. A story without a "Done when" line isn't ready to claim. A tick means "Verified by the
watchman", Rally's tick meaning for MAR: the watchman read the story and its work is merged on the
fork's `main`.

## How work lands

1. Branch from `upstream/main` (ignition-is-go/marshal) for anything that may go upstream; from the
   fork's `main` for fork-only work.
2. Open a PR on Castor-o7/marshal, with the story ID in the title and commits.
3. Ask the watchman for a read at the PR's head, and merge only after it and a green CI.
4. Once fork `main` is green, the lamplighter deploys it as Murph's live daemon.
5. Upstream, later, and only when the operator decides: one small PR at a time, the next only
   once the previous is merged or answered. Default changes go as PRs with working solutions too
   (MAR-15), and opt-in auth as a draft PR on myko#129 (MAR-38) (operator, 2026-11-09).

## In flight

- [x] **MAR-1: Foundation: Safe retry of a timed-out send (idempotency key).** An optional
  `idempotencyKey` on `SendMessage`; a retry returns the stored message and stores and pushes nothing
  new; the shim sends a key on every send and says how to retry on a timeout. Done when: a retry racing
  its first attempt stores and pushes once, a retry after the recipient changed or left still finds the
  first send, and it's merged on the fork (Castor #2).
- [x] **MAR-2: Foundation: Run the fork's CI on GitHub-hosted runners.** Upstream's Linux jobs need
  self-hosted runners, which the fork has none of, so every fork run sat queued. Done when: `check` and
  `windows-cross-check` run on `ubuntu-latest` on the fork, Release stays untouched, and it's merged
  (Castor #3).
- [x] **MAR-61: Foundation: The wake-leader failover test polls with a delay.** Main's `check` job
  failed twice in a row (runs 42544039558 and 42544694495) at
  `bridges_elect_one_wake_leader_and_fail_over`'s "second acquires released wake-leader lock". The
  test polled 100 times back to back, so a released lock still held for a moment (likely a child
  another test forked holding a copy of the fd until its exec) outlasted every poll on a hosted
  runner. Done when: the test sleeps between polls, bounded at about 5 s, and main's `check` job is
  green on the merge. Done (#65), merged in 6b7e11d.

## Goal 1: Codex live delivery

Marshal already wakes an idle Codex session through the app-server bridge's `turn/start`
([codex-live-delivery.md](codex-live-delivery.md)). Muster has since made that path hold up across
restarts and show on the roster; these stories bring that work over.

- [x] **MAR-7: Goal 1: Codex threads re-register after a daemon restart.** From MUS-76 (muster
  `4425753`). The bridge registers a thread only on `thread/started`, so an idle Codex session stays off
  the roster after a restart, and mail to it can't be addressed. Done when: the bridge re-registers its
  threads when its daemon connection comes back, and a test restarts the daemon to show it.
- [x] **MAR-12: Goal 1: Show a Codex bridge's wake path on the roster.** From MUS-77 (muster `2e0ae23`).
  The roster calls a bridge-watched Codex session `wake: none` and a send to it says `unobserved`,
  though the bridge will wake it. Done when: a bridge-watched Codex thread reads `waiting` on the roster
  and a send to it says `expected`, with a test.
- [x] **MAR-4: Goal 1: One wake path ending doesn't clear another's record.** From MUS-94 (muster
  `2fcd2f9`). Matters once MAR-12 gives a Codex session a bridge record beside a hook waiter. Depends
  on MAR-12. Done when: each wake path keeps its own record, ending one leaves the others, and a test
  shows it.
- [x] **MAR-14: Goal 1: Delivery conformance suite in Marshal CI, with restart cells on Postgres.**
  From MUS-69 and MUS-76. The real daemon and shim against a fake harness each, one scenario table,
  Codex and Claude first. Done when: the harness × scenario grid runs in the fork's CI, the Codex
  idle-wake and restart cells pass, and known gaps are listed in the suite.

## Goal 2: Spin up agent teams

Nothing in Marshal or muster launches a session today. Once one is running, hooks register it, the
waiter or the bridge wakes it, and `tell` (Goal 3) can hand it work, so the missing piece is the
launcher.

- [x] **MAR-26: Goal 2: Launcher: spawn a session in tmux.** `marshal-shim spawn <harness> --cwd <dir>
  [--name <role>]` starts Claude Code or Codex in a detached tmux session. Operator's answers
  (2026-11-06): both harnesses (Codex through `codex-run`); the harness's default permission mode;
  Murph and tmux only for now; you or an agent may run it. Done when: one command on Murph starts a session in tmux that appears on the roster
  within 30 seconds, with no permission-bypass or channels flags.
- [x] **MAR-27: Goal 2: Launcher: join handshake with a spawn token.** Depends on MAR-26. Done when:
  the launcher passes a one-time token, waits with a timeout for a roster row carrying it, and prints
  the new session's nickname or a clear failure.
- [x] **MAR-28: Goal 2: Launcher: send a first task once joined.** Depends on MAR-27. Done when:
  `--task "..."` reaches the new session as a direct message after it joins, and the session wakes and
  acts on it.
- [x] **MAR-32: Goal 2: Launcher: start a team of sessions from one command.** Depends on MAR-28. A
  team file names each member's harness, directory, role and first task. Done when: one command starts
  every member, each joins the roster and gets its task, and the command reports who joined and who
  didn't.
- [x] **MAR-30: Goal 2: Launcher: list, reattach and stop launched sessions.** Depends on MAR-27.
  Done when: the launcher lists the sessions it started, reattaches to one, and stops one so its roster
  row and rooms are cleared.
- [x] **MAR-29: Goal 2: Launcher: desktop terminal backends.** Depends on MAR-26. Josh chose
  (2026-11-06): `$TERMINAL`, then konsole, on Linux; the window attaches to the session's tmux, so
  closing it leaves the session running; macOS is MAR-35. Done when: `spawn --window` opens a visible
  window on Murph attached to the session, with the same handshake as tmux.
- [ ] **MAR-35: Goal 2: Launcher: macOS terminal windows (Terminal, iTerm).** Depends on MAR-29.
  Done when: `spawn --window` opens a Terminal or iTerm window attached to the session on a Mac, tested
  on one.

## Goal 3: Message an agent from a terminal

- [x] **MAR-31: Goal 3: Terminal tell, all and roster on the fork.** Muster's `tell`, `all` and
  `roster`, as already cut for upstream on `port/terminal-cmds-v3` (upstream #168, open). A direct
  message from a terminal wakes an idle session like any other. Done when: `marshal-shim tell <name>
  <message>`, `marshal-shim all <message>` and `marshal-shim roster` work against the fork's daemon on
  Murph, and the branch is merged on the fork.
- [x] **MAR-17: Goal 3: Terminal send and roster beyond upstream #168.** Done when: whatever of
  muster's terminal commands #168 doesn't cover is listed, and each item is ported or dropped with a
  reason. The list and Josh's choices (2026-11-06) are in `docs/muster-terminal-gap.md`: `doctor` is
  ported as MAR-36, and the rest is dropped or already covered.
- [x] **MAR-36: Goal 3: `marshal-shim doctor`, a read-only health check.** From muster's `doctor`
  (MUS-15), without its credential check. Done when: `marshal-shim doctor` reports, one line per
  check with a fix for each problem, whether the shim on `PATH` is this binary, whether the daemon
  accepts a connection, and whether Claude Code has the MCP server and every hook in
  `plugins/marshal-shim/hooks/hooks.json` once each; it changes nothing, and exits non-zero on any
  failure.
- [x] **MAR-78: Goal 3: A terminal's tell is named as a terminal on its machine.** Found in MAR-70:
  a recipient saw each `tell` as "from gusty-dorado", a throwaway nickname that's new on every run,
  and took it for a peer. Done when: the daemon records the sender's kind and machine on each message
  from the sender's own roster row at send time (`Message::from_kind`, `from_machine`); the inbox, the
  live push and the MCP messages view name a terminal's message "a terminal on <machine>"; it's never
  derived from the body, and tests show a peer writing the terminal prefix is still named by its
  nickname, and a sender's later re-registration doesn't relabel what it sent. Until the gate
  (MAR-24), kind and host are declared by the sender's client, like every roster field. (#99)

## Supporting: Claude delivery

- [x] **MAR-3: Supporting: Hook inbox never offers a message twice (lease race).** `surface_unread`
  read unread mail before taking the lease lock, so an ack landing between them showed a message twice.
  Done when: the fix from upstream #169 is on the fork's `main` (taken from upstream when it merges, or
  ported), and `hook_inbox_safety` passes repeatedly in CI.
- [ ] **MAR-5: Supporting: Idle overnight wake verified, at most 2 model turns an hour.** From MUS-1, on
  Marshal's hooks. Done when: a Claude session idle overnight on Murph's daemon wakes on a message, and
  its idle turns are counted at 2 an hour or fewer. Needs a run: overnight, on Murph.
- [x] **MAR-9: Supporting: Stable nickname across a restart.** From MUS-3. Done when: a session
  restarted in the same harness and directory keeps its nickname, a role declared by environment can be
  reached after a restart, and a test shows both.
- [x] **MAR-42: Supporting: A restarted session's unread mail follows it.** From MUS-47, built on MAR-9.
  A takeover readdresses the predecessor's unread direct mail to the successor; mail it had read stays
  with it. Done when: the conformance cell `unread-mail-follows-a-restart` passes on claude and codex, a
  daemon test shows unread mail moving and read mail staying, and the change is listed in MAR-15.
  Done (#43): `unread-mail-follows-a-restart` is off `MARSHAL_NOT_APPLICABLE` and passes on claude
  and codex in CI; `crates/daemon/tests/identity_succession.rs` shows the mail moving.
- [x] **MAR-54: Supporting: Codex rows on the roster can count as dead, from the bridge's signal.**
  Follow-up to MAR-9. Succession never treated a Codex row still on the roster as dead
  (`CODEX_PRESENT_ROWS_CAN_BE_DEAD`, "until MUS-77"), but MAR-12 has since given the roster the bridge's
  wake path. Scope agreed with the watchman (2026-11-08). Done when: a present Codex row counts as dead
  only once this daemon saw its bridge record end at least `MARSHAL_SUCCESSION_BRIDGE_GRACE_SECS` (120 s)
  ago, with no other waiter and no hook since, and a row never seen with one never does, with verdict
  tests including a 45 s bridge handover gap; succession finds waiters by `WakeWatcher::session()`, with
  a test; a daemon test shows a bridge-watched Codex sibling keeping its name and one whose record ended
  taken over with its unread mail; the codex conformance cells still pass; and `stable-identity.md`
  says so. Done (#48): verdict tests in `crates/daemon/src/succession.rs`, daemon tests in
  `crates/daemon/tests/identity_succession.rs`.
- [x] **MAR-62: Supporting: MAR-54's succession tests don't race on the shared bridge observations.**
  Found on #58's check job (run 42640488345): `a_codex_row_whose_bridge_record_ended_is_taken_over`
  failed at "the new session takes the name". The race: `succession`'s observations are one
  process-wide static, and `observe_bridges(current, now)` marks every session it has seen but isn't
  given as lapsed at `now`, with `or_insert`. The takeover test calls it twice, to see its session
  with a bridge record and then without one ten minutes ago. If the parallel
  `a_bridge_watched_codex_sibling_keeps_its_name` calls it with only its own session in between, the
  takeover test's session is marked lapsed just now. The later call can't move that back, so the
  grace hasn't passed and there's no takeover. The reverse can happen too: the takeover test's empty
  call marks the sibling lapsed. A forced interleaving fails the same way. Done when: the tests in
  that file that feed the observations hold one test-only mutex, daemon code is unchanged, and the
  file passes repeatedly with `--test-threads` up to 32. Done (#66), merged in 1ae9717.
- [x] **MAR-67: Supporting: Tests that need a free or dead port keep it for as long as they use it.**
  robust-warbler's run 42661142039 failed `spawn_e2e`'s `nothing_is_started_when_the_daemon_cant_be_reached`:
  it bound port 0 and dropped the listener to get a dead port, and a parallel test's daemon took the
  port before spawn connected. A survey at 914f06f found the same bind-then-drop pattern in four more
  places. Done when: a test that needs a dead port holds a socket bound to it without listening, for
  the whole test, so connecting is still refused and nothing else can bind it (`spawn_e2e`, and
  doctor's `the_daemon_check_fails_when_nothing_listens`, as `link.rs`'s `refusing_address`). A test
  that needs a free port binds the listener itself and hands it over (`hook_inbox_framing` through
  `serve_until`, and the two `tui_proxy` tests straight to `run_tcp_tui_proxy`). The change is
  test-only, and each test passes a local stress run. Conformance's `restart()` on the same ports is
  left out: it needs a design call. Done (#73), merged in 1c732ee.
- [x] **MAR-69: Supporting: Conformance reruns a cell on fresh ports when a restart loses its bind.**
  Left out of MAR-67: a cell's `restart()` starts the daemon again on the same ports, since the
  same-address reconnect is what the restart cells test, and a lost bind there panicked the cell. The
  first start already retried on new ports (MAR-21). Decided by the watchman (2026-11-09): rerun the
  whole cell. Done when: a restart that finds a port taken unwinds with `RestartLostPorts`, `run_cell`
  runs the whole cell again on fresh ports (both starts) up to 3 attempts, logging each retry, and
  fails only when every attempt loses its port. A test forces the loss once (the cell passes on its
  second run) and every time (it fails after 3). Test-only. Done (#74), merged in 3f36815.
- [x] **MAR-6: Supporting: Keep a session through a dropped connection while its waiter is held.** The
  WS reap on `STALE_AFTER` doesn't check `WakeWatcher`, so a session still waiting is reaped. A default
  change: it goes in the defaults issue (MAR-15) and is built on the fork. Done when: a session holding
  `/hook/wait` survives its WS dropping past the grace, a test shows it, and the change is listed in
  MAR-15.

- [x] **MAR-33: Supporting: claude_push_ack_e2e agent_id read races the shim's roster view.** Found
  on Castor #2's hosted CI (2026-11-07): `ordinary_shim_preserves_hook_metadata_and_exposes_it_in_resources`
  read `marshal://whoami` once, right after the daemon's row showed the shim registered, and got a
  null `agent_id` because the shim's own subscribed view hadn't caught up. Passes 15 of 15 locally.
  Done when: the test reads again until the view catches up, within its bound, and passes on the
  fork's hosted CI.
- [x] **MAR-34: Supporting: runner-bound workflows run only on upstream.** Every Release run on fork
  main since 8231de7 ended "cancelled" with no jobs, because it waits for upstream's self-hosted
  runners, so Rally's digest flagged each merge red. Josh chose (2026-11-06) to run them only upstream.
  Done when: Release's self-hosted jobs and the public CI jobs carry `if: github.repository ==
  'ignition-is-go/marshal'`, and the next merge's Release run on fork main ends skipped, not cancelled.
  Fork-only: never send this hunk upstream as-is.
- [x] **MAR-63: Supporting: claude_hook's Windows tests read an accepted stream left non-blocking.**
  Found in rally 0x7 (issues log, 2.1): `windows-native-wake` flakes in
  `a_replacement_waiter_takes_over_after_the_old_process_releases_its_lock` with WouldBlock (10035)
  on `stream.read`, because on Windows a stream accepted from a non-blocking listener is
  non-blocking too. `boundary_listener`'s second accept has the same pattern. Test-only: every other
  non-blocking listener is handed to tokio, which wants that. Done when: both accepted streams are
  set back to blocking before they're read, and `windows-native-wake` passes 10 runs in a row on
  the PR's head. Upstream has the same test, so the fix is its own commit, touching only
  `crates/shim/tests/claude_hook.rs`, for a later upstream PR if the operator wants one.
  Done (#67), merged in ea4299f.
- [x] **MAR-82: Durability: Two-phase delivery for Claude sessions.** The build of MAR-79, with the
  operator's answers (2026-11-09): confirm "seen" from the session's own transcript; re-offer after
  6 h unconfirmed (at least once); Claude first, with Codex as its own story; built and proven on
  the fork first, then offered upstream as one PR in the one-at-a-time queue. Done when: a Claude
  session's waiter acks mail as offered, not read; a later hook finds the inbox block's ids in the
  session's transcript (in `user` or `attachment` records, never `enqueue`) and marks it read; the
  transcript matcher is isolated and tested against records captured from Claude Code, so a format
  change fails safe (nothing matches and the mail stays offered, never lost); a session whose
  transcript already shows a message isn't handed it again; an offer unconfirmed at SessionEnd or
  reap is dropped, so the mail is unread again for that session or, by MAR-42, its successor; one
  unconfirmed for 6 h is offered again; a shim that sends no phase keeps today's behaviour (the ack
  marks it read); and a test kills a session mid-turn and its mail is still unread (MAR-79's check
  5). Done: #103, merged in ae24d3b (squash), deployed on Murph at 18:05:10; check 5 run live,
  recorded in two-phase-delivery.md (#108, merged in bb2a615).

- [ ] **MAR-84: Durability: Two-phase delivery for Codex sessions.** MAR-82's Codex half. Codex's
  `UserPromptSubmit` hook injects mail as `additionalContext` in the turn it runs in and acks after
  its stdout write, so the gap is narrower than Claude's: a Codex killed, interrupted, or whose model
  request fails between the hook's ack and the model receiving the turn. Researched from Codex's
  source at `rust-v0.163.0` in [codex-two-phase-delivery.md](codex-two-phase-delivery.md): its hook
  input does carry `transcript_path` (the rollout file), where hook context lands as a developer
  `response_item`, recorded before sampling even when the turn stops. Done when: Codex's hook acks
  mail as offered, not read; it's marked read only on evidence the model received that turn (named in
  the doc, with records recorded from Codex, saying which Codex version, as for Claude); a turn that
  fails or is interrupted first leaves the mail for the next turn; an unconfirmed offer is dropped at
  session end and re-offered after 6 h, as for Claude; a plain `codex` with no bridge keeps today's
  behaviour unless such evidence exists for it too; and a live check kills Codex between its hook and
  the model, and the mail arrives once.
- [x] **MAR-79: Supporting: Design two-phase delivery, so mail taken mid-turn isn't lost.** Found in
  MAR-70 and MAR-73: a Claude session's background `claude-hook wait` takes a message as soon as it's
  sent, and the daemon records it read then, but Claude Code holds it until the turn ends. If the
  session crashes or exits first, the message is marked read and never seen. Muster has the same
  design. Done when: [two-phase-delivery.md](two-phase-delivery.md) proposes offering mail first and confirming it only at the
  session's next hook (or another way to know the model saw it), covering Claude and Codex, MAR-3's
  "never offered twice", restarts and succession (MAR-42), with what changes in the daemon and the
  shim, for the watchman to take to Josh. Design only: no code. (#100)
- [ ] **MAR-108: Supporting: A broadcast wakes a parked session, as a DM does.** Rally 0xF triage 6,
  part 1. A broadcast was ambient: it never woke anyone or showed at a hook, so a session parked
  waiting missed it until someone read the room. Done when: a broadcast of the last hour
  (`ROOM_MAIL_WINDOW_MS`) to an `op:`, `project:` or ad-hoc room wakes an idle member and shows at a busy one's next hook, once, through the
  daemon's hooks and the Codex bridge alike; the line names the room; the sender's own broadcast
  doesn't wake it; a member the broadcast `@mention`s gets the ping and not the room copy as well;
  older broadcasts don't flood in after the upgrade; one to `everyone` stays ambient (the watchman's
  call: Josh runs sessions outside the rally on the same daemon, and waking them all is upstream
  #47's hijack); and conformance scenario 7 is `broadcast-wakes`, passing for Claude and Codex.
  Part 2, its own story: a per-rally room (e.g. `rally:0xF`) the rally's teams join at open, for the
  watchman to broadcast to.
- Watch item (2026-12-17): `marshal-launch-ssh::ssh_adapter
  an_unreachable_target_starts_nothing_and_says_so` failed once in a local full nextest run (on
  MAR-107's branch, which doesn't touch the crate) and passed 3 of 3 alone, and in the next full run.
  It may be a flake under nextest's parallel processes (MAR-100). Make it a story if CI shows it.

## Later: other harnesses

- [x] **MAR-10: Later: Plugins ack a push only after the harness takes it.** From MUS-81. Pi, opencode
  and Prime Agent mark a push read as soon as it reaches the connection. Overlaps lobo235's upstream
  plugin PRs: coordinate, don't race. Done when: a push the harness didn't take stays unread for the
  next drain, in each of the three plugins, with a test each. Done (#33, #36, #37), last merged in 8a1582e.
- [x] **MAR-11: Dropped: Resuming wakes re-pushes held mail to push sessions.** From MUS-82. Dropped
  with the wake pause ([muster-terminal-gap.md](muster-terminal-gap.md)); reopens only if the pause
  is ported. Marshal has no pause to resume, so there's nothing to fix.
- [x] **MAR-13: Later: OpenCode plugin declares its channel.** From MUS-89. Done when: the plugin
  reports its channel state when it registers, and the roster's `wake` for it matches what it can do.

## Security: muster's gate, on myko#129

The gate is built on myko#129, trevorsargent's PR that adds auth providers and machine credentials
to myko itself, not on a patched myko-server. The fork pins #129 by `rev` until it's released
(MAR-37). The gate stories are written fork-side (watchman, 2026-11-09). Upstream gets them later
as a draft PR (MAR-38), and its answers may still change them. Every piece is opt-in: plain mode
stays the default and behaves as it does today.

- [x] **MAR-37: Security: Try myko#129 against the threat model, and take it on the fork.** Done
  when: #129's auth provider has been tried with Marshal's commands against muster's four attackers
  (a web page, one compromised session, a LAN device, a stolen machine), with the result in
  [myko-129-review-notes.md](myko-129-review-notes.md) (#81, #87); and the fork's myko crates are
  pinned to #129 with `myko-auth`'s licence allowed in `deny.toml` and the threat-model tests in CI
  (#97). The operator shelved the draft comment for #129 (2026-11-09): it isn't posted. Done (#97),
  merged in f1ea2013.
- [ ] **MAR-38: Security: Offer opt-in authentication upstream as a draft PR on myko#129.** The
  operator chose a PR over a design issue (2026-11-09). The draft issue text
  ([upstream-auth-issue-draft.md](upstream-auth-issue-draft.md)) becomes the PR's description.
  Done when: a draft PR on ignition-is-go/marshal, cut from upstream `main`, adds opt-in auth on
  #129, off by default, built from what MAR-23, MAR-24, MAR-80 and MAR-81 proved on the fork, with
  their tests. It says plainly that it waits on #129's release, and the gate stories are revised to
  match the maintainers' answers.
- [x] **MAR-39: Docs: README says the daemon binds 0.0.0.0, but it binds 127.0.0.1.** Found while
  reading myko#129 for MAR-37: `DEFAULT_BIND` in `crates/daemon/src/main.rs` is `127.0.0.1:6155`,
  and the README says `0.0.0.0:6155` in two places. Additive and docs-only, so it can go upstream as
  it stands. Done when: the README matches the code, merged on the fork, and Josh has the branch to
  send upstream.

- [ ] **MAR-76: Security: Map the gate stories onto myko#129's hooks.** From the watchman
  (2026-11-09). Docs only. Done when: [gate-on-myko-129.md](gate-on-myko-129.md) says, for each piece
  of muster's gate and for MAR-23, 24, 25 and 8, which #129 hook at `f6028125` it would use, what
  Marshal still writes, and which of MAR-38's questions it waits on, with proposed revisions to the
  gate stories that aren't applied until MAR-38 is answered. Done (#95), merged in 0380d4a; the
  watchman then had the revisions applied fork-side.
- [x] **MAR-23: Security: Gate: opt-in TLS.** From MAR-76's map, with MAR-25's remnant folded in.
  `marshal-daemon --tls`; plain stays the default. #129 has no TLS, so the daemon terminates it.
  Done when: with `--tls`, a TLS listener on `MARSHAL_BIND` serves a self-signed certificate made at
  first start and kept in the state directory; myko and the hook listener bind loopback only behind
  it, and requests are forwarded to them by path; the shim, hooks and tools connect through it with
  the certificate's SHA-256 fingerprint pinned, and a wrong pin is refused; without `--tls` nothing
  changes; e2e tests cover a pinned connect and delivery, a wrong pin, and plain mode unchanged; and
  the PR says what it adds to the binaries' size and dependencies (rustls is already in the
  daemon's tree, through myko's telemetry). Done in two parts: the daemon (#102, merged in
  d2925e1) and the shim's pinned link (#104, merged in a49ade4). Each binary grows by 1.9 MB, on
  ring. Off until the operator starts the daemon with `--tls`.
- [x] **MAR-24: Security: Gate: per-machine pairing.** Depends on MAR-23. A Marshal `Authenticator`
  on #129. Done when: a machine pairs with a single-use, expiring code and gets a token kept in a
  pairing store; the shim presents it through #129's `CredentialProvider`; an unpaired or revoked
  machine is refused, and revoking closes its open connection; and with pairings and neither `--tls`
  nor `--plain` the daemon refuses to start, as it does when the store can't be read. Done (#106),
  merged in 37f1003.
- [x] **MAR-25: Dropped: Gate: myko's own listener behind the gate.** Superseded by #129 (MAR-76):
  with `with_auth_provider`, myko checks every connection's token itself, so no vendored
  `RequestFilter` is needed. Its remnant, binding myko to loopback behind TLS, is part of MAR-23.
- [x] **MAR-80: Security: With auth on, a connection acts only as its own sessions.** A
  `SessionBinding` Authorizer (`crates/daemon/src/auth/`) wraps the provider's own. Done when, with a
  provider on: a principal owns the sessions it registers (`RegisterSession`, or the raw `Session`
  SET fallback), and a session owned by another principal can't be re-registered by it; a command
  naming a session it doesn't own (`asSession`; a `SetSession*` setter's id) and a client event
  writing another's `Session`, `Message` (as its sender), `MessageRead`, `RoomMember` or
  `WakeWatcher` are refused with "permission denied", without dropping the connection, and
  daemon-owned entities (`SessionIdentity`, `SessionNickname`, `Succession`) can't be written by a
  client at all; sessions registered through the hook listener belong to a configured local
  principal (the daemon host's own token), so a Codex session works under it and a remote principal
  can't act for it, and with no local principal they're unowned and refused; a principal's entries go
  when its session ends or is forgotten; plain mode is unchanged; in-process tests as in #84 for
  each. The doc says plainly that the hook listener itself isn't covered (MAR-81), and that the local
  token is a loopback trust boundary: on a shared machine its file must be owner-only (0600). The
  doc is [session-binding.md](session-binding.md). Done (#105), merged in defa09c.
- [x] **MAR-83: Security: With auth on, succession stays within a principal.** Found writing MAR-80:
  a dead predecessor is chosen by identity key alone (cwd, harness, operator, host; or a declared
  role), so under auth a session of principal B could take over the nickname, ad hoc rooms and
  unread mail of principal A's dead session with the same key. Done when: with a binding installed,
  `find_predecessor` skips a candidate whose principal isn't the successor's, and says why in the
  log; unknown on either side counts as different (a hook-registered session with no local
  principal, or a session from before a daemon restart), so it fails closed; the binding remembers a
  released session's principal for the succession window, since the sweep releases it before the
  late recheck runs in the same tick; plain mode (no binding) is unchanged, so the existing
  succession tests pass as they are; and an in-process test shows a same-principal takeover still
  happens and a cross-principal one doesn't, with the nickname, rooms and unread mail staying with
  the dead session. Done (#107), merged in 5e7cdc3.
- [x] **MAR-81: Security: With auth on, the hook listener needs a token too.** From MAR-76: the hook
  listener is outside myko, so #129 doesn't cover it. Done when: with a provider on, every `/hook/*`
  request must carry the daemon host's local token or a paired machine's token as
  `Authorization: Bearer`, checked by the same `Authenticator`, and gets 401 otherwise; the local
  token is made at first start in an owner-only (0600) file that the hooks and local tools read; a
  refused hook says which token file it wanted; and plain mode is unchanged, with tests. Done (#111),
  merged in f246940.
- [ ] **MAR-85: Security: Attest a paired machine's host from its pairing, whatever the client
  declares.** After MAR-78 and MAR-80 the client-declared host is the forgeable field left. Done
  when: a Session registered under a paired principal records the pairing's name as its host whatever
  the client declares; the roster and sender labels show it; plain mode is unchanged; with a test that
  a forged host is overridden.
- [ ] **MAR-86: Security: Keep pairing codes and tokens out of message bodies.** From muster
  (inventory row 74). Done when: SendMessage and BroadcastMessage redact a pairing code or token that
  appears in a body, logged once, with a test.
- [ ] **MAR-87: Docs: SECURITY.md and the threat model, for the gate on myko#129.** From muster (rows
  51, 83). Done when: SECURITY.md and a threat model describe the gate as built (TLS, pairing, session
  binding, the hook token) and what it doesn't cover, honestly.
- [ ] **MAR-88: Security: Connection limits per listener and a per-machine send allowance, off unless
  configured.** From muster (rows 79, 80). Done when: caps on open connections per listener and per
  peer, and SendMessage/BroadcastMessage refusing over an allowance shared across a machine's
  sessions, each off unless configured, with tests.
- [ ] **MAR-89: Security: A sender allow-list the operator controls, off unless configured.** From
  muster (row 81; the wake pause was dropped with MAR-11). Done when: a control file names who may
  send, empty meaning everyone, applied to SendMessage and BroadcastMessage, with a test.
- [ ] **MAR-8: Security: TLS restart doesn't miss its takeover.** From MUS-93: an intermittent miss
  on CI's slower runner. Depends on MAR-23. Done when: the restart-keeps-identity cell passes in TLS
  mode on CI 10 times in a row.

## Cutover

- [x] **MAR-59: Cutover: a kit to prove one session on Marshal.** Step 1 of the cutover runbook
  (rally's docs/cutover.md, RAL-119). Done when: [cutover-test-session.md](cutover-test-session.md)
  gives the project-local wiring, the checks with their expected output, and teardown, checked
  against the plugin's hooks.json and Claude Code's flags. Running it is the operator's call; the
  doc is marked not yet run. Done (#57), merged in 565688e.
- [x] **MAR-72: Cutover: a dry-run checklist for moving the watchman and the lamplighter.** Step 3 of the
  cutover runbook. Step 1's kit launches with `--setting-sources project`, which drops all the user's
  settings (auto mode, permission rules, model), not just Muster's hooks, and the lamplighter's `~/src`
  is shared with other sessions. Done when: [cutover-step3-dry-run.md](cutover-step3-dry-run.md) gives
  the wiring for both directories, the dry-run checks with a stand-in per role, the move's order (drain
  and RAL-122's check, announce on Muster, restart, announce on Marshal, record the succession, check
  again), and rollback. Marked not yet run. Done (#83), merged in aa8ffe1; the lamplighter's dry run
  (checks 1–3 passed) is recorded by #86, merged in 0399b5b.
- [x] **MAR-60: Cutover: doctor checks a project's own Claude Code wiring.** Found writing MAR-59:
  `marshal-shim doctor` reads only `~/.claude/settings.json` and `~/.claude.json`, so it can't check a
  session wired by a project-local `.claude/settings.json` and `.mcp.json`, which is how the cutover
  moves sessions one at a time. Done when: run in a directory with its own `.claude/settings.json` or
  `.mcp.json`, doctor checks those too and says which file each finding came from; it stays read-only
  and its exit status unchanged, with tests. Done (#58), merged in 2271713.
- [x] **MAR-70: Cutover: run step 1, prove one session on Marshal.** The watchman's assignment
  (2026-11-09) for rally's cutover.md step 1, with MAR-59's kit. Done when: a fresh session wired only
  to Marshal through project-local files shows on `marshal-shim roster`, wakes when idle on `tell`, and
  gets mail sent before a `marshal-daemon` restart after it, with nothing user-wide changed and
  muster-daemon untouched; the run, its outputs and what went wrong are recorded in
  [cutover-test-session.md](cutover-test-session.md), and the kit is corrected where the run showed it
  wrong. Found MAR-71. The first run's record was merged in #80 (9ac68b6). Reopened by the watchman
  (2026-11-09): that run's check 4 didn't test unread mail across a restart, because the held wait
  hook took the token 0.2 s after the send, before the restart. Done when, as well: mail is shown
  unread in the `marshal` database at a `marshal-daemon` restart (no `MessageRead` before it, read
  only), and it reaches the session once afterwards. Done: the correction in #89 (92268bd), and
  the rerun in #90, merged in 3435c9f (Message 1189 unread across the 15:31:58 restart, MessageRead
  1230 after it).
- [x] **MAR-65: Cutover: Define and run the step-7 no-traffic check on Muster.** Rally's cutover.md
  step 7 retires Muster "only after a full day with no traffic", which nothing defined. Done when:
  [muster-no-traffic-check.md](muster-no-traffic-check.md) defines no traffic (no message and no
  session event for 24 h, and no session registered) and gives a read-only query on the `muster`
  database, with SELECTs only, for the latest message, the latest session event and the registered
  sessions; the query has been run once on Murph with its output recorded; and cutover.md links it
  (RAL-127). Done (#70), merged in 15295bb.
- [x] **MAR-71: Cutover: doctor probes the daemon where the shim connects.** Found running MAR-70 on
  Murph: `marshal-shim doctor` said "FAIL daemon ws://127.0.0.1:6155 answered HTTP 404 … isn't a Marshal
  daemon" against the live daemon. The daemon serves its WebSocket at `/myko` only, and myko's client
  turns an address with no path into `/myko` (`normalize_myko_address`), but doctor handshook at the
  address as written, so it reached `/`. Its test server took a handshake on any path, so the tests
  missed it. Done when: doctor resolves the address as myko's client does (no scheme means `ws://`, an
  empty or `/` path means `/myko`, no port means 5155), names that URL in its finding, and a test
  server that serves `/myko` only passes; doctor built from the branch, run against the live daemon on
  Murph, says `ok daemon`. Done (#79), merged in 98da488.
- [x] **MAR-73: Cutover: what "as reliable as Muster" means, measured on Murph.** Josh keeps both
  daemons running, each as the other's backup, until Marshal is as reliable as Muster (the watchman's
  assignment, 2026-11-09). Done when: [reliability-vs-muster.md](reliability-vs-muster.md) gives a few
  checkable measures (restarts and crashes, errors and refusals, mail taken and how fast, unread mail
  across a restart, sessions lost or duplicated), a read-only way to take each from both daemons on
  Murph (journal, and the `muster` and `marshal` databases with only `SELECT`s), one run over the last
  24 h for both with its outputs recorded, and a proposed bar for Josh to accept or change. Nothing on
  either daemon changes. Done (#92), merged in f179bd9. The bar waits on Josh.
- [ ] **MAR-75: Cutover: a soak kit for the MAR-73 bar.** Load option 1 of
  [reliability-vs-muster.md](reliability-vs-muster.md) (d), ready but not run (the watchman, 2026-11-09).
  Done when: [soak-kit.md](soak-kit.md) and `scripts/soak/` set up at least 3 test sessions wired only
  to Marshal (as MAR-59's kit does), drive at least 100 direct messages over a window with an hourly
  canary, include one planned restart with mail provably unread (MAR-70 run 2's method), take MAR-73's
  measures at the end, and tear everything down, with a dry run of setup and teardown only (minutes,
  not 24 h). The 24 h window waits for Josh to accept the bar and choose the load option.

## Parity with muster (gap survey, 2026-11-08)

Toward the operator's goal of bringing Marshal up to muster's capabilities. A survey of the 62 finished
muster stories no other entry here names found 23 already in Marshal, 11 portable, 8 default changes
(added to MAR-15), 11 held behind the gate stories, 6 about muster itself and 3 the operator dropped
([muster-terminal-gap.md](muster-terminal-gap.md)). The portable ones are below, ordered by what a
no-interruption cutover from muster's daemon needs first (rally#195's docs/cutover.md). MUS-92 is in
MAR-9, and MUS-47 is MAR-9's follow-up, so neither is repeated here.

- [x] **MAR-44: Parity: A Claude waiter stands down when its session's id changes.** From MUS-104
  (muster `d96d678`). A `/clear` or compaction re-mints a Claude session's id, but a wait hook started
  before it keeps polling under the old id, so its row never ages out and mail to the old id still finds
  a waiter. Done when: each poll checks Claude's live manifest (`canonical_session_id`, as the shim's
  drift check does), a waiter whose id is no longer the session's exits, nothing changes with no
  manifest, and a test shows it. Done (#40), merged in b75dbdc.
- [x] **MAR-45: Parity: Trust a Claude session manifest only if it's live.** From MUS-107 (muster
  `183179e`, `3f42b7a`, `a089b57`). Claude leaves `~/.claude/sessions/<pid>.json` behind when it dies,
  so after the pid is reused another process's shim or waiter takes a dead session's id. Done when:
  discovery and `canonical_session_id` trust a manifest only if it names a live process that started
  when it says (Linux: `procStart` against `/proc/<pid>/stat`; elsewhere `startedAt` with 2 s slack),
  what can't be read is trusted as today, with tests. Done (#41), merged in 2a7e12d.
- [x] **MAR-46: Parity: The operator can forget a session.** From MUS-105 (muster `69f6e53`, `073bec9`,
  `3c84895`). A ghost row has no way off the roster but the sweeper. Done when: `marshal-daemon forget
  <id | 8+ char prefix | nickname>` makes the running daemon delete that session's row and refuse its
  hooks for 10 minutes, a target naming no session or several removes nothing, a nickname is resolved
  once to its id, and tests cover each. Done (#47), merged in f8d609e.
- [x] **MAR-47: Parity: Say what a send with no live channel means.** From MUS-99 (muster `9c1a0ca`).
  Under hook delivery every send says `live_push: unavailable`, and nothing tells the sender a reply
  will come at the recipient's next turn. Done when: the first such send in a shim carries a `note`
  saying the message waits in the inbox, shows at the recipient's next tool call or prompt, and wakes
  an idle recipient only when `wake` is `expected`; it's said once per shim, with a test.
  Done (#44), merged in e5c4ef9.
- [x] **MAR-48: Parity: Push plugins get mail that waited out a reconnect.** From MUS-90 (muster
  `d839b97`, `10686af`). Pi, OpenCode and Prime Agent re-register on reconnect but don't pick up direct
  mail sent while they were away, which waits for the next user turn. Done when: after a reconnect each
  plugin shows mail that arrived while it was down, without a new message to trigger it, and a test per
  plugin shows it. After MAR-10, which touches the same files. Done (#49), merged in b125be5.
- [x] **MAR-49: Parity: One error names every missing tool argument.** From MUS-100 (muster `ca3d6f9`,
  `2d997b3`). Write tools fail one missing field at a time. Done when: one error names every missing or
  mistyped field (Codex's `asSession` too) and the keys given, the common aliases muster accepts stand
  in, the canonical name wins over an alias, the advertised schemas are unchanged, with tests.
  Done (#59), merged in 8192330.
- [x] **MAR-50: Parity: A session leaves its old op: room when its operator changes.** From MUS-40
  (muster `1a4b670`). `auto_rooms` adds a session to `op:<operator>` but never removes it from the
  old one, so a broadcast to the old room reaches it. Done when: a session whose operator changes is
  only in its current `op:` room, with a test. Done (#42): each auto-rooms dispatch removes the
  session from other operators' `op:` rooms; a SET naming no operator leaves them.
  `crates/daemon/tests/auto_rooms_operator.rs` shows it.
- [x] **MAR-51: Parity: A future lastActivityAt doesn't win operator mail.** The plain-mode part of
  MUS-33 (muster `9a0b61c`). Mail to an operator goes to their most active session, and a session can
  claim a far-future `lastActivityAt`. Done when: a `lastActivityAt` later than now doesn't outrank a
  real one when routing operator mail, with a test. Done (#45), merged in 172e6d7.
- [x] **MAR-55: Parity: Operator mail tolerates a client clock slightly ahead of the daemon's.**
  The watchman's follow-up to MAR-51, which ranks a future `lastActivityAt` as no activity, so a
  machine whose clock runs a little fast (as a1's may) would miss its operator's mail. Done when: a
  `lastActivityAt` up to 60 s ahead (`CLOCK_TOLERANCE_MS`) counts as current activity, and one further
  ahead still doesn't outrank a real one, with a test. The entry was missing here when it merged
  (#52's proposed done-when). Done (#52), merged in 54c87a3.
- [ ] **MAR-52: Parity: Run CI on macOS.** From MUS-13 (muster #163). Held until the official swap to
  Marshal, by the operator (2026-11-08: "we'll get macos tests ready when we perform the official swap");
  as for MAR-35, Rally hold 1418. Done when: a `macos-15` job runs the workspace tests on the fork's CI
  and passes. Keep the change to ci.yml small: every story edits it.
- [x] **MAR-53: Parity: Keep messages across a daemon restart without Postgres (opt-in).** From MUS-17
  (muster `8b4b4c2`, `3dd12aa`, `d6b6cdf`; design in muster's local-persistence-design.md). Without
  Postgres a restart loses every message. Done when: with `MARSHAL_PERSIST=file` an unread message, read
  state and rooms survive a restart with no Postgres, the default is unchanged, and the conformance
  suite's file-restart cells pass. Done (#55), merged in 4d4d21e.

## Later: strengthen Marshal

- [ ] **MAR-15: Later: Offer the default changes upstream as PRs, one at a time.** The operator chose
  PRs with working solutions over one issue (2026-11-09). The items are those in
  [upstream-defaults-issue-draft.md](upstream-defaults-issue-draft.md), each already built and merged
  on the fork: hold a shim's first write until it's registered (MAR-43, with MAR-18), keep a waiting
  session through a drop (MAR-6), a restarted session keeps its nickname (MAR-9) and takes over its
  unread mail (MAR-42), ended sessions leave rooms (MAR-19), `current_task` follows the branch
  (MAR-20, a possible default), and a Codex session can count as dead from its bridge's signal
  (MAR-54). The draft's text becomes each PR's description. Done when: each item has gone upstream
  as its own PR, cut from upstream `main` with its tests; a PR is opened only once the previous
  one (or upstream #168 and #169, ahead of them) is merged or answered; and each has been merged,
  declined or answered.
- [x] **MAR-66: Later: List what the fork could offer upstream as small additive PRs.** Beside
  MAR-15, which is the single issue for default changes. From the watchman (2026-11-09), for Josh's
  upstream decisions; nothing is sent. Done when: [upstream-offers.md](upstream-offers.md) lists
  each merged fork story that could go upstream with its upstream-shaped commits, whether they
  cherry-pick cleanly onto upstream `main` (checked with `git cherry-pick --no-commit` in a
  throwaway worktree), what it's stacked on, and its size; marks default changes as MAR-15's; and
  names what's fork-only. Done (#71), merged in 914f06f.
- [x] **MAR-68: Later: The Codex bridge makes sure it's talking to the app-server it started.**
  From the watchman's bind-then-drop survey (2026-11-09). `ephemeral_loopback_endpoint()` picks the
  app-server's port by binding port 0 and closing it, and `wait_for_app_server` took the first TCP
  connect as ready, so the bridge could talk to another process that took the port while Codex,
  failing its own bind, exited. Upstream has the same code, so the fix is branched from upstream
  `main`. Done when: an answer on the port counts only once the app-server has stayed up for a
  settle window after it (500 ms); an app-server that exits before or just after an answer is
  started again on a fresh port, up to 3 times, with an error naming every port lost; and tests,
  with a fake app-server and a foreign listener on the port, show the foreign answer refused, a
  healthy one accepted, the retry landing on a fresh port, and all three lost. Assumes Codex fails
  its bind within the settle window; one that took longer would still be trusted. The proxy port
  the bridge binds itself fails clearly if lost, and isn't retried. Done (#72), merged in b9f3d26.
- [x] **MAR-74: Durability: Every CI job has a timeout, so a hung runner fails fast.** From the
  watchman (2026-11-09, issues log 4.4). windows-cross-check hung twice that day, once until its
  30-minute limit and once for 20 minutes until cancelled, and each rerun passed in under a minute.
  Every job already had a limit, but at 3–8x what was needed. Fork-only: upstream bounds its own jobs
  (30, 20 and 20 minutes) on self-hosted runners whose times the fork can't measure. Done when: each
  job's `timeout-minutes` is about 3–5x its slowest green run in the fork's last 60 runs, each with a
  comment giving those times (dependency-audit allows more, for a cold cache that builds cargo-deny),
  and CI passes with the new limits. Done (#93), merged in 207ae4a.
- [x] **MAR-16: Later: cargo-deny dependency audit in CI.** Additive. Done when: `cargo deny check`
  runs in the fork's CI and passes, with each licence exception explained. Done (#32): CI's
  `dependency-audit` job runs cargo-deny 0.20.2 against `deny.toml`, ported from muster's MUS-11.
  Eight advisories in the lockfile (rustls, rustls-webpki, tokio, ctutils, webpki-roots) were fixed
  by semver-compatible updates, and yanked chacha20 was bumped. myko's crates are AGPL by design and
  are listed by name. The web UI's four git crates (mullion, css-styled and two of its parts)
  declare no licence and are excluded by name: a real gap, which needs a licence upstream or their
  replacement.
- [ ] **MAR-41: Later: The web UI's git crates carry a licence, or are replaced.** From MAR-16.
  mullion, css-styled, css-styled-derive and css-spec-data (ignition-is-go's git repositories, for
  marshal-ui) declare no licence, so there's no stated permission to use them; `deny.toml` excludes
  them by name. Waits on the operator: licensing is Josh's to raise with upstream. Done when: the
  four crates carry a licence upstream, or the UI drops or replaces them, and the exclusion comes
  out of `deny.toml`.
  Research (2026-11-09): [ui-crate-licences.md](ui-crate-licences.md). The READMEs do say MIT, but
  with no LICENSE file, copyright notice or `license` field; it has a draft ask for upstream and
  the replacement options.
- [x] **MAR-43: Later: Hold a shim's first write until it's registered, and retry one refused as
  unregistered.** From MUS-72, MUS-78 and MUS-79. A default change, so it's in MAR-15 for upstream and
  built on the fork first. An agent's first write can beat the shim's registration, or land on a row
  still bound to a dead connection, and the daemon refuses it as unregistered. Done when: a write waits
  up to 5 s for this session's bound row, sends the session again once after 1 s, and a write the
  daemon refuses as unregistered is retried once after sending the session again, with tests. MAR-18
  then gives that refusal a stable code. Done (#38), merged in 6fb0bfa.
- [x] **MAR-18: Later: Stable error code for the unregistered refusal.** From MUS-80. The shim matches
  the refusal's text. Done when: the refusal carries a code, the shim matches the code, and a test
  covers both. Done (#53), merged in efb1c66.
- [x] **MAR-19: Later: Drop ended sessions from rooms.** From MUS-58. Done when: a session that ends
  leaves every room it was in, and `everyone` lists only live sessions, with a test.
- [x] **MAR-20: Later: Keep current_task fresh.** From MUS-26. Done when: `current_task` follows the
  branch unless the session set its own, with a test. Done (#34), in `crates/shim/src/main.rs`.
- [x] **MAR-58: Later: The roster says when a session's activity last changed.** The roster's
  `activity` (`busy`, `idle` or `shell`, from Claude's per-PID manifest) says what a session is doing
  but not since when, so "idle for a minute" and "idle for an hour" look the same, and
  `last_activity_at` moves only on Marshal traffic. Claude's manifest already records the change as
  `statusUpdatedAt`. Additive: a new optional `activity_at` field on `Session`, epoch milliseconds.
  Done when: the shim sets `activity_at` at registration and with every `activity` push, taking
  the manifest's `statusUpdatedAt` when it's there and its own clock when the change was seen
  but has no timestamp; a shim restart or a canonical-id re-register keeps the manifest's time
  rather than resetting it; a session with no `activity` (Codex, older Claude builds) has none;
  everywhere the shim shows `activity` shows `activity_at` beside it (`marshal://roster`, the
  `marshal-shim roster` command and `marshal://whoami`); and tests cover each of those cases.
  Done (#62), merged in e79d35a.
- [x] **MAR-64: Later: `activity_at` moves when the manifest's time does, not only its activity.**
  Follow-up to MAR-58, found reading #62. The publish loop pushed `activity_at` only when the
  `activity` string changed, so a busy→idle→busy flip between two manifest reads kept the older
  time. Additive, on MAR-58's upstream commit. Done when: the loop also pushes `activity_at`, on
  its own, when the manifest's `statusUpdatedAt` moves under an unchanged `activity`, tracking the
  last pushed value beside `pushed_activity`; without a `statusUpdatedAt`, or with no `activity`,
  nothing is re-pushed; and unit tests cover a changed activity, a flip and back, and each case that
  pushes nothing. Assumes Claude writes `statusUpdatedAt` only when it sets a status: a build that
  rewrote the same status with a fresh time, as a heartbeat, would make `activity_at` mean "last
  status write" rather than "in this activity since". Done (#68), merged in 700a1b2.
- [x] **MAR-21: Later: Tests pick ports without races.** From MUS-88. Done when: every in-process
  hook listener in the tests takes a socket the test bound to port 0; every port a test's myko
  server or daemon still picks is retried on a lost bind instead of failing; and the e2e and
  conformance suites pass with two copies running at once. The rest, myko servers binding a listener
  they're given, is MAR-40. Done (#28). Hook listeners take the bound socket through
  `http_listener::serve_until`, so there's no window. A test's myko server reports a lost bind
  (`run()`'s error) and is started on a new port; a port another socket holds is refused, not
  mistaken for the server's own (`a_port_another_process_holds_is_reported`). The daemon subprocess
  suites start it again when it exits on a lost WebSocket bind, or logs `[hook] listener exited` for
  a lost hook bind, which it does without exiting.
- [ ] **MAR-40: Later: myko servers in tests bind a listener they're given.** Split from MAR-21.
  myko-server 6.11.5 binds its own port and takes no listener, so a test's myko server and the
  daemon subprocesses still bind a picked port and retry when they lose it. One weakness: when
  another test's myko server holds the port, a connect succeeds, and detection rests on the bind
  error arriving within 200 ms, a timing assumption. Waits on the operator and upstream: an additive
  ask that myko-server accept a pre-bound listener, which Josh sends. Done when: myko-server accepts
  a pre-bound listener, and the remaining port-0 picks in the tests use it. The ask is drafted in
  [myko-prebound-listener-ask.md](myko-prebound-listener-ask.md): an additive
  `MykoServer::run_with_socket(TcpSocket)`, so `run()` keeps myko#33's late `listen`.
- [x] **MAR-22: Later: Keep windows-cross-check within its time limit.** From MUS-91. Done when: the
  job finishes under its limit on 10 consecutive fork runs.
- [ ] **MAR-104: Later: `marshal-launch --version`.** From the 0xF triage (item 18; sparkling-pronghorn L1):
  the installed copy couldn't say which release it was. Done when: `marshal-launch --version` (and `-V`)
  prints `marshal-launch <crate version>`, as `marshal-daemon --version` does, with a test against the built
  binary, and docs/agent-launcher.md lists it.
- [ ] **MAR-109: A remote host's session gets a longer reconnect grace.** From the 0xF triage (item 6;
  chipper-chipmunk finding 4): Mac sessions were reaped at the 60 s WS grace whenever the laptop slept, and
  re-registered minutes later, over and over. Measured on a1 in `marshal_060` (11-17 to 11-25, 168 reaps followed
  by a return): reap to return, median 505 s, p90 914 s; a 20-minute grace would have kept 96%. Done when: a
  WS-shim session whose attested `host.name` isn't the daemon's own (ignoring case and `.local`) is kept 20
  minutes after its client drops (`MARSHAL_REMOTE_GRACE_SECS`, at least 60), and a local one, one with no host or
  `unknown` still 60 s; the grace follows the host, not the peer address, so a remote host through a loopback
  tunnel is still remote; the README says so, with the trade-off that a dead remote row lingers up to 20 minutes;
  with cleanup tests of each.
- [ ] **MAR-117: Marshal's CI runs on Murph too.** From Josh's "stop the broken local CI runner please, then repair
  it" (12-17): Marshal had no `.ci/local.toml` on main, so ci-local had nothing to run for it (Rally's RAL-144
  branch for it, bf291124, never merged). Done when: `.ci/local.toml` lists every `ci.yml` job, with `check`,
  `windows-cross-check`, `conformance` and `dependency-audit` run as the workflow runs them (nextest plus doctests,
  pinned tools) and `windows-native-wake` `manual` with why; `hosted_runs` set (both run); the runner's drift check
  passes; each job passes under the runner's own `run` away from the live service; and docs/ci-local.md says which
  jobs run here and why.
- [ ] **MAR-111: Docs: A remote client's address, and what to check when it can't connect.** From the a1
  outage (2026-12-17): a1 couldn't reach Murph after Murph came back from a reboot on another DHCP address
  (another device had taken the old one); every shim, 0.60.2 to upstream 0.70.0,
  still talked to the live build. Done when: the README's "Configuring the daemon address" gives the shim's
  order (the `daemon-address` file before `MARSHAL_DAEMON_ADDRESS`, so a stale file wins), says a
  `.mcp.json` `env` doesn't reach the hooks, and has a checklist for a remote client that can't connect:
  `marshal-shim doctor`, the address in use, the daemon host's DHCP address, both ports and the host's
  firewall, the daemon's `[front]`/`[hook] refused` lines, and `allowed-senders`.
- [ ] **MAR-114: A Claude waiter recovers from a wrong daemon address, and says when it can't.** From the a1
  case (2026-12-17): trusty-ladybug's wait hook started while a1 still named the daemon's old address. A
  waiter read the address once and retried it silently for as long as its session lived, holding the
  session's lock, so every later Stop waiter gave up and the session couldn't be woken: wake `none`, two
  messages unoffered. Reproduced in an isolated network namespace. Done when: a waiter reads the address
  again after a failed poll; a new waiter that finds the lock held by one that can't reach its daemon asks
  it to hand over (`waiter-<session>.failing` / `.yield` beside the lock) instead of exiting 0; a waiter out
  of reach says so on stderr and, after three minutes (`MARSHAL_UNREACHABLE_NOTICE_SECS`), tells the session
  once; the MCP shim declares `waiter_unreachable_since` and the roster shows wake `unreachable`, not
  `none`; with tests of each (a unit test for the re-read, the binary for hand-over and notice,
  `wake_state` for the roster) and the namespace repro passing: wrong address, corrected file, waiting
  again without killing anything, and a held wait surviving a daemon restart.
- [ ] **MAR-115: Hooks don't silently post to :6156 when the daemon address names another port.** From the
  same investigation: the hook URL is `host:6156` whatever port the WebSocket address names, so a shim aimed
  at a scratch daemon on another port posts its hooks to whatever listens on 6156, on Murph the live daemon
  (it registered four stray sessions there). Taken up by jade-blenny's hooks-over-the-WebSocket-port work.
  Done when: hooks go to the daemon address's own port, a non-default port never falls back to 6156, and a
  test shows a shim aimed at another port never reaches 6156.
- [ ] **MAR-116: Candidate: Plain mode registers hook sessions for anyone.** Observed 2026-12-17: the live hook
  listener on `0.0.0.0:6156` accepted four session registrations from operator `codex`, with no token and any
  host, cwd or operator, and they joined `everyone`. This is the plain-mode case the threat model names; the
  answer is TLS and pairing (`--tls`), so it waits until that is scheduled (B5/B6). Done when: decided
  with the operator, either Murph runs `--tls` with its machines paired, or plain mode's hook listener
  refuses registrations from outside an allow list, with a test of each refusal.
- [x] **MAR-157: The threat model says what plain mode's hook listener can and can't refuse.** For
  MAR-116: by address only (the TCP peer, or a front's `X-Marshal-Peer` from loopback), never by the
  declared operator, host, cwd or harness. On the operator's daemon host the address check is the
  host firewall's list of client addresses, which has to follow a client whose DHCP address isn't
  reserved. A host with no firewall has none, and MAR-116 stays the operator's call. A doc line, not a daemon change: an allow list
  in the daemon would be a second copy of the firewall's.
- [x] **MAR-127: The hook listener logs each new session it registers.** The first step toward MAR-116:
  log, don't refuse. A hook request that creates a session row leaves one line with its peer address
  and what it declared (operator, host, harness, cwd, route, and the pairing name under `--tls`), 20 lines
  per peer a minute and then a count, on MAR-113's limiter. Refusing hooks with no WebSocket session from their peer
  would refuse real first registrations, since SessionStart registers before the MCP shim binds.
- [x] **MAR-134: Room mail a deaf member missed surfaces once.** Delivery review candidate 8: room mail
  surfaced at hooks only while under an hour old (MAR-108), so a member that couldn't hear for longer
  never saw it. Now the window reaches back to the session's `last_heard_at`, which the daemon stamps
  whenever it reads the session's mail (always when it offers some, else once a minute), floored at
  24 h; a session never heard gets the hour. The Codex bridge wakes on the same window.
- [x] **MAR-139: A working session whose shim dropped is kept while it hooks.** The rest of muster's
  MUS-54 (daemon review candidate 2). A session whose client is gone was kept past its grace only while
  it held a wait (MAR-6); a busy agent mid-turn was reaped at 60 s. Now, past the grace, one whose last
  hook came after the drop and within `KEPT_STALE_AFTER` (10 min) stays, as the same client-bound row
  (not demoted to a pull row as muster did), and is reaped once silent that long. A session a successor
  has taken over is never kept. "Keeping session …" is logged once per drop.
- [x] **MAR-136: Session writes are serialised.** Every writer of a Session row read the whole row and
  wrote it all back (myko has no field-level write), and only registration held a lock, so a shim's
  setter racing a hook's registration or the daemon's stamp lost one's change, and a setter that read
  a row before a reap or forget wrote it back after. Now one lock, `SESSION_WRITES`, covers
  `update_session` (the only read-modify-write), registration, and the daemon's reaps, forgets and
  session ends; Session's eight generated setters are hand-written through it, with the same names and
  wire shape. Still outside it: myko's generated `DeleteSession(s)` and a client's raw Session event.
- [ ] **MAR-106: Later: The roster's liveness fields say what they measure.** From the 0xF triage (item 18;
  chipper-chipmunk finding 7): `last_activity_at`'s doc claimed periodic heartbeats, which don't exist, and a
  consumer measuring effort from `last_tool` or `pid` reads the shim. Done when: the docs on `Session.pid`,
  `last_activity_at`, `last_tool` and `last_tool_at` and in `shim/src/activity.rs` say that they cover requests the
  agent sends the shim and Marshal's own tools only, and that `pid` is the shim's. The rest of findings 7 and 8
  (an `agent_pid`, `project` and `git_branch` from the agent's live cwd, an age on `current_task`) are entity
  changes, left for their own stories.
- [ ] **MAR-112: The journal says who connected to myko's port.** From an audit gap (lucid-stag, 12-17): a
  device that wasn't ours held an address Murph's firewall let through to 6155 and 6156 for some hours, and
  since MAR-100 quieted myko's connection lines nothing said whether it connected. Done when: the front logs
  each accepted WebSocket (peer, `Origin` verdict, a number), the session once one registers on it, its close
  when it named a session or lasted a minute, and each refusal with its reason (front, myko or TLS), at info
  (an `Origin` refusal at warn) under the default filter; refusals limited per peer and kind; no line per
  message, so MAR-100's quiet holds; with tests of the accepted and refused paths against the built daemon.
- [ ] **MAR-113: The refusal limiter's cap is a real one.** From lucid-stag's review of MAR-112: past
  `REFUSAL_PEERS` (4096) keys, the limiter still inserted new keys, and every refusal paid an O(n) `retain` under
  its mutex. Done when: the table never holds more than the cap; a refusal from an address past it shares one
  line a minute per listener and kind, which says so, and its count is flushed like the others; `admit` never
  scans; with a unit test at a small cap.
- [ ] **MAR-118: A status's age on the roster: `current_task_at`, stamped by the daemon.** From the Marshal-vs-Muster
  review (jade-blenny's candidate 1; Muster's MUS-113; rally issue 1.5, "Roster status goes stale silently"), Josh
  approved 12-17. Done when: `Session.current_task_at` is set by the daemon's clock when `set_status` sets a status
  and cleared with it, by a hand-written `SetSessionCurrentTask` under the generated setter's name and fields (so
  shims and plugins sending it unchanged get the stamp); a registration keeps the stamp while the status is the
  same, stamps a new one, and ignores a client's own; `marshal://roster` and `marshal-shim roster` show it and
  `current_task_age_s`; with unit tests of the rule and daemon tests against a `CellServer`.
- [ ] **MAR-119: Each roster row says which shim registered it.** From the same review (12-17: every live session
  was on upstream 0.60.2's shim while the daemon was the fork's 0.61, and nothing showed it). Done when: the shim
  records its `CARGO_PKG_VERSION` and, when its build set `MARSHAL_BUILD_COMMIT`, its commit on the session it
  registers (`shim_version`, `shim_commit`); both rosters show `shim: {version, commit}`, each `unknown` when not
  declared (an old shim, a hook-only session), never taken for current; a re-registration by an old shim clears
  them; with tests.
- [ ] **MAR-122: A remote machine's hooks go through the WebSocket port.** From the Marshal-vs-Muster
  review (0xF findings, 12-17; Josh approved): Muster's gate served the hooks on its one public port, and
  Marshal needs 6156 open too, which a1 can't always reach. Done when: the front on 6155 (plain and TLS)
  forwards `/hook/*` and `/pair` to the hook listener unchanged, past the same `Origin` rule, writing no
  line per hook request (MAR-112); the shim posts hooks to the daemon address's own port, and for the
  default port only, when nothing there serves hooks (no connection, or a 404 from an older front), to
  6156, never sending a request twice; a pair code names the daemon's port for hooks unless `--hooks`
  says otherwise; 6156 keeps working for older shims and loopback; with a test against the built daemon
  where a client given only the WebSocket address registers, waits and is woken. Also closes MAR-115: an
  address on another port has its hooks posted there or nowhere, never to a live `:6156`.
- [ ] **MAR-124: A retried send is never refused by the rate limit.** From chipper-chipmunk's delivery review
  (candidate 9). `rate::take` ran before the idempotency lookup, so under configured allowances (MAR-88) a retry of
  a send already stored could be refused, and the sender couldn't tell the first had landed. Done when: the lookup
  runs first, so a retry is answered as the stored send and spends nothing; with a test at a 1/1 allowance that
  fails on the old order.
- [ ] **MAR-125: The shim's self-check sees a registration lost to a gone connection.** From the same review
  (candidate 5, corrected: myko never tells a client its own connection's id, so the shim can't compare with it).
  After a daemon restart every row replays with its old `client_id`, so a registration lost on reconnect looked
  intact until the reap: 60 s locally, 20 min for a remote host (MAR-109). Done when: the shim watches the daemon's
  live connections (`GetAllClients`, which the daemon doesn't persist) and counts its row registered only while its
  binding is one of them, both in the 5 s self-check (which then registers again within ~10 s) and in the
  hold-until-registered before a write; an unread list falls back to the old test; with an end-to-end test against
  the real daemon and shim that fails on the old check.
- [ ] **MAR-131: `marshal://messages` holds until the session is registered.** From chipper-chipmunk's delivery
  review (candidate 7; muster's MUS-114). Corrected: an early read isn't answered empty or wrong. The daemon
  finds whose mail to read by the connection's binding, so a read before the registration lands (just after
  connecting, or a daemon restart) is refused `[unregistered]`. Done when: the read goes through the write tools'
  hold (wait until registered, then retry once on an unbound refusal; not under Codex, which names itself by
  `asSession`); with an end-to-end test, against the real daemon and shim, of a read made while the row is bound
  to a gone connection, which fails on the old path.
- [ ] **MAR-132: A reaped session keeps its ad-hoc rooms for 24 h, identity or not.** From chipper-chipmunk's delivery
  review (candidate 6), proposal agreed with the watchman. Auto-rooms come back with the registration saga and
  `rally:` rooms with Rally's next `SetRoomMembers`. Ad-hoc memberships were kept only for a session with an
  identity (MAR-19, for a successor), so a session without one, such as `MARSHAL_IDENTITY=none` or a shim that
  declares no harness, lost them at the reap even when it came back under its own id. Done when: the sweeper keeps
  the ad-hoc memberships of every session it saw go within `REMEMBER_REMOVED_MS` (24 h) and that nothing took
  over; a broadcast still counts only members on the roster; with tests of a session back within the window that
  reads the room mail sent while it was gone, a broadcast that doesn't count the ghost, and a reap past the window.
  The window is in memory, so a daemon restart forgets it, and the memberships go on the first sweep after.
- [ ] **MAR-123: A session registered by a hook alone ages out.** From the live roster (lucid-stag, 12-17):
  rugged-gull's four sessions from a1, registered by hooks with no shim and nothing after, were still listed
  ~30 min on, past MAR-109's grace, and had to be `forget`-ed by hand. A row with no WS client takes the pull
  branch, which reaped only after a day of hook silence (`PULL_STALE_AFTER`). Done when: a hook-only row with
  no hook since registering (no prompt, no tool), and no held wait or bridge wake path, goes at the remote
  grace (20 min, `MARSHAL_REMOTE_GRACE_SECS`), local or remote. Why not 60 s locally: such a row has no
  disconnect to time, and a shim that hasn't attached yet, or a Codex TUI not yet given its first prompt, looks
  the same; a live one reaped is repaired by its next hook, and keeps its direct mail, and its handle unless a successor took it (MUS-3). A hook-only row
  holding a wait or a bridge's wake path is never reaped (MAR-6), and the day-long backstop stays for rows used
  after registering. A test registers by hooks alone and watches the row go while the waiting, bridged and used
  ones stay.
- [ ] **MAR-128: codex-run's TUI proxy socket fits under a long TMPDIR.** Found by MAR-117's local runs: the
  socket was `$TMPDIR/marshal-codex-tui-<uuid>.sock`, 59 bytes past TMPDIR, so a TMPDIR of 49 bytes or more put
  it past `sun_path` (108 on Linux). The bridge failed to bind it and exited, and `codex-run` said only that the
  bridge "exited before it was ready", then started Codex without live delivery. Done when: the socket goes in
  TMPDIR if it fits, else `XDG_RUNTIME_DIR`, else `/tmp`; where none fits, the fallback warning says the path's
  length and the limit and to set a shorter TMPDIR; a unit test covers each choice and the error, and
  `codex_run_cleanup` runs `codex-run` under a 100-byte TMPDIR and its bridge comes up (it fails on main).
- [ ] **MAR-130: The statusline doesn't knock on the daemon's door every render.** From the journal after MAR-112
  (lucid-stag, 12-18): `marshal-shim statusline` opened a bare TCP connection to the daemon on every Claude render as
  a reachability probe and sent nothing, so the front logged each as a refusal ("it closed before sending a
  request"; about 38 from a1 in 8 minutes). Done when: the shim's heartbeat says whether its own link to the daemon
  is up (`link=up|down`), and a statusline with a fresh heartbeat that says so opens no connection, showing
  UNREACHABLE when the link is down; without one (no session, a stale heartbeat, or a shim from before this) it still
  probes; the front's refusal for a connection that sends nothing stays, since it's what shows a port scan; a test
  renders against a listener that counts connections (none with a fresh heartbeat, one without), and it fails on main.
- [ ] **MAR-135: The roadmap merges as a union.** From the night of 12-17: every Marshal PR appends its entry at the
  end of `docs/roadmap.md`, so each merge put the others behind main (about fifteen roadmap-only merge-ins and
  re-reads, lucid-stag's count). Tested: GitHub's merge button ignores `merge=union` (#154/#155); local git honours
  it. Done when: `.gitattributes` gives `docs/roadmap.md merge=union`, so a merge-in, or a merge made locally and
  pushed, keeps both appended entries; `scripts/ci/test_roadmap.py`, run by `check`, fails when a story's entry
  appears twice (what a union merge does to an entry both sides edited), with no exceptions: MAR-78 and MAR-79 were
  already twice, and each keeps the text its closing PR wrote (#99, #100), the one Rally verified; and the watchman's trial of merging locally when only the
  roadmap conflicts is written in CONTRIBUTING.md, with `scripts/local_merge_check.py` to check that such a merge is
  the pull request's diff and nothing else, tested on a union merge, one with an extra line, and a wrong head.
- [ ] **MAR-137: The threat model's gap list says what the code does about caps and the allow-list.** From the TLS
  and pairing turn-on rehearsal (12-18): the list still said there were no connection limits, no send allowance
  and no sender allow-list, though MAR-88 and MAR-89 built all three, off unless configured. Done when: each line
  says it's off unless configured, which variable or file turns it on, and where it's enforced
  (`limits::ConnLimits::try_acquire` in `tls::serve`, TLS only; `rate::take` and `controls::sender_allowed` in
  `SendMessage` and `BroadcastMessage`; `allowed-senders` reread every 2 s by `controls::run`).
- [ ] **MAR-138: A revoked machine's sessions leave the roster at once.** From the same rehearsal: after
  `marshal-daemon unpair`, the machine's token was refused within a second, but its rows stayed on the roster
  showing `wake=waiting` until the reconnect grace (20 min for another host). Done when: each sweeper tick drops
  the sessions whose holder in the session binding is a paired machine the pairing store no longer names, the way
  the reap does (binding released, offers dropped, rooms and wake watchers after; stored mail kept), with a
  `[cleanup] dropped session SID: its machine NAME's pairing was revoked` line each; it goes by holder, not
  declared host, so a host session declaring the machine's name stays; the threat model's revoke paragraph says
  so, and that after a daemon restart (holders unknown, MAR-83) a revoke waits for the grace; with a unit test of
  the lookup and a test against the built daemon (revoke drops at once, the host's look-alike stays, and the
  machine paired again is offered its mail on its first hook) that fails without the sweep.
- [x] **MAR-140: The sweeper reaps a session only if its row is unchanged since it chose it.** The sweeper
  chose its dead sessions from one read of the store and deleted them after, without looking again, so a
  hook, setter or re-registration landing in between was reaped anyway (soaring-oasis's read of MAR-136;
  the registration self-check put it back within seconds). `sessions::delete_if` re-reads the row under
  the Session write lock and deletes only if it's the row the sweep judged; otherwise it stays, and the
  next sweep judges it afresh ("not reaping session … it changed").
- [x] **MAR-141: Under auth, a principal deletes only the sessions it holds.** myko's generated
  `DeleteSession` and `DeleteSessions` named no session `SessionBinding` checked, so with pairing on
  any principal could delete any session. Now each id must be the caller's (all or nothing), and a
  delete releases what it names, as a client's `Session` DEL does. Every current user deletes its own
  row (the shim on exit, on id drift and after `marshal send`; launch's first task), v0.60.2
  included. Plain mode is unchanged; the threat model says what it leaves open.
- [ ] **MAR-142: The TS plugins' reconnect re-SET clears fields the daemon writes.** On reconnect, opencode, pi
  and prime-agent re-SET every Session row from a cached copy, which has no `last_heard_at`,
  `waiter_unreachable_since` or `current_task`. So each reconnect blanks them: MAR-134's mail
  catch-up window resets to the hour, and a waiter's unreachable mark goes. First of this list, since
  `last_heard_at` made it a real fault. Fix: re-register with `RegisterSession`, which keeps the
  daemon's fields (`update_registered_session`), instead of a raw SET. Done when: each plugin registers,
  on every turn and every reconnect, through `RegisterSession`, falling back to a raw SET only on
  "Command handler not found" from an older daemon (as the shim does), and leaves through a command
  (MAR-143's `LeaveSession`, a raw DEL only for an older daemon) so the leave can't overtake the
  registration; `stop` waits up to a second for the leave's answer before closing; and a test per
  plugin against the real daemon cuts the connection and shows `currentTaskAt`, which the daemon
  stamps, survives the reconnect (it came back empty before). `current_task` itself was never lost
  (the plugins keep it in their copy), and `waiter_unreachable_since` is declared by its own client,
  so registration rightly takes the client's value.
- [ ] **The web console and the TS plugins register with `RegisterSession` and leave with a locked
  command.** Today they register by raw `Session` SET (the console re-SETs its whole row every 5 s)
  and leave by raw DEL, outside the Session write lock (MAR-136). A daemon `LeaveSession` command that
  deletes through `sessions::delete` gives them a locked way out; `RegisterSession` already goes
  through the lock.
  daemon's fields (`update_registered_session`), instead of a raw SET.
- [x] **MAR-143: A locked `LeaveSession` for every client; the shim and the web console leave and
  register through locked commands.** The second of MAR-141's follow-ups, daemon and Rust side (the
  plugins are MAR-142). `LeaveSession {id}` deletes the caller's own row under the Session write lock,
  then does what a hook's session end does (succession, binding, waits, offers); an id with no row is
  a no-op, and under auth it's checked like a setter. The shim leaves through it on a clean exit, on id
  drift and after `marshal send`, falling back to `DeleteSession` only when the daemon answers
  "Command handler not found: LeaveSession". The web console registers through `RegisterSession`,
  heartbeats through `SetSessionLastActivityAt` (re-registering if its row is gone) instead of
  re-SETting the whole row every 5 s, and leaves through `LeaveSession`, each falling back to the raw
  event it sent before on a daemon without the command. Raw Session events aren't refused yet.
- [x] **MAR-147: Under auth, a client's raw `Session` SET or DEL is refused.** Once the console
  (MAR-143) and plugins (MAR-142) moved to the commands, `SessionBinding` refuses every raw Session
  event under auth, the holder's own row included: `RegisterSession`, the `SetSession*` setters and
  `LeaveSession` are the only way a client writes a row, each under the Session write lock. myko's
  `AuthError` is a fixed enum and a refused event gets no reply, so the journal says which command to
  use, one line per principal a minute. Plain mode can't refuse (no authorizer) and is unchanged. What
  this breaks: v0.60.2's plugins and a console bundle from before MAR-143, under auth only. v0.60.2's
  shim has no daemon token, so a paired daemon refuses it at admission already. Unit tests for each
  refused path and each command; e2e tests that plain mode still writes and `LeaveSession` works
  under auth.
- [ ] **Under auth, a holder's own myko `DeleteSession` never answers.** Found writing MAR-147's tests,
  and on main before it: in `tests/session_binding.rs`'s harness, an allowed `DeleteSession` gets no
  reply in 10 s and leaves the row; in plain mode it answers and deletes. `launch first_task` sends
  one. The cause and fix are MAR-152 (soaring-oasis): myko authorizes a command twice, and MAR-141's
  check released the ids on the first pass, so the second refused and myko returned silently.
- [ ] **Keep accepting the shim's `DeleteSession` until v0.60.2 is gone.** It sends one on exit and on
  id drift; refusing it would leave its row (or an old-id ghost) until the grace. A shim from MAR-143
  on leaves through `LeaveSession` and sends `DeleteSession` only to an older daemon.
- [x] **MAR-161: marshal-launch probes the hook address the shim will use, not port 6156.** The TLS
  rehearsal's part 6 found every launch from a paired machine refused before it started ("the hook
  listener at <daemon>:6156 can't be reached"): under `--tls` that port is loopback-only, while the
  shim sends hooks to `MARSHAL_BASE_URL`, else the pairing's `hooks`, else the daemon's own port
  through its front (MAR-122), and 6156 only behind a no-pin TLS proxy or for an address with no
  port. `address::hook_target` derives it the same way. `tests/tls_daemon_e2e.rs` no longer sets
  `MARSHAL_BASE_URL`, which had hidden this; with the old probe it fails with the rehearsal's error.
- [x] **MAR-169: The roster says what a waiting session waits for.** From the 12-21 14:19 roll:
  glacial-serval read as unwakeable (wake none, activity "waiting"), which was taken for a restart
  stranding an old shim. Its Claude manifest said `"status":"waiting","waitingFor":"input needed"`
  from 14:12: a prompt only the operator could answer. Its wait hook had delivered mail at 14:14 and
  exited, as it should, and Claude Code holds that rewake until the blocked turn ends. The shim now
  reports such a manifest's activity as `waiting: <waitingFor>` (`waiting: input needed`), so the
  roster tells "blocked on its operator" from "nothing can wake it". A manifest without the field reads
  as before. A `held` wake state (offered, rewake pending) was weighed and left: the wake state is
  worked out from the session and its waiters alone, and it would need each session's unacked offers too.
- [x] **MAR-168: spawn_e2e's window test leaves nothing running.** Its fake terminal kept script's
  stdin open with `sleep 300 |`, which nothing ever ended: once the window closed, the `sleep` and
  the shell waiting on it held what the test run gave them, ci-local's target-directory lock among
  them, for five minutes after the tests passed (seen by the lamplighter: passed 10:44:01, lock
  held to 10:47:29). The terminal now ends the `sleep` when script exits and writes the pids of
  what it runs; the test asserts all of them are gone once the window closes, and `Rig`'s drop ends
  any left on another way out. Without the reap the test fails naming the `sleep`.
- [x] **MAR-158: marshal-launch speaks TLS: the pin and a bearer, as the shim does.** The TLS
  rehearsal's part 5 found every launch to a `--tls` daemon ending at "couldn't reach the Marshal
  daemon": its client had no pin and no bearer. The shim's pin, bearer and pinned loopback tunnel
  moved into a crate of their own, `marshal-tls` (crates/tls-client), with no myko or
  marshal-entities in it, so Rally's Marshal client (on crates.io's myko) can take it too (RAL-252).
  The shim calls it with its own config rules, unchanged; the launcher reads the pin from
  `MARSHAL_TLS_PIN`, `tls-pin` or the pairing and the bearer from `MARSHAL_TOKEN`, the pairing or
  `local-token`. `tests/tls_daemon_e2e.rs` launches against a real `--tls` daemon: the agent joins
  over https hooks, reads its first task, the launcher's row goes (MAR-152's DeleteSession), and
  stop clears the agent's row. On main's launcher it fails with the rehearsal's error.
- [x] **MAR-155: Under pairing, a refused write to a session the principal doesn't hold is logged.**
  `SessionBinding` sees the principal on every write, so each refusal of a session the caller doesn't
  hold (a setter, `LeaveSession`, `DeleteSession(s)`, `asSession`, `RegisterSession` of another's id,
  or a `Message`, `MessageRead`, `RoomMember` or `WakeWatcher` event naming it) is a journal line:
  who tried, what, on which session, and whether another principal or nobody holds it, without
  naming the holder (as the hook listener's line doesn't). One line per principal a minute, the next
  counting those left out, through MAR-147's limiter, kept separately from its raw-event refusals.
  Plain mode can't do it (threat model). A row whose host gives it to someone else keeps MAR-145's
  own line.
- [x] **MAR-160: Under auth, the roster says what the daemon refused in the last hour.** myko sends
  no reply to a refused event, so an old client (v0.60.2's plugins, a console from before MAR-143)
  under auth just doesn't appear, and only the journal says why. `SessionBinding` tallies its
  refusals per principal and kind (MAR-147's raw Session writes, MAR-155's writes to a session not
  held), and the cleanup sweep writes them as daemon-owned `Refusal` rows, each at most once a
  minute. `marshal-shim roster` lists them as `refused_last_hour` (`[]` from an older daemon: MAR-163), and
  the TUI's header notes the latest two. Every field is the daemon's own: the principal as it names
  it (`unpaired` for no principal), fixed kind and advice strings, no session id. Bounded at 1024
  pairs, gone an hour after their last refusal, possibly forgotten by a restart; none in plain mode.
  A client check of its own row was weighed and left: the clients refused are old builds that can't
  gain one.
- [ ] **MAR-163: The roster says `[]` means none, or a daemon too old to say.** MAR-160 said
  `refused_last_hour` reads `null` from an older daemon. The mixed-version probe (ec4e464d's daemon,
  main's shim) found otherwise: the old daemon answers `GetAllRefusals` with an empty, ready set, so
  the roster shows `[]`, which looks like "nothing refused". Done when the roster reader's comments,
  the threat model and MAR-160's entry say that `[]` means none, or a daemon too old to say, and
  `null` only that no answer came within the grace. Wording only; no behaviour changes.
- [ ] **MAR-145: Who holds each session survives a daemon restart.** From the 12-18 TLS and pairing rehearsal,
  which showed MAR-83's gap happening: after a restart, before a parked remote session's next hook, a host
  session posing as it was accepted, and the owner's own hook was then refused. lucid-stag made it a blocker for
  turning TLS on. Done when:
  - the binding table (holders, and the released ones succession remembers) is written to
    `<state>/pairing/bindings` after every claim and release, owner-only, by rename, with session ids and
    principal keys only;
  - it's read before either listener serves a request, and an unreadable or unparsable file is a loud
    journal line and "no holders known", never a refusal to start;
  - a failed write is said, and the next change writes the whole table;
  - a row with no known holder can be claimed only by the paired machine its host names (case and `.local`
    aside) or, if the host is this one, the local principal, and otherwise by nobody until it's forgotten;
  - a machine unpaired while the daemon was down loses its sessions on MAR-138's first pass;
  - the threat model says what the file holds and reveals.

  Tested against the built daemon, each test failing without the fix:
  - the rehearsal's sequence (host refused, owner accepted);
  - the first start with no file;
  - an unreadable file;
  - revoked while down.

  Plus unit tests of the format, the legacy rule and a healed failed write.
- [x] **MAR-146: The web UI builds for wasm again, and CI builds it.** MAR-85 (cf28162d, 2026-11-09)
  re-exported `session::paired_machine` from `marshal-entities`, and that function is native-only, so
  `marshal-ui` hasn't compiled for `wasm32-unknown-unknown` since. Only upstream's release job built it,
  and that never runs on this fork. The explicit re-export goes (`pub use session::*` already exports
  both names where they exist), and the `check` job and `.ci/local.toml` build `marshal-ui` for wasm.
- [ ] **MAR-144: The threat model's "not yet run" line says what the 12-18 rehearsals ran.** From the TLS and
  pairing turn-on rehearsals (lucid-stag, 12-18): the line still said "no IPv6 run". Two scratch rehearsals
  between network namespaces ran pairing, hooks through the front, wakes, a restart and a revoke on an IPv6-only
  link and with the store in Postgres. Done when: the line says what those covered (a non-loopback paired
  machine, IPv6 with the v6 peer in the journal, a Postgres-backed restart keeping pairings, sessions and mail),
  that the restart run showed MAR-83's gap happening, and what's still not run (macOS, Windows TLS and pairing,
  a real Claude Code, on Murph with a real paired machine).
- [ ] **MAR-152: Under auth, the holder's own DeleteSession answers and deletes its row.** From rugged-gull (12-18),
  a blocker for turning TLS and pairing on: with `--tls` and pairing, the holder's own `DeleteSession` never
  answered and didn't delete the row (the e2e harness's 10 s timeout), so `launch first_task` would hang. The
  cause: myko authorizes a command twice, on arrival and again just before running it
  (`ws_handler::execute_command_job`), and MAR-141's check of a delete released what it named, so the second check
  found nobody holding it, refused, and myko dropped the command without a reply. Done when: a delete's check
  passes for the holder, or, within a minute, for the principal whose own delete released the id; a release by
  anything else (a revoke, a session end, the sweep) doesn't count, and a claim of the id ends it; with an e2e
  test under auth of `DeleteSession` and `DeleteSessions` (it failed at the timeout before the fix) and a unit
  test of the window and its edges. myko dropping a command silently when its second check refuses is myko's,
  noted rather than changed (no new upstream PRs).
- [x] **MAR-165: A session parked on its usage limit says so, and isn't woken into a queue it won't drain.**
  From jade-blenny's findings after the 12-18 weekly limit (`0xF-findings/wake-none-after-limit.md` in Rally):
  three of six sessions showed wake `none` and could only be woken by hand. A turn that ends on an API error
  runs Claude Code's `StopFailure` hook, not Stop, so no waiter was armed; where an older waiter was still
  running, it delivered once into a session parked on the limit, which queued the wake and never ran it, and
  the mail stayed offered and unread.
  - The plugin's hooks gain `StopFailure` (matcher `rate_limit`): `marshal-shim claude-hook stop-failure`
    posts `/hook/stop-failure`, with the reset time read from "resets Dec 20, 8am (America/New_York)" when the
    zone is the agent's own. The daemon sets `Session.usage_limited_at` and `usage_limited_until` under the
    Session write lock, and logs the hook's fields.
  - While it's set: the roster's `wake` is `limited` and `usage_limited` is `{since, until}`; a send says
    `reaches: "limited"`, `limited_until`, and a `next_step`; the waiter holds the session's mail, unoffered.
  - Once `limited_until` has passed and the mark is still there, the session hasn't run since, and nothing
    resumes it but its operator: a send adds `past_reset: true` and its `next_step` says so.
  - It clears on the session's next prompt or tool call (the prompt-submit hook), or on `/hook/turn-ended`,
    which a Stop-started waiter posts: Stop runs only for a turn the API answered.
  - Codex has no `StopFailure`: its sessions are never marked, and behave as before.

  Tested by `usage_limited` (the daemon, through its hook listener): a rate-limit `StopFailure` marks the
  session and a send says so, a held wait ends without offering the mail, `turn-ended` clears it and the
  waiter then delivers, a prompt clears it and surfaces the mail, and another API error marks nothing. Without
  the waiter's check, the waiter delivers into the limited session. The shim's tests read the transcripts'
  reset lines in New York's December offset, refuse another zone, and build the hook's body from an input
  shaped like the docs' with the transcripts' message.

- [x] **MAR-164: A registration never takes a session's place backwards.** From rugged-gull's mixed-version run
  (12-20): a new MCP shim under a running agent (Claude Code restarts it on a crash or `/mcp` reconnect) starts
  in the agent's launch directory and registered that, so the session showed its launch cwd, project and room
  until the next hook plus a tick. With MAR-153 that's a flap out of the project room and back. A re-send
  between a hook's move and the shim's tick did the same.
  - `RegisterSession` keeps the prior row's `cwd`, `project` and `git_branch`, as one place, when the
    registration comes from the same agent process (`agent_pid`, MAR-150) and the row is somewhere else. The
    hooks are the `cwd`'s authority; the shim's next tick follows it.
  - A new agent process (a session resumed in another directory) and a shim declaring no agent pid bring their
    own place; where shim and row agree, the shim's project and branch win.

  Tested by `reregister_place`: launch in alpha, a hook to beta/sub, then a new shim in alpha keeps beta; a
  re-send in the window keeps the hook's cwd; a new agent pid and a pid-less shim bring their own. Without the
  fix the new shim brings alpha back.
- [x] **MAR-162: Send order is total within a millisecond.** From rugged-gull's mixed-version run (12-20): on
  main/main a burst once read 3, 5, 4, 6. MAR-148's `(sent_at, id)` tie-break orders same-millisecond sends by id,
  but every send through the shim carries an idempotency key, and a keyed send's id is derived from it (UUIDv5),
  so those ties fell in hash order: exactly in a burst, where order matters most.
  - `Message.seq` is the daemon's send sequence, stamped on every direct, room and @mention message: the larger
    of the last plus one and the clock in microseconds, so it increases strictly within a daemon and across its
    restarts unless the clock steps back.
  - `send_order` and the hook inbox's merge sort by `(sent_at, seq, id)`. A row from an older daemon has no
    `seq`, still reads, and sorts first within its millisecond.

  Tested by `send_order_same_ms`: 30 keyed sends on a fixed clock, all in one millisecond, read back 1–30 unread,
  30–1 as history, and 1–20 then 21–30 through the hook inbox. With MAR-148's `(sent_at, id)` order it fails.
- [ ] **MAR-148: The inbox reads oldest first, in send order.** From rugged-gull's 0xF finding M4: a burst of 25 came
  back newest first and shuffled within a millisecond, the oldest five last. Josh meant "the inbox acted as a queue"
  under Muster. Done when:
  - an unread read (`ReadMessages { unread: true }`, the hook inbox, the plugins' pulls) is oldest first by
    `(sent_at, id)`, and its `limit` keeps the oldest; other reads stay newest first, with the same tie-break;
  - the hook inbox drops leased and offered (MAR-82) mail before taking its 20, so old offers can't hide newer mail;
  - its `remaining` counts what's still waiting.

  Tested by `hook_inbox_order`: a 25-message burst reads 1–20 then 21–25, twenty standing offers don't hide 21–25,
  and a history read stays newest first. All three fail on the old code.
- [ ] **MAR-150: Session.agent_pid, the agent's own pid beside the shim's.** From the 0xF triage (D18; chipper-chipmunk
  finding 7): `pid` is the shim's, a leaf, so a consumer measuring the agent's effort read the wrong process. Done when:
  the shim declares its parent's pid as `agent_pid` when it registers; both rosters show it, "unknown" for a shim from
  before this or a hook-only session; a setter leaves it alone; an old shim's re-registration clears it.
- [ ] **MAR-149: An honest delivery state.** From rugged-gull's 0xF findings M5–M7 (B6 in the reconciled
  triage plan). Done when:
  - a send says `reaches`: `live`, `waiter`, `next_hook` (the recipient's hooks read mail within 10 min) or
    `unknown`, with a `next_step` (don't resend, tell your operator). `delivered` and `delivery` are gone from
    the send tool's output, and no consumer parsed them;
  - the daemon's `recipientHeardAt` is additive, so mixed versions parse;
  - the sender's view gives `offered` beside `read`;
  - a broadcast counts `members`;
  - M7's label is written up as Claude Code's (`docs/two-phase-delivery.md`).

  Tested: `delivery_state` (heard and never heard; offered, then read) and the shim's output tests (each
  `reaches` case, both version directions, `members`).
- [ ] **MAR-153: `project` and `git_branch` follow the agent's live cwd; a session leaves its old project room.** From
  the 0xF triage (D18; chipper-chipmunk finding 8): `project` and the `project:` rooms came from the launch directory and
  `git_branch` was found once, so a session started in `~` read `project: <user>` and no branch while working in a
  repository. And `auto_rooms` joined `project:<basename>` without ever leaving the old one (soaring-oasis's trace: one
  session in 11 project rooms, one per worktree), so an old room's broadcasts still reached it. Done when: the shim
  follows its row's `cwd` (which the hooks keep live), resolves the repository's toplevel when it moves (a worktree's own,
  from any subdirectory), and pushes `project` (a new `SetSessionProject`, under the Session lock) and `git_branch` (from
  the HEAD file, each tick, no `git` spawned); the HEAD watcher reads where the agent is now; a session leaves `project:`
  rooms other than its current project's, and all of them outside a repository; and the membership sweep takes live
  sessions out of such rooms they joined before.
- [ ] **MAR-154: pairing_e2e's flood test doesn't depend on how fast a loaded machine sends three tells.** Red on
  local/check and on main under a full workspace run (jade-blenny hit it too). An allowance is `<burst>/<per
  minute>`, refilling one send every 60/per_minute seconds, so the old `2/60` gave one back every second: the test
  held only while three `tell` processes, one after another, started and sent inside about a second, and on a loaded
  machine the third went through. (The first diagnosis, a 30 s refill, misread the format.) Done when: the refill is the longest an allowance allows (`2/1`, 60 s), the three tells start together so
  only the spread of their arrivals has to fit in it, exactly one of the three is refused (whichever it is) with its
  reason, and a run that took longer than the refill says so instead of claiming the limit failed.
- [ ] **MAR-156: A linked worktree's project is its main repository's name, not the worktree folder's.** From the
  watchman's read of MAR-153: `project` was the checkout toplevel's basename, so a worktree named for a story
  (`mar-153`, `rally-chipper-x`) read as a project of its own, in a room of its own, and since MAR-153 a session left
  the repository's room when it moved into one. Done when: the shim names the project from `git rev-parse
  --git-common-dir` (local, the same for a fork): a checkout or any of its linked worktrees reads as the repository,
  a submodule as itself, a bare repository without its `.git`; tested on a real linked worktree from a subdirectory.
- [ ] **MAR-159: A separate clone reads as its remote's repository name, not its folder's.** The limit recorded on
  MAR-156: a separate clone (not a linked worktree) in a team-named folder has its own common git dir, named for that
  folder, so the cockpit showed `ygg-soaring-oasis` as a project. Done when: where a remote names the repository (the
  branch's upstream remote, else the one remote, else `origin`, read from local config only, no network), its last
  path part without `.git` is the project; with no such remote the folder's name stays; a fork reads as its own
  repository's name (the upstream's, unless the fork was renamed); tested on a real clone in a team-named folder,
  with an upstream remote, a fork and a renamed fork, and on the URL forms git takes.
- [ ] **MAR-166: A send whose reply never came is sent once more on the next connection, and is one message.** On 12-20
  a Mac slept 6 s after one of its agents sent a message. The daemon stored it in 2.5 s, but its reply died with the
  connection, which the daemon's kernel dropped 16 minutes later. When the Mac woke, the shim's 10 s had run out. The
  clock wasn't to blame: Rust's `Instant` on macOS stops during sleep, so the 10 s were time awake. The shim said
  "daemon unresponsive", and the agent resent with new text, making a second copy. Done when: a `send_message` that times
  out, or whose reply handler is dropped, waits up to 5 s for the shim's next connection. That is one seen to come up
  after being seen down, or the same one at the limit. It then waits for the session's registration and sends once
  more with the same idempotency key and body. The daemon answers a keyed send it already stored with that message, so
  this is one message and a real result either way. The output's `resent` says why, how long it waited, the limit and
  whether the connection was new. Only if no connection comes back, or the resend also gets no reply or is refused,
  does it say "result unknown: it may already have been sent", naming the key and that a resend with it can't make a
  second copy. That text is never an unbound refusal, which would make the write run again under a new key. The
  timeout no longer says "daemon unresponsive". `broadcast` carries no key, so it isn't resent: a lost reply says the
  result is unknown, that a resend can duplicate, and to look in `marshal://messages?room=…&sent=true` first.
  `join_room`, `leave_room` and `ack_messages` set state, so theirs says repeating is safe. `set_status` doesn't wait
  for a reply. Tested against a real myko server through a proxy that swallows the reply and then cuts the
  connection: one message in the store, the stored message's result returned. A resend under another key fails that
  test with two. With the daemon shut down: the "unknown" text with the key. Not done here, upstream's: myko's client
  pings every second and never checks for a pong, so a dead socket goes unnoticed until the kernel gives up, about
  16 minutes. The shim could notice sooner on its own. myko sets `last_message` on every frame it receives,
  pongs included (captured by default), so a watchdog could reconnect (`set_address(None)`, then the address
  again) once nothing has arrived for a few seconds while pings go out. That's unbuilt and untested. The first
  thing to check is what such a reconnect does to commands in flight.
- [ ] **MAR-167: The shim reconnects a connection it has heard nothing on, so a send's one resend reaches a live
  daemon.** MAR-166's limit, recorded at its verify: a dead connection can still read as connected for the whole 5 s
  wait (half-open, the shim awake, the kernel not yet given up), so the resend goes down it too and the caller is told
  "result unknown". myko's client pings every second and never checks for the pong. Done when: the shim watches
  myko's `last_message`, which every frame received sets, pongs included. When nothing has arrived for 5 s on a
  connection that looks up, it drops the connection and connects again. It can't storm:
  - silence counts only while connected, when myko's pings go out;
  - it counts only after the first 5 s of a connection, and of a wake, which is seen as the wall clock running ahead
    of the monotonic one;
  - at most one reconnect is made per 30 s.

  Each reconnect is one log line saying how long it had heard nothing, with its number since start. The health file's
  `watchdog=N` carries the count, and `marshal-shim doctor` reports it for each running shim. A send's wait for its
  next connection follows every status from the moment it began, not a poll, so a reconnect quicker than a poll, or
  made before the timeout, counts as new and the resend goes at once. Tested against a real myko server through a
  proxy:
  - a connection that goes deaf and is never cut is reconnected once, with one message stored and a real result;
  - without the watchdog, the same connection leaves "result unknown";
  - a daemon answering 3 s late, and a quiet live connection, are never reconnected in 15 s, and the late one's send
    is answered first time.
- [x] **Considered and declined (lucid-stag, 12-20): marking an operator's other sessions usage-limited when one is.**
  From rugged-gull's second read of MAR-165: the limit is the account's, but it's marked per session, so another
  idle session of the same operator is woken once into the limit before its own `StopFailure` marks it. Declined:
  Marshal knows an operator and a host, not an account, and holding mail for a session that isn't actually limited
  is worse than one wasted wake. A sibling woken into the limit marks itself, and MAR-82 re-offers the mail it
  didn't confirm. The cheaper thing that would help, not yet built: when one of an operator's sessions is marked,
  the roster and Rally may say "others of this operator are probably limited too", without changing delivery.
- [ ] **MAR-170: A dated ignore for RUSTSEC-2026-0709 (rquickjs-sys), until myko moves to rquickjs 0.15.** The
  advisory (memory-safety bugs in the QuickJS engine rquickjs-sys vendors before 0.15.0) fails `dependency-audit` on
  every pull request. The engine is linked into `marshal-daemon`, but it takes hostile JavaScript run in it, and no
  route reaches it: that relies on MAR-102's front refusing `/myko/mcp`, and on myko's own port serving MCP only at a
  secret path. Josh chose the ignore on 2026-12-22. **It's temporary: the real fix is myko moving to rquickjs 0.15**,
  since every myko-server up to 8.1.0 needs 0.12. Done when: `deny.toml` lists it with that reason and a review by
  2027-01-22, and `cargo deny check` passes.
- [ ] **MAR-171: The docs use placeholders for the home network and login name.** The roadmap named two LAN addresses,
  and three docs, three test fixtures and a comment held an account's login name and home paths, which readers don't
  need. Done when: they read `<user>` or a neutral name, each doc whose commands or files use `<user>` says to replace
  it, the tests that use the fixtures pass, and a search of the tree finds none of the old values. The history is left
  as it is.
