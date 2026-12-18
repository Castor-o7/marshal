# Marshal's CI on Murph (MAR-117)

Fork-only. ci-local, Rally's runner on Murph (Castor-o7/rally `scripts/ci-local`, described in rally's
`docs/ci-local.md`), runs this repository's CI as well as GitHub does and posts each job as the commit
status `local/<job>`. The jobs are in [`.ci/local.toml`](../.ci/local.toml), read from the commit
being tested, so a change to them is tested by its own pull request.

**Both run.** The fork is public, so GitHub's standard runners bill nothing (Josh, 2026-11-11):
- `ci.yml` keeps its `push` and `pull_request` triggers, and Actions' checks stay the required ones.
- `local/*` runs alongside as a second check that doesn't depend on GitHub.
- `hosted_runs` says so, and the runner checks with GitHub that the repository really is public.

| ci.yml job | On Murph | Why |
|---|---|---|
| `check` | runs | The same steps as the workflow: workflow validation, flux check and lint, nextest plus doctests, the embedding-agent tests under bun 1.3.11, and the sandbox and release-contract tests. The tools are pinned as the workflow pins them and kept in `~/.cache/ci/tools`. |
| `windows-cross-check` | runs | Cross-compiles the shim's `#[cfg(windows)]` code with Murph's mingw-w64. |
| `conformance` | runs | The delivery grid, with the runner's scratch Postgres for its restart cells. |
| `dependency-audit` | runs | cargo-deny 0.20.2 against `deny.toml`. |
| `windows-native-wake` | `manual` | It needs a native Windows host: the real multi-process Codex wake canary, and the PowerShell isolation recipe. Murph is Linux, and cross-compiling can't run them. GitHub's hosted `windows-2025` runner still runs it on every push and pull request. |

`release.yml`, `public-ci-red-team.yml` and `public-ci-acceptance.yml` aren't mirrored. They're upstream's, and
every job in them is gated to `ignition-is-go/marshal`, so nothing in them runs on this fork. The
first two are listed under `[exempt]`, which the runner consults only if it can't confirm the
repository is public. `public-ci-acceptance.yml` is dispatch-only, so it needs no entry.

## Checking a change to the jobs

```bash
# The drift check (every ci.yml job is in .ci/local.toml):
python3 scripts/ci-local/ci_local.py check-config <marshal checkout> --repo Castor-o7/marshal
# One commit's jobs by hand, away from the live runner's state, locks and statuses:
CI_LOCAL_ROOT=~/.cache/ci-scratch python3 scripts/ci-local/ci_local.py run marshal <full sha> --job check
```

Both run from a rally checkout. Without `--post`, `run` writes logs only (under the root's
`marshal/<sha>/<job>.log`), and posts nothing to GitHub.
