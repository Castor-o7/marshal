//! Shared by every shim integration test (MAR-56): a shim a test starts never
//! reads or writes the operator's real config dir, and never reaches the
//! default `localhost:6155`/`:6156`, which on a developer's machine is often a
//! live daemon.
//!
//! [`shim`] gives a command that already has a temp `HOME` and config dir,
//! `MARSHAL_TEST=1` (so the shim itself refuses the default address), and an
//! address that never resolves. A test that has its own daemon or home sets
//! them after this, and its settings win.
#![allow(dead_code)]

use std::path::Path;
use std::process::Command;
use std::sync::OnceLock;

pub const SHIM: &str = env!("CARGO_BIN_EXE_marshal-shim");

/// A daemon address that can't reach anything: `.invalid` never resolves
/// (RFC 6761). It stands in until a test names its own daemon.
pub const NO_DAEMON: &str = "ws://marshal-test.invalid:1";

/// One temp home for the shims in this test binary that don't need their own.
/// It lives for the whole run.
pub fn shared_home() -> &'static Path {
    static HOME: OnceLock<tempfile::TempDir> = OnceLock::new();
    HOME.get_or_init(|| {
        tempfile::Builder::new()
            .prefix("marshal-shim-test-")
            .tempdir()
            .expect("temp home for shim tests")
    })
    .path()
}

/// Point `cmd` at `home` and away from any live daemon.
pub fn isolate<'a>(cmd: &'a mut Command, home: &Path) -> &'a mut Command {
    cmd.env("MARSHAL_TEST", "1")
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("XDG_CONFIG_HOME", home.join("config"))
        .env("APPDATA", home.join("appdata"))
        .env("MARSHAL_DAEMON_ADDRESS", NO_DAEMON)
        .env_remove("MYKO_ADDRESS")
        .env_remove("MARSHAL_BASE_URL")
}

/// A `marshal-shim` command isolated in `home`.
pub fn shim(home: &Path) -> Command {
    let mut cmd = Command::new(SHIM);
    isolate(&mut cmd, home);
    cmd
}

/// The `marshal-daemon` built beside the shim under test, for the tests that
/// run a real one, or `None` (the test skips) when it isn't built.
///
/// Running only the shim's tests doesn't rebuild the daemon, so the binary
/// there can be from an older tree, and a test then fails far from the cause
/// (on 12-18 a pre-MAR-127 daemon failed pairing_e2e on a missing journal
/// line). So a daemon binary older than any source it's built from fails here,
/// up front, saying so.
pub fn daemon_bin() -> Option<std::path::PathBuf> {
    let bin =
        Path::new(SHIM).with_file_name(format!("marshal-daemon{}", std::env::consts::EXE_SUFFIX));
    let Ok(built) = std::fs::metadata(&bin).and_then(|m| m.modified()) else {
        eprintln!(
            "skipped: {} isn't built (run the workspace tests)",
            bin.display()
        );
        return None;
    };
    if let Some((source, changed)) = newest_daemon_source()
        && changed > built
    {
        panic!(
            "{} is older than {}, which it's built from: it's a stale daemon, and tests \
             against it fail for reasons that aren't theirs. Build it first: \
             `cargo build -p marshal-daemon` (or run the workspace tests).",
            bin.display(),
            source.display()
        );
    }
    Some(bin)
}

/// The most recently changed file the daemon binary is built from: the daemon
/// and entities crates, and the workspace's manifest and lock file.
fn newest_daemon_source() -> Option<(std::path::PathBuf, std::time::SystemTime)> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut newest: Option<(std::path::PathBuf, std::time::SystemTime)> = None;
    let mut consider = |path: std::path::PathBuf| {
        if let Ok(changed) = std::fs::metadata(&path).and_then(|m| m.modified())
            && newest.as_ref().is_none_or(|(_, n)| changed > *n)
        {
            newest = Some((path, changed));
        }
    };
    consider(root.join("Cargo.toml"));
    consider(root.join("Cargo.lock"));
    let mut dirs = vec![root.join("crates/daemon"), root.join("crates/entities")];
    while let Some(dir) = dirs.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            match entry.file_type() {
                // Tests and benches aren't in the binary.
                Ok(t) if t.is_dir() => {
                    if !matches!(
                        path.file_name().and_then(|n| n.to_str()),
                        Some("tests" | "benches" | "target")
                    ) {
                        dirs.push(path);
                    }
                }
                Ok(t) if t.is_file() => consider(path),
                _ => {}
            }
        }
    }
    newest
}
