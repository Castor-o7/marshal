# Catching up with upstream v0.60.2 (MAR-99, 0.61.0)

Castor's main was 431 commits ahead of upstream's `v0.60.2` and 39 behind it (0xF audit, 12-16). Murph
runs `v0.60.2`. So fixes merged here never deployed, and moving Murph to main would have lost upstream's
delegation rule (B4 drill, `docs/muster/0xF-findings/rugged-gull-B4-drill.md` in the Rally repo).

**This is not a merge of `v0.60.2`.** main does not contain upstream's tag, and nothing here claims it does.
We took the commits listed below with `git cherry-pick -x`, so each one names its upstream sha. We skipped
the rest, for the reasons given.

## Why not merge
A full merge of `v0.60.2` conflicts in 6 files. Two of the conflicts are protocol and auth:
- **`Cargo.toml`.** Our pin of `myko` at git rev `59db024` (6.11.6, myko#129, the base of our opt-in auth,
  MAR-37/80) meets upstream's `myko =6.15.1` from crates.io. Upstream also adds `myko-auth` and three git
  dependencies on `ignition-is-go/pulse-multi-user`.
- **`crates/daemon/src/main.rs`.** Our `--tls` layout (`with_bind_addr(myko_bind)`) meets upstream's OAuth
  install (`with_auth_provider` / `try_after_init`).

`ignition-is-go/pulse-multi-user` is a **private** repository, and upstream's daemon and UI depend on it
unconditionally. A Castor build that needs a private ignition-is-go repository can't run on hosted CI
without their token. That dependency is itself a durability risk: if access goes, we can't build. So we keep
our myko pin and our auth (watchman's decision, 12-16).

## Taken (upstream sha → ours)
| Upstream | Ours | What |
|---|---|---|
| `db46230b` (#173) | `d09aa36e` | **Carry operator approval through delegated execution.** This is the inbox preamble "authorized delegation carries the operator's existing approval within its scope…" and the MCP instructions' "Authorization follows the task…". Murph's agents rely on it today. |
| `9825c073` | `7e34022f` | tui: label sessions by assigned nickname |
| `dba1d1e2` | `5e4eba80` | tui: grouping modes in the agents pane |
| `efaf141f` | `4b2ce066` | tui: budget grouped agent rows in display order |
| `70e40f56` | `761da19a` | tui: toggle the live session filter with `f` |
| `182b4b53` | `90cc5b1b` | tui: recognize recent hook activity as session presence |
| `99369aef` | `f9f44120` | tui: scroll overflowing panes with the keyboard |
| `ed8e3df1` | `11867436` | tui: test fixtures for the current session and message fields |

All eight applied without conflicts. One follow-up of our own, `66ea1e3e`, gives the picked TUI fixtures
our extra entity fields: `activity_at`, `harness` and `identity` on Session, and `from_kind` and
`from_machine` on Message. All are `Option`, set to `None`.

## Skipped, and why
| Upstream | Why |
|---|---|
| `aba66b1a`, `849c0c3b`, `665a5c40`, `5d84b94d`, `ba6efda8`, `a61c5d96`, `1e29f802`, `8d1b1d9a` | Upstream's browser and OAuth auth, built on `pulse-auth` and `myko-auth` (private dependency; see above). Our auth is MAR-80 on myko#129. `665a5c40`'s namespaced operator presence: main already has `op:` rooms. |
| `6c2354b4`, `53a79503`, `13400a97`, `15daf674` | UI footer and toast styling on Pulse's shared design system (`pulse-leptos-ui` and the private pulse crates). |
| `15ae0a01`, `bb514872`, `65bf1b31`, `f84fb99c`, `a414b876` | CI and release changes for upstream's self-hosted runners and private cargo auth. Castor's CI runs on hosted runners. |
| `3f755409`, `c9629ce8` | Shim test timing, written against upstream's resource metadata. Main's own version of that test (MAR-33) already waits for the view. |
| `e86d6e7c`, `e6ccb9a6`, `1b3eb976`, `ac15d740`, `8a799251`, `c36dd044` | Upstream release chores (version numbers, lockfile). |

## Also in this change
- **The launcher**: `crates/launch` and `crates/launch-ssh` (`marshal-launch`, `marshal-launch-ssh`) and
  `docs/agent-launcher.md`.
  - **Source:** `feat/launch-pass-rust-log` at `df7e0098` (MAR-93/94). Until now these crates lived only on
    Castor feature branches built on upstream's v0.58.1 tag, so the `marshal-launch` on Murph had no source
    on main (0xF, chipper-chipmunk finding 9).
  - **Changed:** castor's `SendMessage` carries `idempotency_key`; the launcher's single first-task send
    passes `None`. One launch-ssh test named the version as a literal `0.60`; it now uses `VERSION`.
- **Version 0.61.0** for every crate and plugin. It must be above the `0.60.2` deployed on Murph, so that:
  - the launcher's major.minor check passes against this shim;
  - no deploy record or check reads the move to main as a downgrade.
- **`cargo fmt`** of one test in `crates/shim/src/transcript.rs`, which was already unformatted on main.

## When upstream moves again
Pick from upstream by hand, with `-x`, and add rows to these tables. A commit that needs a private
ignition-is-go dependency stays out until that dependency is public or optional upstream.
