//! `marshal-roster`: print the roster as JSON for other programs, then exit.
//!
//! The same read as Castor's `marshal-shim roster`, as its own binary so it can
//! sit beside an upstream `marshal-shim` that lacks the subcommand. It only
//! subscribes to queries and registers no session (see `roster_read`).

mod roster_read;

use anyhow::{Context, Result};

const DEFAULT_DAEMON_ADDRESS: &str = "ws://localhost:6155";

/// The daemon address, in `marshal-shim`'s order (first match wins): the
/// per-user `marshal/daemon-address` file, `MARSHAL_DAEMON_ADDRESS`, the legacy
/// `MYKO_ADDRESS`, then the localhost default.
pub(crate) fn daemon_address() -> String {
    address_file()
        .or_else(|| std::env::var("MARSHAL_DAEMON_ADDRESS").ok())
        .or_else(|| std::env::var("MYKO_ADDRESS").ok())
        .unwrap_or_else(|| DEFAULT_DAEMON_ADDRESS.to_string())
}

fn address_file() -> Option<String> {
    let mut dirs = Vec::new();
    if cfg!(windows) {
        dirs.extend(std::env::var_os("APPDATA"));
        dirs.extend(std::env::var_os("PROGRAMDATA"));
    } else {
        dirs.extend(std::env::var_os("XDG_CONFIG_HOME"));
        dirs.extend(std::env::var_os("HOME").map(|h| std::path::Path::new(&h).join(".config").into_os_string()));
    }
    dirs.into_iter().find_map(|d| {
        let text = std::fs::read_to_string(std::path::Path::new(&d).join("marshal").join("daemon-address")).ok()?;
        let line = text.lines().next().unwrap_or("").trim();
        (!line.is_empty()).then(|| line.to_string())
    })
}

fn main() -> Result<()> {
    let mut argv = std::env::args().skip(1);
    match argv.next().as_deref() {
        // `roster` too: rally and the YGG helper run `<command> roster`, as they
        // did with Castor's `marshal-shim roster`.
        None | Some("roster") => {}
        Some("-V" | "--version") => {
            println!("marshal-roster {}", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        Some("-h" | "--help") => {
            println!(
                "marshal-roster {}\nPrints the Marshal roster as JSON and exits. Registers no session.\n\n\
                 Daemon address, first match wins: the marshal/daemon-address file in the\n\
                 per-user config directory, then MARSHAL_DAEMON_ADDRESS, then MYKO_ADDRESS,\n\
                 then ws://localhost:6155.",
                env!("CARGO_PKG_VERSION")
            );
            return Ok(());
        }
        Some(other) => anyhow::bail!("unknown argument: {other} (try 'marshal-roster --help')"),
    }
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("building tokio runtime")?
        .block_on(roster_read::run())
}
