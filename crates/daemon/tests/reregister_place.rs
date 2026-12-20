//! MAR-164: a registration never takes a session's place backwards. The
//! agent's hooks write its `cwd` as it moves, and the shim follows on its
//! next tick (MAR-153). rugged-gull restarted the MCP shim under a running
//! agent (as Claude Code does on a crash or `/mcp` reconnect): the new shim
//! starts in the agent's launch directory and registered that, the launch
//! project and room, until the next hook plus a tick. The same happened to a
//! re-send between a hook's move and the shim's tick.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use hyphae::{Gettable, Materialize};
use marshal_entities::{
    RegisterSession, Session, SessionId, SetSessionGitBranch, SetSessionProject,
};
use myko::{
    command::{CommandContext, CommandHandler},
    core::item::Eventable,
    request::RequestContext,
    server::{MykoServerContext, Persister},
};
use myko_server::{BlackholePersister, MykoServer};
use uuid::Uuid;

const SID: &str = "77777777-0000-4000-8000-000000000164";
const AGENT: i64 = 4242;

/// Raw HTTP/1.1 POST (the listener replies `Connection: close`); returns the
/// response body.
fn http_post(addr: SocketAddr, target: &str, body: &str) -> String {
    let mut s = TcpStream::connect(addr).expect("connect hook listener");
    let req = format!(
        "POST {target} HTTP/1.1\r\nHost: x\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    s.write_all(req.as_bytes()).expect("write request");
    let mut resp = String::new();
    s.read_to_string(&mut resp).expect("read response");
    resp.split_once("\r\n\r\n")
        .map(|(_, b)| b)
        .unwrap_or("")
        .to_string()
}

fn wait_listening(addr: SocketAddr) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if TcpStream::connect(addr).is_ok() {
            return;
        }
        thread::sleep(Duration::from_millis(25));
    }
    panic!("hook listener never came up on {addr}");
}

fn start() -> (MykoServerContext, SocketAddr) {
    marshal_entities::link();
    daemon::link();
    let blackhole: Arc<dyn Persister> = Arc::new(BlackholePersister);
    let server = MykoServer::builder()
        .with_default_persister(blackhole)
        .build();
    let ctx = server.ctx();
    Box::leak(Box::new(server));
    let std_listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind hook listener");
    std_listener.set_nonblocking(true).unwrap();
    let addr: SocketAddr = std_listener.local_addr().unwrap();
    let listener_ctx = ctx.clone();
    thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("rt");
        rt.block_on(async move {
            let listener = tokio::net::TcpListener::from_std(std_listener).expect("hook listener");
            let (_running, stopping) = tokio::sync::watch::channel(false);
            let _ = daemon::http_listener::serve_until(listener, Arc::new(listener_ctx), stopping)
                .await;
        });
    });
    wait_listening(addr);
    (ctx, addr)
}

/// The row a shim registers: its process cwd and what it resolved there.
fn shim_row(cwd: &str, project: &str, branch: &str, agent_pid: Option<i64>) -> Session {
    serde_json::from_value(serde_json::json!({
        "id": SID, "pid": 1, "cwd": cwd, "connectedAt": 100,
        "project": project, "gitBranch": branch, "agentPid": agent_pid,
    }))
    .expect("a shim's Session")
}

/// A command from a connection of its own, as each shim process has.
fn conn(ctx: &MykoServerContext, command: &str) -> CommandContext {
    let req = RequestContext::new(
        Arc::<str>::from(Uuid::new_v4().to_string().as_str()),
        Some(Arc::<str>::from(Uuid::new_v4().to_string().as_str())),
        vec![Arc::<str>::from("test")],
        Uuid::new_v4(),
        chrono::Utc::now().to_rfc3339(),
    );
    CommandContext::new(
        Arc::<str>::from(command),
        Arc::new(req),
        Arc::new(ctx.clone()),
    )
}

fn register(ctx: &MykoServerContext, s: Session) {
    RegisterSession { session: s }
        .execute(conn(ctx, "RegisterSession"))
        .expect("register");
}

/// The shim's tick after it follows a move: project and branch (MAR-153).
fn follow(ctx: &MykoServerContext, project: &str, branch: &str) {
    SetSessionProject {
        id: SessionId(Arc::from(SID)),
        project: Some(Arc::from(project)),
    }
    .execute(conn(ctx, "SetSessionProject"))
    .expect("set project");
    SetSessionGitBranch {
        id: SessionId(Arc::from(SID)),
        git_branch: Some(Arc::from(branch)),
    }
    .execute(conn(ctx, "SetSessionGitBranch"))
    .expect("set branch");
}

fn hook_moves_to(addr: SocketAddr, cwd: &str) {
    http_post(
        addr,
        "/hook/prompt-submit",
        &serde_json::json!({"session_id": SID, "cwd": cwd}).to_string(),
    );
}

/// The row's (cwd, project, branch).
fn place(ctx: &MykoServerContext) -> (String, Option<String>, Option<String>) {
    let row = ctx
        .registry
        .get(Session::ENTITY_NAME_STATIC)
        .expect("sessions")
        .entries()
        .materialize()
        .get()
        .into_iter()
        .filter_map(|(_, item)| myko::utils::downcast_item::<Session>(&item))
        .find(|s| s.id.0.as_ref() == SID)
        .expect("the row");
    (row.cwd.clone(), row.project.clone(), row.git_branch.clone())
}

fn at(cwd: &str, project: &str, branch: &str) -> (String, Option<String>, Option<String>) {
    (cwd.into(), Some(project.into()), Some(branch.into()))
}

#[test]
fn a_new_shim_under_the_same_agent_keeps_the_place_it_moved_to() {
    let (ctx, addr) = start();
    register(&ctx, shim_row("/w/alpha", "alpha", "main", Some(AGENT)));
    hook_moves_to(addr, "/w/beta/sub");
    follow(&ctx, "beta", "feature-b");
    assert_eq!(place(&ctx), at("/w/beta/sub", "beta", "feature-b"));

    // Claude Code restarts its MCP server: a new shim, in the launch
    // directory, under the same agent. It mustn't bring alpha back.
    register(&ctx, shim_row("/w/alpha", "alpha", "main", Some(AGENT)));
    assert_eq!(
        place(&ctx),
        at("/w/beta/sub", "beta", "feature-b"),
        "after a new shim"
    );

    // A re-send between a hook's move and the shim's tick: the hook's cwd
    // stands, so the shim's next tick sees the move and follows it.
    hook_moves_to(addr, "/w/gamma");
    register(
        &ctx,
        shim_row("/w/beta/sub", "beta", "feature-b", Some(AGENT)),
    );
    assert_eq!(place(&ctx).0, "/w/gamma", "after a re-send in the window");
    follow(&ctx, "gamma", "main");
    assert_eq!(place(&ctx), at("/w/gamma", "gamma", "main"));

    // Where the shim and the row agree, the shim's project and branch win.
    register(&ctx, shim_row("/w/gamma", "gamma", "fix-g", Some(AGENT)));
    assert_eq!(place(&ctx), at("/w/gamma", "gamma", "fix-g"));
}

#[test]
fn a_new_agent_process_brings_its_own_place() {
    let (ctx, addr) = start();
    register(&ctx, shim_row("/w/alpha", "alpha", "main", Some(AGENT)));
    hook_moves_to(addr, "/w/beta");
    follow(&ctx, "beta", "feature-b");
    // `claude --continue` from another folder: the same session id, a new
    // agent process, and its registration is where it is now.
    register(&ctx, shim_row("/w/delta", "delta", "main", Some(AGENT + 1)));
    assert_eq!(place(&ctx), at("/w/delta", "delta", "main"));
    // A shim that declares no agent pid (before MAR-150) is taken at its word.
    register(&ctx, shim_row("/w/epsilon", "epsilon", "main", None));
    assert_eq!(place(&ctx), at("/w/epsilon", "epsilon", "main"));
}
