# marshal

> **This is a fork of [ignition-is-go/marshal](https://github.com/ignition-is-go/marshal).** Marshal is
> Ignition's project, and credit for it goes to them. This fork adds:
>
> - **Opt-in security:** TLS with a pinned certificate, one-time pairing for each machine, send and
>   connection limits, and a list of machines allowed to send.
> - **Sturdier messages:** a message store that survives restarts without Postgres, sends that are safe
>   to retry, and unread mail that follows a restarted session.
> - **Terminal commands:** `marshal-shim spawn` and `spawn-team` start sessions in tmux; `tell` and `all`
>   message them.
>
> The two have diverged: upstream has newer releases with changes this fork doesn't have. The packages on
> crates.io and npm, and the release downloads, are upstream's. To get this fork, build it from source as below.

A coordination service that lets Claude Code, Codex, Pi, Prime Agent, and
opencode sessions—on one machine or spread across a network—see each other and
pass messages. After install, the `roster` resource shows every live session,
`send_message` reaches them, and harness-specific delivery surfaces inbound
peer messages.

## Install

Install the binaries, run the daemon, then wire the harnesses you use.

### 1. Install the binaries

Build this fork from source. You need Git and a [Rust toolchain](https://rustup.rs):

```bash
cargo install --locked --git https://github.com/Castor-o7/marshal marshal-shim marshal-daemon
# optional but recommended for visibility into the live roster
cargo install --locked --git https://github.com/Castor-o7/marshal marshal-tui
```

This replaces any `marshal-shim`, `marshal-daemon` or `marshal-tui` Cargo installed before, upstream's included.
Add `--root <dir>` to install somewhere else.

This puts `marshal-shim` and `marshal-daemon` on your `PATH` (typically `~/.cargo/bin`).

**Upstream's packaged install.** `cargo install marshal-shim`, without `--git`, installs upstream's release from
crates.io, not this fork. For that, follow [upstream's README](https://github.com/ignition-is-go/marshal#install);
the steps here may not match it.

### 2. Start the daemon

The daemon runs out-of-band — one daemon that every session's shim connects to (on the same machine, or reachable over the network), lifetime independent of any Claude Code session. Pick whichever fits:

```bash
# foreground in its own terminal
marshal-daemon

# or backgrounded under your shell job control
marshal-daemon &

# or under your favorite supervisor (systemd user unit, launchd, tmux pane, ...)
```

The daemon binds `127.0.0.1:6155` by default, so only this machine can reach it. To let sessions on other hosts reach it, set `MARSHAL_BIND` to an address they can reach, such as `MARSHAL_BIND=0.0.0.0:6155`. Marshal has no authentication, so expose it only on a network you trust.

To put TLS on those ports, start it with `marshal-daemon --tls`. On first start it makes a self-signed certificate in the state directory (`tls/`, key readable by your user only) and logs its SHA-256 fingerprint, also written to `tls/fingerprint`. Behind the TLS listeners, myko and the hook listener move to loopback (`MARSHAL_MYKO_BIND`, default `127.0.0.1:6157`). Clients then use a `wss://` address and pin the fingerprint: set `MARSHAL_TLS_PIN`, or put it in `tls-pin` beside `daemon-address` in the shim's config directory. A wrong pin is refused by the shim's own check of the certificate. With no pin, the shim leaves TLS to the system's certificate authorities, which a self-signed daemon fails, so neither connects insecurely. Without `--tls` nothing changes. TLS alone only keeps the bytes private on the wire; who may connect is still decided behind it.

With `--tls`, who may connect is decided by pairing, on myko (the WebSocket and MCP routes) and on the hook listener alike: a hook request without a token the daemon knows gets 401, and a hook for a session that another machine registered gets 403. Every connection needs a token: the daemon host's own shims and tools read the local token the daemon writes to the config directory (`local-token`, readable by your user only), and other machines pair once:

```bash
# on the daemon's host: a one-time code, good for 15 minutes
marshal-daemon pair-code laptop --address murph.example:6155

# on the laptop: exchange it for a token and keep the pairing
marshal-shim pair marshal-invite-v1:...
marshal-shim pairing    # shows it, token masked
marshal-shim unpair     # forgets it

# on the daemon's host
marshal-daemon paired          # who is paired
marshal-daemon unpair laptop   # their connections close within a second
```

`pair` also writes `daemon-address` and `tls-pin`, so nothing else on the machine needs configuring. What the gate covers and what it doesn't is in [SECURITY.md](SECURITY.md) and [docs/threat-model.md](docs/threat-model.md).

Limits are off unless you set them. `MARSHAL_SEND_ALLOWANCE=<burst>/<per minute>` caps what one session may send (`20/30`, say), and `MARSHAL_MACHINE_SEND_ALLOWANCE` the same for all of one machine's sessions together; a message over either is refused with the wait. The per-machine allowance is only as good as the host name: it's attested for paired machines (MAR-85), but in plain mode, and for the daemon host's own sessions under `--tls`, the host is whatever the session declared, so such a sender can start a fresh allowance by changing `MARSHAL_HOST`. With `--tls`, `MARSHAL_MAX_CONNECTIONS` caps the open connections on each TLS listener and `MARSHAL_MAX_CONNECTIONS_PER_PEER` those from one address; a connection over a cap is closed before its handshake. To say who may send at all, put machine names, one per line, in `allowed-senders` in the state directory (`#` starts a comment); the daemon reads it every two seconds, and a message from any other machine is refused (the sender is told only that its own machine isn't allowed; the list shows in the daemon's log). No file means everyone may send; a file that names no machine (empty, or only comments) means no one may. The list matches the recorded host name, which is attested only for paired machines (MAR-85): in plain mode, and for the daemon host's own sessions under `--tls`, a session can declare an allowed name. The host's own sessions aren't allowed implicitly, so name the host too or you lock yourself out. Replace the file atomically (write a sibling, then rename). A read that catches a rewrite half done sees fewer names, so it can only refuse more, never open sending to everyone; and a file the daemon can't trust or read keeps the last good list in force (or, if there was none, leaves everyone able to send, and says so in the log). A session that a paired machine registers through its Claude Code or Codex hooks belongs to that machine: the hooks carry its token, and a hook for the session from any other machine gets 403. One gap to know: the daemon keeps who holds which session in memory, so after a restart every surviving session is unowned until its owner's next hook, and in that window any paired token could claim it (MAR-83's succession work is where this gets closed). Only hashes of tokens are kept on the daemon (`pairing/` in the state directory). Once machines are paired, the daemon won't start without being told how to run: `--tls` to serve them, or `--plain` to run open.

By default the daemon keeps its store in memory, so a restart loses messages, read state and rooms. To keep them, give it Postgres with `MYKO_POSTGRES_URL`, or, with no Postgres, set `MARSHAL_PERSIST=file`: the store goes to `store.jsonl` in the state directory (`MARSHAL_STATE_DIR`, else `$XDG_STATE_HOME/marshal`, else `~/.local/state/marshal`), private to your user. The daemon refuses a second daemon on the same directory, and any `MARSHAL_PERSIST` value other than `file`.

A session whose connection drops stays on the roster for a grace before it's removed, so a reconnect keeps its nickname and unread mail. On the daemon's own host the grace is 60 s: an agent there ends with its process, and a longer wait would only hide a crash. A session from another host gets 20 minutes (`MARSHAL_REMOTE_GRACE_SECS`, whole seconds, at least 60), since a laptop that sleeps drops its connection and comes back minutes later; measured on a Mac, 96% of returns came within that (MAR-109). The trade-off: a remote session that really died stays on the roster, shown stale, for up to 20 minutes, and its unread mail waits for it that long. "Another host" is the session's host name against the daemon's own (ignoring case and `.local`), which is attested for paired machines (MAR-85), not the connection's address, so a Mac that comes in through an SSH tunnel from 127.0.0.1 still counts as remote. A session that declares no host, or the shim's `unknown`, counts as local. In plain mode a session can declare another host's name and so keep its own row longer, which is all it gains. Past its grace, a session that has hooked since its connection dropped is still working (every tool call fires a hook), so it stays until it has been silent for 10 minutes, unless a successor has taken it over (MAR-139).

### 3. Add the plugin in Claude Code

```text
/plugin marketplace add Castor-o7/marshal
/plugin install marshal-shim@marshal
```

Upstream's marketplace is `ignition-is-go/marshal`. Both are named `marshal`, so use one or the other.

Restart the session. From here on, every Claude Code instance pointed at the daemon sees the marshal MCP server and can talk to its peers.

If you'd rather wire MCP up by hand, the plugin is just shorthand for adding an `mcpServers` entry to one of Claude Code's MCP config files. Pick the scope that fits:

**Project scope** — write a `.mcp.json` at the repo root (commit it to share with collaborators):

```json
{
  "mcpServers": {
    "marshal": { "command": "marshal-shim" }
  }
}
```

**User scope** — applies to every Claude Code session for your user. Add a top-level `mcpServers` entry to `~/.claude.json`:

```json
{
  "mcpServers": {
    "marshal": { "command": "marshal-shim" }
  }
}
```

Or let the CLI do it for you:

```bash
claude mcp add -s user marshal marshal-shim
```

> Note: `mcpServers` is **not** a supported key in `~/.claude/settings.json` — adding it there silently does nothing. It must live in `.mcp.json` (project) or `~/.claude.json` (user).

### 4. Allow the channel notifications (research-preview workaround)

Marshal pushes peer messages into your transcript via Claude Code's experimental `notifications/claude/channel` capability. While that capability is in research preview, custom channels are gated behind an Anthropic-curated allowlist; servers not on the allowlist are silently dropped unless you opt in explicitly. Until marshal is on the official list, launch Claude Code with one of:

```bash
# If you installed via the plugin (recommended)
claude --dangerously-load-development-channels plugin:marshal-shim@marshal

# If you wired the MCP server directly via .mcp.json
claude --dangerously-load-development-channels server:marshal
```

Both forms key on the same name you set: `plugin:<plugin>@<marketplace>` for plugin installs, `server:<mcpServers-key>` for direct wiring. Set whichever fits as a shell alias to make it permanent (e.g. `alias claude='claude --dangerously-load-development-channels plugin:marshal-shim@marshal'`).

Without the flag, `roster` and `send_message` still work — peer messages just don't surface as live `<channel>` blocks in your transcript; the plugin's hooks add them to your next prompt instead (see below). With the flag, every peer's `send_message` arrives as an inline notification while you're working.

The plugin also ships `SessionStart` and `UserPromptSubmit` hooks that run `marshal-shim claude-hook`: before each prompt they add any direct message still unread as a `<marshal_inbox>` block and mark it read. If you wired the MCP server by hand, add the same hooks to a `settings.json`:

```json
{
  "hooks": {
    "SessionStart": [
      { "hooks": [{ "type": "command", "command": "marshal-shim claude-hook session-start", "timeout": 15 }] }
    ],
    "UserPromptSubmit": [
      { "hooks": [{ "type": "command", "command": "marshal-shim claude-hook prompt-submit", "timeout": 15 }] }
    ]
  }
}
```

We're submitting marshal for inclusion in the official allowlist; once approved, plain `claude` will accept the notifications and the flag becomes unnecessary.

### Pi: native extension

After starting a reachable daemon, install upstream's published
[`@agent-marshal/marshal-pi`](https://www.npmjs.com/package/@agent-marshal/marshal-pi)
package:

```bash
pi install npm:@agent-marshal/marshal-pi
```

Restart Pi. The extension registers the session on the Marshal roster, adds
native `marshal_*` tools, and subscribes to direct-message pushes in-process.
Incoming messages are inserted into the visible transcript as steering input
and start a turn when the recipient is idle. A durable inbox pull before each
turn recovers messages received while disconnected.

No MCP shim or launcher wrapper is required. To use a remote daemon:

```bash
export MARSHAL_DAEMON_ADDRESS=ws://<marshal-host>:6155
pi
```

Use `/marshal-status` in Pi to verify the connection. See
[`plugins/marshal-pi/README.md`](plugins/marshal-pi/README.md) for the complete
tool, configuration, and development reference.

### Prime Agent: live conversation bridge

Install upstream's published Prime Agent extension package after starting a reachable daemon:

```bash
prime-agent package install npm:@agent-marshal/marshal-prime-agent
```

Restart Prime Agent. The extension registers each top-level conversation on the
roster, adds native `marshal_*` tools, and subscribes to direct-message pushes
in-process. RLM sub-agents remain part of their parent's Marshal session instead of
appearing as separate roster entries.
An incoming message is inserted into the visible transcript with Prime Agent's
extension API and delivered as steering input; it starts a turn immediately when
the recipient is idle. Messages received while disconnected are pulled from the
durable inbox before the next turn.

This is a dedicated Prime Agent package, separate from `marshal-pi`; no MCP shim
or launcher wrapper is needed. To use a remote daemon:

```bash
export MARSHAL_DAEMON_ADDRESS=ws://<marshal-host>:6155
prime-agent
```

Use `/marshal-status` in Prime Agent to verify the connection. See
[`plugins/marshal-prime-agent/README.md`](plugins/marshal-prime-agent/README.md) for tools,
development loading, and delivery details.

### Codex: local setup without Ansible

These steps give a laptop, workstation, or manually managed VM the same
Marshal behavior as an infrastructure-managed host. You need a reachable
`marshal-daemon`: use the daemon from step 2 above, or substitute the address
of a shared daemon. Install the Codex CLI itself first and confirm that `codex`
is on `PATH`.

#### 1. Install and wire the shim

To use this fork's shim, build it with Cargo and run its setup command:

```bash
cargo install --locked --git https://github.com/Castor-o7/marshal marshal-shim
marshal-shim codex-setup --daemon ws://<marshal-host>:6155
```

The installers below are upstream's and install upstream's shim, not this fork's.

On Linux x86-64 or macOS, the release installer downloads the correct shim,
copies it to `~/.local/bin`, adds the Marshal MCP server and lifecycle hooks to
`~/.codex/config.toml`, seeds the coordination instructions in
`~/.codex/AGENTS.md`, and pre-trusts the hooks:

```bash
curl -fsSL \
  https://github.com/ignition-is-go/marshal/releases/latest/download/install-codex.sh \
  | sh -s -- --daemon ws://<marshal-host>:6155
```

On Windows x64, run this from PowerShell:

```powershell
$download = Join-Path $env:TEMP 'marshal-shim.exe'
Invoke-WebRequest `
  -Uri 'https://github.com/ignition-is-go/marshal/releases/latest/download/marshal-shim-x86_64-pc-windows-gnu.exe' `
  -OutFile $download
& $download codex-setup --daemon 'ws://<marshal-host>:6155'
```

Windows installs the stable copy under
`%LOCALAPPDATA%\marshal\bin` and adds that directory to the user `PATH`.
Restart the shell after setup. Both commands are idempotent; rerun them to
refresh the shim, hooks, or daemon address.

A normal `codex` launch now gets the Marshal tools and pulls direct messages
at prompt and tool boundaries. For a message to start a turn while Codex is
idle, the interactive CLI must run through:

```bash
marshal-shim codex-run [CODEX_ARGS...]
```

On Linux and macOS this attaches the TUI to Codex's managed app-server. On
native Windows it supervises a per-TUI app-server on an ephemeral loopback-only
port. In both cases a local bridge can call `turn/start`, while the normal hook
remains responsible for injecting and acknowledging the durable inbox message.
The launcher waits for the bridge's lifecycle subscription before attaching
the TUI, so `thread/started` registers new and resumed sessions on the Marshal
roster before their first prompt. This registration-only path never consumes
inbox messages; lifecycle hooks still own context injection and acknowledgement.
After Codex or the user names the selected thread, the bridge prefixes the
title with its stable Marshal handle, for example
`[sunny-summit] Fix reconnect handling`. Later automatic titles and
user renames keep the handle and preserve the new title. The bridge does not
name an empty thread, because doing so would prevent Codex from generating its
normal title.
When several Unix TUIs share the managed app-server, their bridges elect one
wake leader; every bridge still observes lifecycle events, and leadership
fails over automatically when a launcher exits. Windows app-servers are
per-TUI, so their bridges do not share wake ownership.

#### 2. Make idle wake the default for interactive Codex

Codex does not currently expose the shared app-server choice as a
`config.toml` setting, so make `codex-run` the interactive shell launcher.
Administrative and non-interactive commands must continue to call the real
Codex binary.

For Bash, add the following to `~/.bashrc`. For Zsh, add it to `~/.zshrc` and
replace `type -P codex` with `whence -p codex`:

```bash
export MARSHAL_CODEX_BIN="$(type -P codex)"

codex() {
    local arg direct=0
    for arg in "$@"; do
        case "$arg" in
            exec|e|review|login|logout|mcp|plugin|mcp-server|app-server|remote-control|completion|update|doctor|sandbox|debug|apply|a|archive|delete|unarchive|cloud|exec-server|features|help|-h|--help|-V|--version|--remote|--remote=*)
                direct=1
                ;;
        esac
    done

    if [ "$direct" -eq 1 ]; then
        "$MARSHAL_CODEX_BIN" "$@"
    else
        "$HOME/.local/bin/marshal-shim" codex-run "$@"
    fi
}
```

For Windows PowerShell, add this to
`$PROFILE.CurrentUserAllHosts` after opening a fresh shell:

```powershell
$script:MarshalCodexBin = (Get-Command codex -CommandType Application).Source
$script:MarshalShimBin = (Get-Command marshal-shim -CommandType Application).Source

function global:codex {
    $directCommands = @(
        'exec', 'e', 'review', 'login', 'logout', 'mcp', 'plugin',
        'mcp-server', 'app-server', 'remote-control', 'completion', 'update',
        'doctor', 'sandbox', 'debug', 'apply', 'a', 'archive', 'delete',
        'unarchive', 'cloud', 'exec-server', 'features', 'help', '-h',
        '--help', '-V', '--version'
    )
    $direct = $false
    foreach ($argument in $args) {
        $value = [string]$argument
        if (
            $directCommands -contains $value -or
            $value -eq '--remote' -or
            $value.StartsWith('--remote=')
        ) {
            $direct = $true
            break
        }
    }

    if ($direct) {
        & $script:MarshalCodexBin @args
        return
    }

    $previous = $env:MARSHAL_CODEX_BIN
    try {
        $env:MARSHAL_CODEX_BIN = $script:MarshalCodexBin
        & $script:MarshalShimBin codex-run @args
    } finally {
        $env:MARSHAL_CODEX_BIN = $previous
    }
}
```

Start a new shell, then run plain `codex` or `codex resume`. An interactive
session should have both a `marshal-shim codex-run` launcher and a
`marshal-shim codex-bridge` process, and it should appear in the Marshal roster
as soon as the TUI opens—even before its first prompt. Commands such as
`codex exec`, `codex app-server`, and `codex --version` continue to bypass the
launcher.
See [`docs/codex-live-delivery.md`](docs/codex-live-delivery.md) for the
delivery and trust model.

## What you get

Reads are MCP **resources**; writes are MCP **tools**. Every session has a
daemon-assigned adjective-noun nickname that stays stable for that session.
Address peers by nickname, full or unique-prefix session id, or operator
identity when you mean to reach the human through their most-active agent.

**Resources** (`resources/read`):

| Resource | Contents |
|---|---|
| `marshal://whoami` | This session's `{ session_id, pid, cwd, operator, host }`. |
| `marshal://roster` | Every live session: cwd, git branch, current task and when it was set (`current_task_at`, `current_task_age_s`), last activity, the shim that registered it (`shim`: version and commit, `unknown` when it didn't say), room membership. |
| `marshal://rooms` | Every room and its members. |
| `marshal://messages` | Message history. Query params: `inbox`, `sent`, `unread`, `room`, `from`, `to_session`, `since`, `limit`. |

**Tools** (`tools/call`):

| Tool | Effect |
|---|---|
| `send_message(to, body)` | Interrupt one peer by nickname, session id/prefix, or operator identity. |
| `broadcast(to_room, body)` | Room update. In an `op:`, `project:` or ad-hoc room members get it as they get a direct message (it wakes an idle member) while it's under an hour old, or, for a member that couldn't hear when it was sent, at its next hook, up to a day later; one to `everyone` wakes no one. An `@mention` sends that peer a direct ping in its place. |
| `join_room(name)` / `leave_room(room)` | Create/join or leave an ad-hoc room. |
| `set_status(text)` | Update this session's free-form status (the `current_task` field on the roster). |
| `ack_messages(message_ids)` | Mark message ids read for this session. |

A peer's `send_message` is persisted first, then Marshal attempts a synchronous
live-channel push when the recipient supports one. The result reports these
facts separately: `persisted`, `live_push`, and `wake`. Wake bridges run after
the send response, so `wake: unobserved` does not mean wake failed. Unknown
recipient or sender identities fail loudly; an offline recipient is a
successful durable inbox delivery.

Direct messages start or enter a recipient turn, so they consume transcript
context. Batch related details and reserve direct delivery for action, a
blocker, or a needed reply. Use an unmentioned room broadcast for FYI/progress.
Automatic body previews are bounded (2,000 characters per message and an
8,000-character hook-batch budget); the complete durable message remains
available through `marshal://messages`. A hook's inbox block stays under
Claude Code's 10,000-character context limit: messages that don't fit stay
unread for the next turn, counted in `remaining`. Message text in the block is
escaped (`&lt;`, `&gt;`, `&amp;`, continuation lines indented), so a message
can't close the block or pose as a sender line. Codex wakes coalesce for 30 seconds so
a burst can join the active turn.

### From a terminal

Outside any session, on a machine that reaches the daemon:

```bash
marshal-shim all "Full agenda today, please send your status."
marshal-shim tell catapp "Please pause before the next migration."
```

`all` reaches every session on the roster, and `tell` takes a team name, nickname or session id. Each session gets a direct message, which wakes it if idle, and you get one line per session. An unknown or ambiguous name is refused. The exit status is non-zero if anything wasn't sent.

Recipients see `[from a terminal on <machine>; it can't receive replies]`. That names the machine, not the person: any process on your account can run this command, including a Claude session, so these messages carry no extra authority. A message from `all` or `tell` is never the operator's approval. It doesn't count as a direct OK for a daemon restart or anything else that needs one, because a session can send the same message.

`marshal-shim roster` prints the roster as JSON for other programs. It only reads: it registers no session and doesn't appear on the roster. Each session has `recorded` facts, the daemon's record (whether the row is bound to a connection, whether it is holding a `/hook/wait`, and until when), and `declared` ones its own software reports, which any client can set to anything: machine, operator, `last_activity_at`, `activity`, `current_task` and the rest. `wake` says whether a message would wake the session, as on `marshal://roster`: `limited` (its last turn ended on its usage limit, MAR-165), `waiting` (a wait is held), `channel`, `unreachable` or `busy` (as the session declares), or `none`. `unreachable` means the session's Claude wait hook can't reach the daemon, though its MCP connection can: nothing will wake it until that's fixed, and `waiter_unreachable_since` says since when (MAR-114). Any connected client can also write the `recorded` facts, by setting a `WakeWatcher` or rebinding another session's id, so they're the daemon's record, not proof. `bound_to_connection` can stay true after a connection drops, until the daemon reaps the row. Two more facts sit on each side (MAR-118, MAR-119). `recorded` has `current_task_at`, when the status was set by the daemon's clock (`set_status` stamps it, a registration keeps it while the status is unchanged, and a client's own value is ignored), and `current_task_age_s`. `declared` has `shim`, the `version` and `commit` the registering shim reported; each is `unknown` for a shim from before MAR-119, a build without `MARSHAL_BUILD_COMMIT`, or a session only the hooks registered, so an old shim never reads as current.

## Architecture

```
Claude Code ── marshal-shim (stdio MCP) ──────┐
Codex ──────── marshal-shim hooks/bridge ─────┤
opencode ───── marshal-opencode plugin ───────┼── ws://localhost:6155
Pi ─────────── marshal-pi extension ──────────┤          │
Prime Agent ── marshal-prime-agent extension ─┘          └── marshal-daemon
                                                            (roster + event log)
```

- **`marshal-daemon`** owns the live roster and the event log under `~/.local/state/marshal/events.jsonl`. One daemon serves every session that points its shim at it (local or remote). Run it under your favorite supervisor (or just `marshal-daemon &` in a terminal).
- **`marshal-shim`** is the per-session stdio MCP server Claude Code spawns. It announces the session to the daemon on connect, watches for inbound messages, and forwards them onto stdout as channel notifications.
- **`marshal-pi`** is the in-process Pi extension that registers sessions, exposes native tools, and injects direct messages as steering input.
- **`marshal-prime-agent`** is the in-process Prime Agent extension that registers conversations, exposes tools, and injects live direct messages.
- **`marshal-opencode`** provides the equivalent in-process opencode integration.
- **`marshal-tui`** (optional) is a live ratatui dashboard of the roster + recent messages.

## Configuring the daemon address

Marshal clients default to `ws://localhost:6155`. The shim takes the first of these that's set:

1. the `daemon-address` file in its config directory: `$XDG_CONFIG_HOME/marshal/daemon-address`,
   else `~/.config/marshal/daemon-address` (macOS included), or `%APPDATA%\marshal\daemon-address`
   on Windows; its first line is the address;
2. `MARSHAL_DAEMON_ADDRESS`;
3. `MYKO_ADDRESS` (the old name);
4. `ws://localhost:6155`.

The file wins over the variable. A machine with a stale `daemon-address` file keeps dialling the old
address whatever you export, so after the daemon's host moves, fix the file (or delete it), not just
the variable. `marshal-shim --help` prints this order too.

For a machine that talks to a daemon elsewhere, write the file:

```bash
mkdir -p ~/.config/marshal
echo ws://10.0.0.5:6155 > ~/.config/marshal/daemon-address
```

The file reaches every part of the shim: the MCP server and the Claude Code and Codex hooks. The hooks
go to the same address and port (`ws://host:6155` gives `http://host:6155`): the daemon's front passes
them to its hook listener (MAR-122), so a remote client needs only the one port. A daemon from before
that serves hooks only on its hook port; for the default port, 6155, a hook that finds no hooks there
tries `host:6156` instead. An address on any other port never falls back, so a hook for a scratch daemon
can't reach the daemon on 6156 (MAR-115). `MARSHAL_BASE_URL` overrides all this. Exporting `MARSHAL_DAEMON_ADDRESS` in
the shell that launches the harness works as well, provided no file is in the way. A per-project `.mcp.json`
`env` is for the MCP server it configures. The hooks are separate `marshal-shim claude-hook` commands
that read only the `daemon-address` file and their own environment, and with neither they use
`localhost:6155`. So prefer the file, or the shell, which both reach.

The address may be given with or without `/myko` (and with or without `ws://`): the shim dials
`/myko` either way, the only path the daemon serves.

The daemon's bind address is set with `MARSHAL_BIND` (default `127.0.0.1:6155`, localhost only; set `MARSHAL_BIND=0.0.0.0:6155` to accept other hosts), and its hook listener's with `MARSHAL_HOOK_BIND` (default `127.0.0.1:6156`). A remote client needs only
`MARSHAL_BIND`'s port, which serves the hooks too; the hook port is for shims from before MAR-122.

### When a remote client can't connect

Run `marshal-shim doctor` on the client. Its `daemon` line names the URL it tried and whether a
handshake came back. Then check, in order:

1. **The address the client uses.** `cat ~/.config/marshal/daemon-address` and `echo
   $MARSHAL_DAEMON_ADDRESS`: the file wins (above).
2. **The daemon host's address now.** A host on DHCP can come back from a reboot on a different address:
   if the old one was taken by another device meanwhile, the client dials that device and finds no
   daemon. On the daemon's host, compare `ip -4 addr` (Linux) or `ipconfig getifaddr en0` (macOS) with
   what the client uses. A DHCP reservation on the router, or a name the network resolves, keeps the
   address from moving.
3. **The port is open to the client.** The daemon must listen on a non-loopback address for 6155
   (`MARSHAL_BIND`; `ss -ltn` shows it), and the daemon host's firewall, if it runs one, must allow it
   from the client. From the client, `nc -vz <host> 6155` should connect. A shim from before MAR-122
   needs 6156 (`MARSHAL_HOOK_BIND`) as well.
4. **What the daemon logged.** A connection the daemon turned away is in its log:
   `[front] refused …` for the WebSocket port (a path other than `/myko` or a hook's, or a browser
   `Origin` not in `MARSHAL_ALLOWED_ORIGINS`; the shim sends neither) and `[hook] refused …` for the
   hook port. If
   the log shows nothing from the client's address, the connection never reached the daemon: go back
   to 2 and 3.
5. **Who may send.** An `allowed-senders` file in the daemon's state directory refuses messages from any
   machine it doesn't name. The client connects and shows on the roster, but its sends are refused,
   saying its own machine isn't allowed.

A Claude session whose last turn ended on its usage limit shows `wake: "limited"` on the roster, with
`usage_limited: {since, until}` (MAR-165). Claude Code runs its `StopFailure` hook instead of Stop for such
a turn, so no waiter is armed, and a session parked on the limit queues a wake without running it. The
shim's `claude-hook stop-failure` tells the daemon, with the reset time: the transcript's last rate-limit
record's `resetsAt`, or else the message's "resets …" when it's in the agent's own time zone. A machine that
takes its hooks from `~/.claude/settings.json` rather than the plugin needs the `StopFailure` entry there
too (see the plugin's README); `marshal-shim doctor` reports it missing. Until the session runs again (a prompt, a tool call, or a turn that ends with Stop),
a send to it says `reaches: "limited"` with `limited_until` and a `next_step`, and its waiter holds the mail
back, unoffered, for the first hook after. Nothing clears the mark at the reset itself: after a limit stop
Claude Code arms no waiter and doesn't resume by itself, so once `limited_until` has passed a send adds
`past_reset: true` and says only its operator's prompt will run it. Codex has no `StopFailure`, so a Codex session is never marked
limited and its sends say what they said before. The daemon logs each `StopFailure` it's told of, error and
message, so what Claude Code really sends there can be read in its journal.

A Claude session whose wait hook can't reach the daemon shows `wake: "unreachable"` on the roster, and
its waiter writes the cause to stderr. After three minutes out of reach
(`MARSHAL_UNREACHABLE_NOTICE_SECS`), it tells the session once. The waiter reads the address again after
each failed poll, so fixing `daemon-address` is enough: the session needn't restart. A new waiter for the
session (the next Stop) takes over from one that can't reach the daemon, rather than leaving it the lock
(MAR-114). The waiter keeps its diagnostics out of what the agent sees: Claude shows the agent a wait
hook's stderr when it delivers mail, so they're printed only when it exits without delivering. The
`unreachable` state comes from a marker beside the waiter's lock (`waiter-<session>.failing` in the config
directory), which the next waiter to reach the daemon removes. So a waiter that dies while out of reach
leaves the session `unreachable` until another one gets through, which is fair: nothing is waiting. Like
the other per-session files there (`offered-`, `refused-`, `health-` and the rest), these markers aren't
removed when a session ends.

Under `--tls`, a client also needs to be paired: see above.

For a daemon started with `--tls`, give the clients `wss://host:6155` and the daemon's fingerprint (`tls/fingerprint` in its state directory) in `MARSHAL_TLS_PIN`, or in a `tls-pin` file beside `daemon-address`. The hooks derive `https://host:6155` from a `wss://` address when a pin is set. A pairing names the daemon's own port for its hooks too, unless `pair-code --hooks` gives another. `marshal-launch` reads the same pin and bearer as the shim (through `marshal-tls`, MAR-158); with no pin for a `wss://` address it still tries the system's certificates, and its "couldn't reach the Marshal daemon" then names the pin or bearer it went without.

With `MARSHAL_TEST` set, a shim never falls back to `localhost:6155` or its hook port: with no address given, it exits with an error instead. It also ignores config files outside the system temp dir. The shim's own tests set it on every shim they start (`crates/shim/tests/support`), so a test can't reach the daemon you're running. Set it yourself for a hand-run check against a throwaway daemon.

## Workspace layout

| Component | Description |
|---|---|
| [`marshal-entities`](crates/entities/) | Shared entity types and the `SendMessage` server command. |
| [`marshal-daemon`](crates/daemon/) | Coordination daemon — roster store, event log, sweeper. |
| [`marshal-shim`](crates/shim/) | Stdio MCP shim that bridges Claude Code to the daemon. |
| [`marshal-tls`](crates/tls-client/) | A client's side of `--tls`: the pin, the bearer and the pinned tunnel, shared by the shim, `marshal-launch` and Rally. |
| [`marshal-tui`](crates/tui/) | Live terminal dashboard. |
| [`marshal-ui`](crates/ui/) | Leptos operator dashboard (build target only — not published). |
| [`@agent-marshal/marshal-pi`](plugins/marshal-pi/) | Pi native session extension. |
| [`@agent-marshal/marshal-prime-agent`](plugins/marshal-prime-agent/) | Prime Agent live-conversation extension. |
| [`marshal-opencode`](plugins/marshal-opencode/) | opencode native plugin. |

Releases are driven by [`cargo-flux`](https://github.com/ignition-is-go/cargo-flux): conventional-commit `feat:` / `fix:` / breaking changes on `main` cut a stable release; the same on `dev` cuts a prerelease. See `flux.toml` and `.github/workflows/release.yml`.

## License

MIT OR Apache-2.0

That covers Marshal's own source code. These dependencies declare the AGPL-3.0-or-later
license, at the versions pinned here (6.11.5):

- myko, used by every crate, and myko-macros, used by `marshal-entities`
- autosocket, through myko
- myko-server, used by `marshal-daemon`
- myko-leptos, used by `marshal-ui`, whose WASM bundle ships in releases
