// MAR-142, against the real daemon: on a reconnect the plugin registers each
// session again. It used to re-SET its cached row raw, which replaced the
// daemon's row whole and wiped the fields the daemon writes itself
// (`currentTaskAt` here; `lastHeardAt` the same way). Through RegisterSession,
// the daemon keeps them.
import { expect, test } from "bun:test";
import { createServer, connect, type Server, type Socket } from "node:net";
import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { MarshalDaemon } from "../src/daemon.ts";

async function freePort(): Promise<number> {
  const server = createServer();
  return new Promise((resolve, reject) => {
    server.once("error", reject);
    server.listen(0, "127.0.0.1", () => {
      const address = server.address();
      if (!address || typeof address === "string") throw new Error("expected TCP address");
      server.close(() => resolve(address.port));
    });
  });
}

async function until(what: string, predicate: () => boolean | Promise<boolean>, ms = 10_000): Promise<void> {
  const deadline = Date.now() + ms;
  while (!(await predicate())) {
    if (Date.now() > deadline) throw new Error(`timed out waiting for ${what}`);
    await Bun.sleep(50);
  }
}

/** A TCP proxy in front of the daemon that can drop every connection through
 *  it, and refuse new ones, until it's opened again. */
class Cuttable {
  private server: Server | null = null;
  private readonly sockets = new Set<Socket>();
  constructor(readonly port: number, private readonly upstream: number) {}

  open(): Promise<void> {
    const server = createServer((client) => {
      const up = connect(this.upstream, "127.0.0.1");
      for (const s of [client, up]) {
        this.sockets.add(s);
        s.on("close", () => this.sockets.delete(s));
        s.on("error", () => {});
      }
      client.pipe(up);
      up.pipe(client);
      client.on("close", () => up.destroy());
      up.on("close", () => client.destroy());
    });
    this.server = server;
    return new Promise((resolve) => server.listen(this.port, "127.0.0.1", () => resolve()));
  }

  cut(): Promise<void> {
    const server = this.server;
    this.server = null;
    for (const s of this.sockets) s.destroy();
    return new Promise((resolve) => (server ? server.close(() => resolve()) : resolve()));
  }
}

test.skipIf(!process.env.MARSHAL_DAEMON_BIN)("a field the daemon writes survives a reconnect", async () => {
  const binary = process.env.MARSHAL_DAEMON_BIN;
  if (!binary) throw new Error("set MARSHAL_DAEMON_BIN to the built daemon");
  const state = mkdtempSync(join(tmpdir(), "marshal-prime_agent-reregister-"));
  const ws = await freePort();
  const http = await freePort();
  const env: Record<string, string | undefined> = { ...process.env };
  delete env.MYKO_POSTGRES_URL;
  const daemonProcess = Bun.spawn([binary], {
    env: { ...env, MARSHAL_BIND: `127.0.0.1:${ws}`, MARSHAL_HOOK_BIND: `127.0.0.1:${http}`, MARSHAL_STATE_DIR: state },
    stdout: "ignore",
    stderr: "inherit",
  });
  const proxy = new Cuttable(await freePort(), ws);
  await proxy.open();
  const identity = (operator: string) => ({ operator, host: { name: "reregister-test", os: "linux", arch: "x64" } });
  // The plugin, through the proxy that drops it; an observer straight to the daemon.
  const plugin = new MarshalDaemon({ address: `ws://127.0.0.1:${proxy.port}`, cwd: state, identity: identity("plugin") });
  const observer = new MarshalDaemon({ address: `ws://127.0.0.1:${ws}`, cwd: state, identity: identity("observer") });
  const S = "ses_prime_agent_reregister";
  type Row = { id: string; currentTask?: string; currentTaskAt?: number; clientId?: string };
  const row = (): Row | undefined =>
    ((observer as unknown as { roster: Row[] }).roster ?? []).find((item) => item.id === S);

  try {
    plugin.start();
    observer.start();
    await until("both to connect", () => plugin.isConnected() && observer.isConnected());
    plugin.registerSession(S);
    await until("the row", () => row() !== undefined);
    await plugin.setStatus(S, "fixing MAR-142");
    await until("the daemon's stamp", () => typeof row()?.currentTaskAt === "number");
    const stamped = row()!.currentTaskAt;
    const firstClient = row()!.clientId;

    await proxy.cut();
    await until("the plugin to see the drop", () => !plugin.isConnected());
    await proxy.open();
    await until("the plugin to reconnect", () => plugin.isConnected());
    // Registered again: the row is bound to the new connection.
    await until("the row to be registered again", () => row()?.clientId !== undefined && row()?.clientId !== firstClient);
    await Bun.sleep(300);

    expect(row()?.currentTask).toBe("fixing MAR-142");
    expect(row()?.currentTaskAt).toBe(stamped);

    // Leaving goes through LeaveSession (MAR-143), after the registration.
    plugin.deregisterSession(S);
    await until("the row to leave", () => row() === undefined);
  } finally {
    await plugin.stop();
    await observer.stop();
    await proxy.cut();
    daemonProcess.kill();
    await daemonProcess.exited;
    rmSync(state, { recursive: true, force: true });
  }
}, 30_000);
