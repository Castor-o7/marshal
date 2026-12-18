// MarshalDaemon — the pi-side equivalent of the Rust marshal-shim's daemon
// wiring, built on the @myko/core TypeScript client (official myko protocol).
//
// Responsibilities (1:1 with the shim's main.rs, minus the Claude-specific
// session-id archaeology and the MCP stdio transport):
//   - hold one autoreconnecting WS to the marshal daemon,
//   - SET a `Session` roster row per live pi session and keep its liveness
//     fresh (5s cadence, like the shim's roster-publish loop),
//   - re-SET every tracked session on reconnect (the daemon's roster is
//     in-memory and lost on restart),
//   - run the write commands (send/broadcast/join/leave/status/ack) and the
//     per-turn inbox pull, all carrying `asSession` for caller identity,
//   - surface inbound `NotifyChannel` pushes to a callback (→ turn injection).

import { randomUUID } from "node:crypto";
import { ConnectionStatus, MykoClient } from "@myko/core";
import type { MEvent } from "@myko/core";

import {
  ackMessages,
  broadcastMessage,
  getAllSessions,
  getAllSessionNicknames,
  joinRoom,
  leaveRoom,
  NOTIFY_CHANNEL_COMMAND_ID,
  readMessages,
  sendMessage,
  setLastActivityAt,
  registerSessionCommand,
  leaveSessionCommand,
  isMissingCommand,
  setSessionStatus,
  type BroadcastMessageResult,
  type JoinRoomResult,
  type LeaveRoomResult,
  type MarshalCommand,
  type MarshalQuery,
  type MessageView,
  type NotifyChannelMeta,
  type ReadMessagesResult,
  type SendMessageResult,
  type SessionItem,
  type SessionNicknameItem,
} from "./entities.ts";
import type { Identity } from "./identity.ts";
import { InboxPuller, holdLeaseFromEnv, type InboxPull, type PushHold } from "./inbox-pull.ts";

const LIVENESS_INTERVAL_MS = 5_000;
const INBOX_PULL_LIMIT = 20;
// Marshal context enriches a turn but must never gate the harness itself. A
// disconnected Myko client keeps sendCommand pending while it reconnects, so
// bound the optional per-turn inbox read and fail open.
const INBOX_COMMAND_TIMEOUT_MS = 1_500;
const SOURCE_ID = "marshal-pi";

/** myko's CellServer serves its WebSocket at the `/myko` path. */
export function withMykoPath(addr: string): string {
  try {
    const u = new URL(addr);
    if (u.pathname === "" || u.pathname === "/") u.pathname = "/myko";
    return u.toString().replace(/\/$/, "");
  } catch {
    return /\/myko\/?$/.test(addr) ? addr : `${addr.replace(/\/+$/, "")}/myko`;
  }
}

export interface DaemonConfig {
  address: string;
  cwd: string;
  identity: Identity;
  log?: (msg: string) => void;
}

type NotifyHandler = (meta: NotifyChannelMeta) => void;

export class MarshalDaemon {
  private readonly client = new MykoClient();
  private readonly cfg: DaemonConfig;
  private readonly log: (msg: string) => void;

  private readonly sessions = new Map<string, SessionItem>();
  private readonly communicated = new Map<string, Set<string>>();
  private lastSessionId: string | undefined;

  private roster: SessionItem[] = [];
  private nicknames: SessionNicknameItem[] = [];

  private readonly inbox = new InboxPuller<MessageView>({
    read: (sessionId) => this.readUnread(sessionId),
    ack: async (sessionId, messageIds) => { await this.sendForInbox(ackMessages(sessionId, messageIds)); },
    render: (messages) => this.renderInbox(messages),
  }, { leaseMs: holdLeaseFromEnv() });
  private notifyHandler: NotifyHandler | null = null;
  private livenessTimer: ReturnType<typeof setInterval> | null = null;
  private started = false;
  private connected = false;
  private rosterChangedHandler: (() => void) | null = null;
  private connectionChangedHandler: ((connected: boolean) => void) | null = null;
  /** Whether a connection has been up before, so the next one is a reconnect. */
  private everConnected = false;
  private reconnectHandler: ((sessionIds: string[]) => void) | null = null;

  constructor(cfg: DaemonConfig) {
    this.cfg = cfg;
    this.log = cfg.log ?? (() => {});
  }

  // ── Public API ─────────────────────────────────────────────────────────

  start(): void {
    if (this.started) return;
    this.started = true;

    this.client.connectionStatus$.subscribe((status) => {
      if (status === ConnectionStatus.Connected) {
        this.connected = true;
        for (const item of this.sessions.values()) this.emitSet(item);
        // MAR-48 (from muster's MUS-90): mail sent while the connection was
        // down couldn't be pushed, since the daemon still had each session
        // bound to the old, dead client, and nothing offers it again. So a
        // reconnect asks each session to show what waited. The SETs above go
        // first on this socket, so anything sent after them is pushed live.
        if (this.everConnected) this.reconnectHandler?.([...this.sessions.keys()]);
        this.everConnected = true;
        this.connectionChangedHandler?.(true);
      } else if (status === ConnectionStatus.Disconnected) {
        this.connected = false;
        this.connectionChangedHandler?.(false);
      }
    });

    this.client.commandIncoming$.subscribe((msg) => {
      const data = (msg as { data?: { commandId?: string; command?: unknown } }).data;
      if (!data || data.commandId !== NOTIFY_CHANNEL_COMMAND_ID) return;
      const command = (data.command ?? {}) as { meta?: NotifyChannelMeta };
      this.notifyHandler?.(command.meta ?? {});
    });

    this.watch(getAllSessions()).subscribe((items) => {
      this.roster = items;
      this.rosterChangedHandler?.();
    });

    this.watch(getAllSessionNicknames()).subscribe((items) => {
      this.nicknames = items;
    });

    this.client.setAddress(withMykoPath(this.cfg.address));
  }

  stop(): Promise<void> {
    for (const item of this.sessions.values()) this.emitDel(item);
    const leaving = [...this.deleting];
    this.sessions.clear();
    if (this.livenessTimer) { clearInterval(this.livenessTimer); this.livenessTimer = null; }
    this.started = false;
    // MAR-142: the deletes are commands now. Let the daemon answer them (for
    // a second at most) before closing, so it isn't left writing its answers
    // to a closed socket, which it logs as an error.
    const answered = Promise.race([
      Promise.allSettled(leaving),
      new Promise((resolve) => setTimeout(resolve, 1000)),
    ]);
    return answered.then(() => {
      if (!this.started) this.client.disconnect();
    });
  }

  onNotify(handler: NotifyHandler): void { this.notifyHandler = handler; }
  onRosterChanged(handler: () => void): void { this.rosterChangedHandler = handler; }
  onConnectionChanged(handler: (connected: boolean) => void): void { this.connectionChangedHandler = handler; }
  /** Called on each reconnect, after the sessions are registered again, with
   *  their ids, so each can show the mail that waited out the drop (MAR-48). */
  onReconnect(handler: (sessionIds: string[]) => void): void { this.reconnectHandler = handler; }
  isConnected(): boolean { return this.connected; }

  // ── Session management ─────────────────────────────────────────────────

  registerSession(sessionId: string): void {
    this.lastSessionId = sessionId;
    const existing = this.sessions.get(sessionId);
    const now = Date.now() as unknown as bigint;
    const item: SessionItem = existing ?? {
      id: sessionId,
      pid: process.pid,
      cwd: this.cfg.cwd,
      connectedAt: now,
      agentId: this.cfg.identity.agentId,
      operator: this.cfg.identity.operator ?? null,
      host: this.cfg.identity.host ?? null,
      gitBranch: this.cfg.identity.gitBranch ?? null,
      project: this.cfg.identity.project ?? null,
      // Pi can render custom messages and start/steer turns through its
      // extension API, so identify the harness and advertise that capability.
      channelsEnabled: true,
      // The daemon leaves a pushed message unread until this extension acks
      // it, once pi has taken it, so a push pi fails to take reaches the next
      // turn's pull instead of being lost (MAR-10).
      acksPushes: true,
      kind: "pi",
    } as SessionItem;
    (item as any).lastActivityAt = now;
    this.sessions.set(sessionId, item);
    if (this.connected) this.emitSet(item);
    this.ensureLivenessTimer();
  }

  deregisterSession(sessionId: string): void {
    const item = this.sessions.get(sessionId);
    if (!item) return;
    this.sessions.delete(sessionId);
    this.emitDel(item);
    if (this.sessions.size === 0 && this.livenessTimer) {
      clearInterval(this.livenessTimer);
      this.livenessTimer = null;
    }
  }

  // ── Write tools ────────────────────────────────────────────────────────

  sendMessage(asSession: string, to: string, body: string, responseRequired = false): Promise<SendMessageResult> {
    this.recordCommunication(asSession, to);
    return this.send(sendMessage(asSession, to, body, responseRequired));
  }

  recordCommunication(sessionId: string, peerSessionId: string | undefined): void {
    if (!peerSessionId || peerSessionId === sessionId) return;
    const peers = this.communicated.get(sessionId) ?? new Set<string>();
    peers.add(peerSessionId);
    this.communicated.set(sessionId, peers);
  }

  broadcast(asSession: string, room: string, body: string, responseRequired = false): Promise<BroadcastMessageResult> {
    return this.send(broadcastMessage(asSession, room, body, responseRequired));
  }

  joinRoom(asSession: string, name: string, description?: string): Promise<JoinRoomResult> {
    return this.send(joinRoom(asSession, name, description));
  }

  leaveRoom(asSession: string, room: string): Promise<LeaveRoomResult> {
    return this.send(leaveRoom(asSession, room));
  }

  async setStatus(sessionId: string, text: string): Promise<void> {
    const item = this.sessions.get(sessionId);
    if (item) (item as any).currentTask = text;
    await this.send(setSessionStatus(sessionId, text));
  }

  // ── Reads ──────────────────────────────────────────────────────────────

  async roster_snapshot(): Promise<SessionItem[]> {
    if (this.roster.length > 0) return this.roster;
    return new Promise<SessionItem[]>((resolve) => {
      let done = false;
      const sub = this.watch(getAllSessions()).subscribe((items) => {
        if (done) return;
        done = true;
        resolve(items);
        queueMicrotask(() => sub.unsubscribe());
      });
    });
  }

  rosterSync(): SessionItem[] { return this.roster; }

  async readHistory(asSession: string, opts: { room?: string; since?: number; limit?: number }): Promise<MessageView[]> {
    const result = await this.send(readMessages({
      asSession,
      room: opts.room,
      inbox: opts.room ? false : true,
      sent: false,
      unread: false,
      since: opts.since === undefined ? undefined : BigInt(opts.since),
      limit: opts.limit ?? 50,
    }));
    const messages = result.messages ?? [];
    for (const m of messages) this.recordCommunication(asSession, m.fromSessionId);
    return messages;
  }

  async ackMessages(asSession: string, messageIds: string[]): Promise<number> {
    await this.send(ackMessages(asSession, messageIds));
    return messageIds.length;
  }

  formatMessageLine(m: MessageView): string {
    return `- [${m.messageId}] ${this.senderLabel(m.fromSessionId)} [response_required=${m.responseRequired ?? false}]: ${m.body}`;
  }

  /**
   * Read the unread inbox without acking it. Commit the pull once its text is
   * in the conversation, or release it if it never gets there, so a message is
   * never marked read without having been shown.
   */
  pullInbox(sessionId: string): Promise<InboxPull | null> {
    if (!this.connected) return Promise.resolve(null);
    return this.inbox.pull(sessionId).catch(() => null);
  }

  /** Hold one pushed message while pi takes it, so a turn's pull doesn't
   *  show it too. Null when a pull already holds it. */
  holdPush(sessionId: string, messageId: string): PushHold | null {
    return this.inbox.holdPush(sessionId, messageId);
  }

  nicknameFor(sessionId: string): string {
    return this.nicknames.find((n) => (n as any).id === sessionId)?.nickname ?? sessionId;
  }

  currentNickname(): string | undefined {
    const sid = this.lastSessionId ?? (this.sessions.keys().next().value as string | undefined);
    if (!sid) return undefined;
    return this.nicknameFor(sid);
  }

  // ── Internals ──────────────────────────────────────────────────────────

  private async readUnread(sessionId: string): Promise<MessageView[] | null> {
    let result: ReadMessagesResult | undefined;
    for (let attempt = 0; attempt < 3; attempt++) {
      try {
        result = await this.sendForInbox(readMessages({
          asSession: sessionId,
          toSession: sessionId,
          inbox: false,
          sent: false,
          unread: true,
          limit: INBOX_PULL_LIMIT,
        }));
      } catch {
        return null;
      }
      if (result.messages && result.messages.length > 0) break;
      if (attempt < 2) await new Promise((r) => setTimeout(r, 100 * (attempt + 1)));
    }
    return result?.messages?.length ? result.messages : null;
  }

  private renderInbox(messages: MessageView[]): string {
    if (messages.length === 1) {
      const m = messages[0];
      return `new message from ${this.senderLabel(m.fromSessionId)} [response_required=${m.responseRequired ?? false}]: ${m.body}`;
    }
    const lines = [`${messages.length} new messages from sibling agents:`];
    for (const m of messages) lines.push(`- ${this.senderLabel(m.fromSessionId)} [response_required=${m.responseRequired ?? false}]: ${m.body}`);
    return lines.join("\n");
  }

  private senderLabel(sessionId: string): string {
    const nick = this.nicknameFor(sessionId);
    const s = this.roster.find((r) => (r as any).id === sessionId);
    if (!s) return nick;
    const ctx = [s.operator, s.host?.name].filter(Boolean).join("@");
    return ctx ? `${nick} (${ctx})` : nick;
  }

  private ensureLivenessTimer(): void {
    if (this.livenessTimer) return;
    this.livenessTimer = setInterval(() => {
      const now = Date.now();
      for (const [id, item] of this.sessions) {
        (item as any).lastActivityAt = now;
        void this.send(setLastActivityAt(id, now)).catch(() => {});
      }
    }, LIVENESS_INTERVAL_MS);
    if (typeof (this.livenessTimer as any).unref === "function") {
      (this.livenessTimer as any).unref();
    }
  }

  /** Register `item` through the daemon's RegisterSession (MAR-142), which
   *  keeps the fields the daemon writes; a raw SET only for a daemon too old to
   *  have the command, as the Rust shim does (`emit_session_set`). */
  private emitSet(item: SessionItem): void {
    this.send(registerSessionCommand(item)).catch((error: unknown) => {
      if (isMissingCommand(error, "RegisterSession")) {
        // Still the row we hold: don't resurrect one deregistered meanwhile.
        if (this.sessions.get(item.id) === item) this.client.sendEvent(this.event(item, "SET"));
      } else {
        this.log(`registering ${item.id} failed: ${error instanceof Error ? error.message : String(error)}`);
      }
    });
  }

  /** Leave `item`'s row with LeaveSession (MAR-142, MAR-143), in order after
   *  any RegisterSession on this connection; a raw DEL for an old daemon. */
  private emitDel(item: SessionItem): Promise<unknown> {
    const deleting = this.send(leaveSessionCommand(item.id)).catch((error: unknown) => {
      if (isMissingCommand(error, "LeaveSession")) this.client.sendEvent(this.event(item, "DEL"));
    });
    this.deleting.add(deleting);
    void deleting.finally(() => this.deleting.delete(deleting));
    return deleting;
  }

  /** LeaveSession commands not yet answered, which `stop` waits for. */
  private readonly deleting = new Set<Promise<unknown>>();

  private event(item: SessionItem, changeType: "SET" | "DEL"): MEvent {
    return {
      item: item as unknown as Record<string, unknown>,
      changeType,
      itemType: "Session",
      createdAt: new Date().toISOString(),
      tx: randomUUID(),
      sourceId: SOURCE_ID,
    } as unknown as MEvent;
  }

  private send<R>(command: MarshalCommand<R>): Promise<R> {
    return this.client.sendCommand(command as never) as Promise<R>;
  }

  /** Bounded send for the optional inbox path: reject immediately if the WS is
   *  down, and otherwise time out rather than block a turn while the client
   *  reconnects. Interactive tools use the connection guard in index.ts. */
  private sendForInbox<R>(command: MarshalCommand<R>): Promise<R> {
    if (!this.connected) return Promise.reject(new Error("marshal is disconnected"));

    return new Promise<R>((resolve, reject) => {
      let settled = false;
      const timer = setTimeout(() => {
        if (settled) return;
        settled = true;
        reject(new Error(`marshal inbox command timed out after ${INBOX_COMMAND_TIMEOUT_MS}ms`));
      }, INBOX_COMMAND_TIMEOUT_MS);
      if (typeof (timer as any).unref === "function") (timer as any).unref();

      void this.send(command).then(
        (value) => {
          if (settled) return;
          settled = true;
          clearTimeout(timer);
          resolve(value);
        },
        (error: unknown) => {
          if (settled) return;
          settled = true;
          clearTimeout(timer);
          reject(error);
        },
      );
    });
  }

  private watch<I>(query: MarshalQuery<I>) {
    return this.client.watchQuery(query as never) as unknown as import("rxjs").Observable<I[]>;
  }
}
