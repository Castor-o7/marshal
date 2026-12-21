//! The shim's side of opt-in TLS (MAR-23) and its bearer (MAR-24). The pin,
//! the bearer and the pinned loopback tunnel are `marshal-tls`'s (MAR-158),
//! shared with marshal-launch and Rally; this module reads them through the
//! shim's config directories (so its tests never see a real config) and adds
//! what only the shim does: `pair`, `unpair`, and pinned HTTPS for the hooks.
//!
//! - myko's client can't be handed a certificate verifier, so a `wss://`
//!   daemon address is served through a loopback tunnel: [`connect`]
//!   dials the plain `ws://` address of its local end.
//! - The hook subcommands speak blocking HTTP, so [`connect_https`] wraps
//!   their TCP stream in pinned TLS directly.
//!
//! A plain `ws://` address never reaches any of this.

use std::io;
use std::net::TcpStream;

pub use marshal_tls::{HttpsStream, PAIRING_FILE, PIN_ENV, PIN_FILE, install_provider};

/// Where the shim reads the pin, the pairing and the tokens: its own rules
/// for variables and config directories, the latter kept to the temp dir
/// under `MARSHAL_TEST`.
fn sources() -> marshal_tls::Sources<'static> {
    marshal_tls::Sources {
        env: &crate::address_env,
        files: &crate::config_file_candidates,
    }
}

/// The pin, if one is set: 64 hex characters, lowercased.
pub fn pin() -> Option<String> {
    match marshal_tls::pin(&sources()) {
        Ok(pin) => pin.map(|pin| pin.value),
        Err(e) => {
            log::error!("[marshal-shim] {e}");
            None
        }
    }
}

/// This machine's pairing, if `marshal-shim pair` made one.
pub fn load_pairing() -> Option<marshal_entities::pairing::Pairing> {
    crate::config_file_candidates(PAIRING_FILE)
        .into_iter()
        .find_map(|path| {
            let code = std::fs::read_to_string(&path).ok()?;
            match marshal_entities::pairing::Pairing::from_code(&code) {
                Ok(pairing) => Some(pairing),
                Err(e) => {
                    log::warn!("[marshal-shim] ignoring {}: {e}", path.display());
                    None
                }
            }
        })
}

/// The hook listener's base URL from this machine's pairing, if it has one:
/// `https://<hooks>`, since a paired daemon serves its hooks over TLS.
pub fn paired_hook_base() -> Option<String> {
    load_pairing().map(|p| format!("https://{}", p.hooks))
}

/// The bearer this shim presents to a `--tls` daemon: `MARSHAL_TOKEN`, else
/// the pairing's token, else the daemon host's local token (same host, same
/// user). `None` means it presents nothing, which a `--tls` daemon refuses
/// and a plain one never asks for.
pub fn bearer() -> Option<String> {
    marshal_tls::bearer(&sources())
}

/// Point `client` at `address`, through the TLS tunnel when it's `wss://`
/// with a pin, and give it this machine's bearer when there is one and the
/// connection keeps it off the wire: over TLS, or to this host (MAR-158,
/// the rule the hooks use).
pub fn connect(client: &myko::client::MykoClient, address: String) {
    let (dial, carries_bearer) = dial(address);
    client.set_address(Some(dial));
    if carries_bearer
        && let Some(token) = bearer()
        && let Err(e) = client.set_bearer_token(token)
    {
        log::warn!("[marshal-shim] can't set the bearer token: {e}");
    }
}

/// `marshal-shim pair <code>`: exchange the invite at the daemon's `/pair`,
/// pinned by the fingerprint in the code, and keep the pairing. Also writes
/// `daemon-address` and `tls-pin`, so every other command finds the daemon.
pub fn pair_with_code(code: &str) -> io::Result<String> {
    use marshal_entities::pairing::{Invite, Pairing};
    let invite =
        Invite::from_code(code).map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    let body = serde_json::json!({ "invite": invite.invite }).to_string();
    let reply = post_pinned(&invite.hooks, "/pair", &body, &invite.fingerprint)?;
    let token = serde_json::from_str::<serde_json::Value>(&reply)
        .ok()
        .and_then(|v| v.get("token").and_then(|t| t.as_str()).map(str::to_string))
        .ok_or_else(|| io::Error::other("the daemon's answer had no token"))?;
    let pairing = Pairing {
        address: invite.address.clone(),
        hooks: invite.hooks.clone(),
        fingerprint: invite.fingerprint.clone(),
        token,
        name: invite.name.clone(),
    };
    let path = save_config(PAIRING_FILE, &format!("{}\n", pairing.to_code()), true)?;
    save_config(
        "daemon-address",
        &format!("wss://{}\n", invite.address),
        false,
    )?;
    save_config(PIN_FILE, &format!("{}\n", invite.fingerprint), false)?;
    Ok(format!("{} (kept in {})", pairing.masked(), path.display()))
}

/// Remove this machine's pairing and what `pair` wrote with it. Returns
/// whether there was one.
pub fn remove_pairing() -> io::Result<bool> {
    let mut removed = false;
    for name in [PAIRING_FILE, PIN_FILE, "daemon-address"] {
        for path in crate::config_file_candidates(name) {
            match std::fs::remove_file(&path) {
                Ok(()) => removed |= name == PAIRING_FILE,
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
        }
    }
    Ok(removed)
}

fn save_config(name: &str, contents: &str, private: bool) -> io::Result<std::path::PathBuf> {
    use std::io::Write as _;
    let path = crate::config_file_candidates(name)
        .into_iter()
        .next()
        .ok_or_else(|| io::Error::other("no config directory (is HOME set?)"))?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(if private { 0o600 } else { 0o644 });
    }
    #[cfg(not(unix))]
    let _ = private;
    options.open(&path)?.write_all(contents.as_bytes())?;
    Ok(path)
}

/// A blocking `POST path` to `authority` over TLS pinned by `pin`, with a
/// JSON body. Returns the reply's body on 2xx.
fn post_pinned(authority: &str, path: &str, body: &str, pin: &str) -> io::Result<String> {
    use std::io::Write as _;
    use std::net::ToSocketAddrs as _;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    let addrs: Vec<_> = authority.to_socket_addrs()?.collect();
    let tcp = crate::link::connect_any(addrs.as_slice(), deadline)
        .ok_or_else(|| io::Error::other(format!("can't reach the daemon at {authority}")))?;
    let mut stream = crate::link::Stream::Tls(Box::new(connect_https_pinned(tcp, pin)?));
    let request = format!(
        "POST {path} HTTP/1.1\r\nHost: {authority}\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.set_write_timeout(Some(std::time::Duration::from_secs(10)))?;
    stream.write_all(request.as_bytes())?;
    match crate::link::read_reply(&mut stream, deadline) {
        Ok(reply) => Ok(reply.body),
        Err(crate::link::PostFailure::Status(401)) => Err(io::Error::other(
            "the daemon refused the code: unknown, already used, or expired",
        )),
        Err(crate::link::PostFailure::Status(404)) => Err(io::Error::other(
            "the daemon isn't running with --tls, so it has no pairing",
        )),
        Err(crate::link::PostFailure::Status(status)) => {
            Err(io::Error::other(format!("the daemon answered {status}")))
        }
        Err(crate::link::PostFailure::Unreachable) => {
            Err(io::Error::other("no usable answer from the daemon"))
        }
    }
}

/// The address myko's client should dial for `address`, and whether that
/// connection may carry the bearer. A plain address comes back as it is. A
/// `wss://` one, with a pin set, comes back as the `ws://` address of a
/// loopback tunnel to it. Without a pin it comes back unchanged: that's a TLS
/// proxy with a certificate the system trusts, as before MAR-23 (and a
/// `--tls` daemon's self-signed certificate is refused, as it should be).
fn dial(address: String) -> (String, bool) {
    match marshal_tls::dial(&address, &sources()) {
        Ok(dial @ marshal_tls::Dial::NoPin(_)) => {
            log::debug!(
                "[marshal-shim] {address}: no {PIN_ENV} or {PIN_FILE}, so TLS is left to the \
                 system's certificates"
            );
            (dial.address().to_string(), dial.carries_bearer())
        }
        Ok(dial) => (dial.address().to_string(), dial.carries_bearer()),
        Err(e) => {
            log::error!("[marshal-shim] {e}");
            let carries = marshal_tls::is_loopback_address(&address);
            (address, carries)
        }
    }
}

/// Wrap `tcp` in pinned TLS and complete the handshake. Fails at once when no
/// pin is set, and with the certificate error when the pin doesn't match.
pub fn connect_https(tcp: TcpStream) -> io::Result<HttpsStream> {
    let pin = pin().ok_or_else(|| {
        io::Error::other(format!(
            "an https:// hook address needs the daemon's TLS fingerprint in {PIN_ENV} or {PIN_FILE}"
        ))
    })?;
    connect_https_pinned(tcp, &pin)
}

/// [`connect_https`] with the pin given.
pub fn connect_https_pinned(tcp: TcpStream, pin: &str) -> io::Result<HttpsStream> {
    marshal_tls::connect_https_pinned(tcp, pin)
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine as _;

    #[test]
    fn a_plain_address_is_left_alone() {
        assert_eq!(
            dial("ws://127.0.0.1:6155".into()),
            ("ws://127.0.0.1:6155".to_string(), true)
        );
    }

    /// marshal-tls reads a pairing code itself, so it needn't depend on
    /// marshal-entities; it must read every code entities writes.
    #[test]
    fn marshal_tls_reads_the_pairing_codes_entities_writes() {
        let pairing = marshal_entities::pairing::Pairing {
            address: "[fd77::1]:6155".into(),
            hooks: "[fd77::1]:6157".into(),
            fingerprint: "AB".repeat(32),
            token: "a-token".into(),
            name: "a1".into(),
        };
        let read = marshal_tls::Pairing::from_code(&pairing.to_code()).unwrap();
        assert_eq!(
            (
                read.address,
                read.hooks,
                read.fingerprint,
                read.token,
                read.name
            ),
            (
                pairing.address,
                pairing.hooks,
                pairing.fingerprint,
                pairing.token,
                pairing.name
            )
        );
        let garbled = format!(
            "marshal-pairing-v1:{}",
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode("{}")
        );
        assert!(marshal_entities::pairing::Pairing::from_code(&garbled).is_err());
        assert!(marshal_tls::Pairing::from_code(&garbled).is_err());
    }
}
