//! `marshal-launch --version` prints the crate's release, as `marshal-daemon --version` does, so an
//! installed copy can say which release it is (0xF triage 18).

use std::process::Command;

#[test]
fn prints_its_version() {
    for flag in ["--version", "-V"] {
        let out = Command::new(env!("CARGO_BIN_EXE_marshal-launch"))
            .arg(flag)
            .output()
            .expect("run marshal-launch");
        assert!(out.status.success(), "{out:?}");
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            format!("marshal-launch {}\n", env!("CARGO_PKG_VERSION"))
        );
    }
}
