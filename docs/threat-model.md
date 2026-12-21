# Marshal threat model (Castor fork)

What the fork's opt-in security covers, as built on myko#129, and what it doesn't. Fork-only
(MAR-87); upstream Marshal has none of this yet, and gets it later as a draft PR (MAR-38).
Everything here is off unless the daemon is started with `--tls`: a daemon run as upstream ships
it behaves as upstream's does.

## What's protected

- **The roster.** Who is working, where, on what, and when they were last active.
- **Mail.** Direct messages and room broadcasts between sessions, including what a session is
  told to do. Since upstream #164, a message to an idle session wakes it and starts a turn, so a forged
  message is an instruction to an agent nobody is watching.
- **Identity.** Which session is which: a session's id, nickname, host and operator, and the
  succession of a restarted session to its predecessor's name and unread mail.
- **The daemon's own secrets.** The TLS private key, the pairing tokens (as hashes) and the
  local token.

## Who it defends against

Four attackers, all on a single operator's machines or network. These are muster's four, kept.

1. **A web page** open in a browser on the daemon's host or its network. Browsers don't apply
   CORS to WebSocket upgrades, so a page can open `ws://127.0.0.1:6155` and act as a session,
   and send simple requests to the hook listener on `:6156`.
2. **One prompt-injected session**, which tries to act as another session: read its mail, send
   as it, end it, or take its name.
3. **Another device on the LAN**, once the daemon is exposed off loopback so sessions on other
   machines can reach it.
4. **One lost or stolen machine** that was trusted, which must be removable on its own, without
   touching the others.

Out of scope: other accounts on the same machine (the local token's file is owner-only, which is
the whole of that defence), the open internet, and root on the daemon's host.

## Which mode this covers

| Mode | How it's started | Who may connect |
|---|---|---|
| Plain (upstream's behaviour) | `marshal-daemon`, or `--plain` | Anyone who can reach the ports |
| Gated | `marshal-daemon --tls` | Paired machines and the daemon host's own shims |

With machines paired, the daemon refuses to start without being told which: `--tls` or `--plain`.
A store that can't be read refuses to start too.

## The surfaces, gated

| Surface | Port | Gate |
|---|---|---|
| myko's WebSocket and MCP routes | `MARSHAL_BIND` (6155) | TLS in front (MAR-23); myko#129's provider admits only a bearer the pairing store knows (MAR-24); `SessionBinding` decides what a connection may do as whom (MAR-80) |
| The hook listener, `/hook/*` | `MARSHAL_HOOK_BIND` (6156), and 6155 through the front (MAR-122) | TLS in front (MAR-23); every request carries a bearer the store knows, else 401; a hook for a session another principal registered gets 403 (MAR-81) |
| `/pair` on the hook listener | 6156, and 6155 through the front | TLS; a one-time, expiring invite secret, redeemed once (MAR-24) |
| myko's own listener | `MARSHAL_MYKO_BIND` (127.0.0.1:6157) | Loopback only, refused if not; reachable only through the TLS front or from the host |

## How each attacker is handled

**A web page.** The TLS front serves a self-signed certificate that clients pin; a page has no
pin and no token, so its upgrade is refused by myko with 401 before any frame, and its hook POST
is refused the same way. (`Origin` is not checked: with auth on, a page can't present a token,
which is the defence; in plain mode nothing stops it, as upstream.)

**A prompt-injected session.** `SessionBinding` (MAR-80) ties every session to the principal that
registered it for writes and actions (reads aren't scoped; see the gaps): a connection may register, SET and act (`asSession`, `SetSession*`, `Message` as
sender, `MessageRead`, `RoomMember`, `WakeWatcher`) only for its own sessions, and may not write the
daemon's own entities (`SessionIdentity`, `SessionNickname`, `Succession`). The hook listener binds
a hook-registered session to the token's owner and refuses other principals' hooks for it, before
anything is written (MAR-81). Succession stays within a principal (MAR-83). A paired machine's
sessions carry the pairing's name as their host, whatever the client declares (MAR-85). A pasted
pairing code or token is redacted before a message is stored (MAR-86). The daemon host's own
sessions share one principal, `(local)`: on that host, one session can still act as another, as
in plain mode.

**Another LAN device.** Without a paired token it gets 401 on every route; with a guessed pin its
TLS handshake fails. The certificate's fingerprint, not a CA, is what clients check. A token is
never sent in clear: the shim presents it only over TLS or to loopback.

**A stolen machine.** `marshal-daemon unpair <name>` forgets its token; its open connections close
within about a second (the token cache plus myko's recheck) and its next connection gets 401.
Pairing the same name again does the same to the old token. The sessions the machine's token
held leave the roster on the cleanup sweeper's next tick (3 s), each with a `[cleanup] dropped
session SID: its machine NAME's pairing was revoked` line; mail waiting for them stays, and is
offered again if the machine is paired again (MAR-138). A session is dropped for who holds it, not
for the host it declares, so a host session calling itself by the machine's name stays. Who holds
each session is kept across restarts (MAR-145, below), so a machine unpaired while the daemon was
down loses its sessions on the sweeper's first pass after start, with the same line. Until that
pass (the store's replay plus at most 3 s), the rows are on the roster, but the machine's token
is refused, so it can't act through them. Only hashes of tokens are stored, so the daemon's files
can't be used to connect.

**Who holds which session, on disk.** `<state>/pairing/bindings` (MAR-145) maps each session id to
the principal holding it (a paired machine's name, or the host's `(local)`), plus the released
ones succession remembers for a day. It holds no token and no hash. Reading it tells you which
machine holds which session, which the roster's attested hosts already show to any paired
machine. It's written owner-only, by rename, after every claim and release, and read before either
listener serves a request. A file that can't be read or parsed is said in the journal and taken as
"no holders known". It never stops the daemon starting. A failed write is said, and the next
change writes the whole table again.

## What the journal records

Every connection to myko's port leaves a line at the default log level (MAR-112), from the
front, which sees the real peer address (myko sees only the front's loopback address):

- `[front] accepted #N from PEER (no Origin)`, or `(Origin "X", allowed)`, once myko answers 101;
- `[front] #N from PEER is session SID`, once a session registers on it (checked every 3 s);
- `[front] closed #N from PEER after DUR (session SID)`, for a connection that named a session or
  lasted a minute;
- `[front] refused PEER: WHAT` when the front or myko turns one away: an `Origin` not on
  `MARSHAL_ALLOWED_ORIGINS` (a warning), another path, no request, a 401 from myko, a failed TLS
  handshake, a connection cap. `[hook] refused` is the hook port's TLS listener. Refusals are one
  line per peer address and kind a minute, with a count of the rest. Past 4096 refusing addresses
  in a minute, the others share one line a minute per kind, which says so (MAR-113).

A hook request that registers a session the daemon didn't have leaves one line (MAR-127):

- `[hook] new session from PEER: SID: operator "O", host "H", harness "C", cwd "D" via /hook/ROUTE`,
  plus `paired as "NAME"` under `--tls`. Later hooks for the same session leave none. Each
  peer address gets 20 such lines a minute, then a count of the rest on its next line, so a reboot's
  worth of sessions all sharing `127.0.0.1` is each named, and a flood of fresh session ids from one
  address can't flood the journal. Past 4096 addresses in a minute, the rest share one line.

In plain mode nothing on the hook port is checked (MAR-116): the operator, host and cwd in that
line are what the request declared, not facts, and the peer address is the only part the daemon
saw for itself. A request that reaches the hook listener through a front (the plain front on 6155,
or either TLS front under `--tls`) is named by the client's address all the same (MAR-133): the
front removes any `X-Marshal-Peer` the client sent and sets its own, and the hook listener believes
that header only from a loopback peer, so another machine can't name an address it isn't. A
process on the daemon's host could, as it could post anything else there. Under `--tls` the
pairing name still says which machine it is.

What plain mode can refuse, then, is an address and nothing else (MAR-157): the TCP peer, or the
`X-Marshal-Peer` a front sets, believed only from loopback. It can't refuse by identity: the
operator, host, cwd and harness in a hook request are declared, and anything that can reach the port
can declare any of them. On the operator's daemon host the address check is the host firewall, not
the daemon: it admits the daemon's ports only from loopback and a named list of client addresses.
Where those addresses come from DHCP without a reservation, the rule has to follow a client when its
address moves, or that client is shut out and whatever takes the old address is let in. A host
running the daemon with no such firewall has no check at all. MAR-116 stays open as the operator's choice
between `--tls` with pairing and an allow list in the daemon itself.

Every session is named in the journal, whichever way it registers first: a session whose first
hook creates its row gets `[hook] new session`, and one whose MCP shim registers over the
WebSocket first gets the front's `[front] #N from PEER is session SID` (its later hooks find the
row and leave no line).

So `journalctl --user -u marshal-daemon | grep 'from 192.0.2.7:'` says whether an address
connected, when, for how long and as which session, and which sessions its hooks added.

## Known gaps

Honest, and each with where it closes.

- **Reads aren't scoped.** `SessionBinding` governs what a connection may write and act as, not
  what it may read: the `GetAllMessages` and `GetAllSessions` queries and subscriptions give every
  valid principal every inbox and the whole roster (MAR-80's stated limit). On a one-operator
  network that's the operator's own traffic; on anything else it isn't acceptable. MAR-90:
  per-principal read scoping, off unless configured.

- **A session nobody is known to hold goes to the machine its row names.** Closed by MAR-145.
  Before it, who held each session was forgotten at every restart, and until a session's next
  hook any token, the host's own included, could claim it and lock its owner out (the 12-18
  rehearsal showed it). Now the holders are kept on disk (above). A row with no known holder is
  one from before MAR-145, one registered in plain mode before TLS was turned on, or one whose
  file was lost. It can be claimed only by the paired machine its row's host names, or, if the
  host is this one, by the host's own principal. Names are compared without case or `.local`, so
  `a1.local` goes to the machine paired as `a1`. A row naming neither is refused to everyone until
  it's reaped or forgotten (`marshal-daemon forget`), with a journal line saying so. The limit: a
  row's host is attested only for a paired machine. So a host session that had declared some
  other machine's name before MAR-145 can't be taken back by the host. It waits for the reap.
  The host compared is the daemon's own hostname. So a local session whose shim was started
  with a different `MARSHAL_HOST` has a row naming neither this host nor a paired machine. After
  the first start with MAR-145 it's refused, with a journal line naming its host, until it's
  forgotten: `marshal-daemon forget <session>` drops the row. Once the forget hold ends (10
  minutes, `MARSHAL_FORGET_HOLD_SECS`), the session's next hook registers it afresh, held by its
  caller. A session registered after MAR-145 is held by whoever
  registered it, whatever host it declares, so this applies only to rows that predate the file.
- **Connection caps and send allowances are off unless configured** (MAR-88). With them unset, one
  paired machine can open as many connections and send as many messages as it likes.
  `MARSHAL_MAX_CONNECTIONS` and `MARSHAL_MAX_CONNECTIONS_PER_PEER` cap the open connections in
  total and per peer address on each TLS listener (`limits::ConnLimits::try_acquire`, called by
  `tls::serve` before the handshake). They apply only with `--tls`; a plain daemon reads them, says
  so, and applies nothing. `MARSHAL_SEND_ALLOWANCE` and `MARSHAL_MACHINE_SEND_ALLOWANCE` (`burst/per
  minute`) limit messages per sending session and per machine (`rate::take`, in `SendMessage` and
  `BroadcastMessage`), in every mode.
- **The sender allow-list is off unless configured** (MAR-89). With no `allowed-senders` file in
  the state directory, every paired machine may send to every session. With one, only the machines
  it names may send, and a file that names none refuses everyone; the daemon rereads it every 2 s
  (`controls::run`) and `controls::sender_allowed` enforces it in `SendMessage` and
  `BroadcastMessage`. It matches the sender's `host` name, which the hook path takes from the
  machine's pairing (`attested_host`), so a paired machine can't send as another one.
- **The daemon host's own sessions are one principal.** A prompt-injected session on the host
  can act as another host session. Per-session tokens on the host would close it; not planned.
- **myko's loopback port can be taken before myko binds it** (it binds the port itself and says
  nothing); the TLS front waits for it to answer, but can't tell myko from a squatter. MAR-40.
- **A paired client's raw `Session` SET may blank its attested host** (not forge one); the
  command and hook paths fill it again on the next registration. Accepted.
- **TLS is terminated by a forwarder, not by myko.** The forwarded connection to myko is plain, on
  loopback. Anyone with loopback access to the host is already inside the local trust boundary.
- **The local token is a loopback trust boundary.** Its file is owner-only; a shared host where
  another account can read the operator's config directory has no defence here.
- **An accepted hook request leaves no line unless it adds a session**, on 6156 or through the
  front on 6155 (MAR-122). Hook requests come with every tool call, so they aren't logged one by
  one; a refused one is (an `Origin`, a 401, a failed TLS handshake), and so is one that registers a
  new session (MAR-127, above). In plain mode, with no tokens, a device that reached either port
  could post hooks for a session it had already registered, unrecorded. Through a front, the hook
  listener takes the client's address from the front's `X-Marshal-Peer`, believed only from
  loopback (MAR-133); the token is what it checks.
- **A client's bearer stays off the wire in clear.** The shim, `marshal-launch` and (through
  `marshal-tls`) Rally send this machine's token (`MARSHAL_TOKEN`, the pairing's, or the host's
  `local-token`) only over TLS or to a loopback address: on myko's WebSocket since MAR-158 (before,
  the shim's and the launcher's set it on any `ws://`), and on the hooks since MAR-81. A plain
  daemon elsewhere checks no token, and a host that ever ran `--tls` keeps a `local-token` that
  would otherwise cross the network in clear to it.
- **In plain mode, a client may write or delete any Session row, and nothing records it.** A raw
  `Session` SET or DEL from a client, or myko's generated `DeleteSession`/`DeleteSessions`, can
  replace or remove another session's row, and none of them passes the Session write lock
  (MAR-136). Every current client (the shim, the web console since MAR-143, the plugins since
  MAR-142) registers and leaves through locked commands, and sends a raw event or `DeleteSession`
  only to a daemon that lacks them; v0.60.2's plugins and an older console bundle still send raw
  events.
  It isn't refused because those clients would stop working. It isn't logged because myko asks an
  authorizer only when an auth provider is installed, and plain mode has none. Installing one to
  log would admit every plain connection as the same anonymous caller, with no peer, which can't
  tell one writer from another, and it would change the plain daemon's admission. Under pairing,
  `SessionBinding` refuses every raw Session SET and DEL outright, the holder's own included
  (MAR-147), with a journal line naming the command to use, and refuses the deletes for a session
  the principal doesn't hold (MAR-141). A refused raw event gets no reply from myko, so the client
  doesn't see it; the journal is where it shows. Every refused write to a session the principal
  doesn't hold (a setter, a leave or delete, `asSession`, a register of another's id, or a
  `Message`, `MessageRead`, `RoomMember` or `WakeWatcher` naming it) is a journal line saying who
  tried, what and on which session, without naming the holder: one per principal a minute, the next
  counting those left out (MAR-155). Both kinds also reach the roster (MAR-160): a daemon-owned
  `Refusal` row per principal and kind, with this hour's count and fixed advice, which
  `marshal-shim roster` lists as `refused_last_hour` and the TUI notes in its header, so an old
  client that doesn't appear says why where its operator looks. An empty list means none, or a
  daemon too old to say: a daemon from before MAR-160 answers the query empty (MAR-163). A row
  names the principal only as the daemon does (a pairing name, `this host`, or `unpaired` for a
  caller with none), never by anything the caller sent, and carries no session id. At most 1024 rows, each gone an hour after its
  last refusal; a restart may forget them. Plain mode refuses nothing, so it has none.
- **Run, and not yet run, outside loopback tests.** Run on scratch (12-18): pairing, hooks through
  the front, wakes, a daemon restart and a revoke between two network namespaces joined by a veth
  pair. That covers a paired machine over a real non-loopback link, an IPv6-only link (the
  journal names the v6 peer, MAR-133), and a restart with the store in Postgres (pairings,
  sessions and stored mail survive). The restart run also showed MAR-83's gap above in action: a
  host session posing as a parked remote session before that session's first hook was accepted,
  and the owner's own hook was then refused. Not yet run: macOS, a Windows run of TLS or
  pairing, a real Claude Code (the rehearsals use a stand-in that runs the same shim and hooks),
  or on Murph with a real paired machine.
