//! A client's side of a Marshal daemon started with `--tls` (MAR-23, MAR-24),
//! shared by `marshal-shim`, `marshal-launch` and Rally's Marshal client
//! (MAR-158, RAL-252).
//!
//! A `--tls` daemon has a self-signed certificate, which a client pins by its
//! SHA-256 fingerprint, and it wants a bearer token on every connection. This
//! crate finds both the way the shim always has, and serves a `wss://` address
//! through a loopback tunnel that does the pinned TLS, because myko's client
//! can't be handed a certificate verifier:
//!
//! - **The pin:** `MARSHAL_TLS_PIN`, else the first line of `tls-pin`, else
//!   the fingerprint in this machine's `pairing`.
//! - **The bearer:** `MARSHAL_TOKEN`, else the pairing's token, else the
//!   daemon host's `local-token` (same host, same user).
//! - **The files** are in `marshal/` under `$XDG_CONFIG_HOME`, then
//!   `~/.config` (on Windows `%APPDATA%`, then `%PROGRAMDATA%`).
//!
//! It depends on neither myko nor `marshal-entities`, so a client on another
//! myko can use it: [`dial`] gives the address to hand myko's `set_address`,
//! and [`bearer`] the token for `set_bearer_token`.

use std::collections::HashMap;
use std::fmt;
use std::io;
use std::net::TcpStream;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{CryptoProvider, verify_tls12_signature, verify_tls13_signature};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, SignatureScheme};
use sha2::{Digest as _, Sha256};

/// The pin variable.
pub const PIN_ENV: &str = "MARSHAL_TLS_PIN";
/// The pin file, in the config directory.
pub const PIN_FILE: &str = "tls-pin";
/// The bearer token variable.
pub const TOKEN_ENV: &str = "MARSHAL_TOKEN";
/// This machine's pairing, as a code, in the config directory.
pub const PAIRING_FILE: &str = "pairing";
/// The daemon host's own token, written by the daemon to its config directory.
pub const LOCAL_TOKEN_FILE: &str = "local-token";

const PAIRING_PREFIX: &str = "marshal-pairing-v1:";

/// The SNI name sent. The certificate is pinned by fingerprint, so the name
/// is never checked; it matches the one the daemon puts in its certificate.
const SERVER_NAME: &str = "marshal-daemon";

/// Caps on each tunnel connection's dial and handshake, so a daemon that's
/// gone quiet doesn't hold a task forever.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// Where the pin, the pairing and the tokens are read from. [`Sources::system`]
/// is this process's environment and config directories; a caller with rules
/// of its own (the shim keeps its tests away from real config) passes its own.
pub struct Sources<'a> {
    /// A variable's value, trimmed, or `None` when it's unset or empty.
    pub env: &'a dyn Fn(&str) -> Option<String>,
    /// The paths a config file of this name is looked for at, in order.
    pub files: &'a dyn Fn(&str) -> Vec<PathBuf>,
}

impl Sources<'static> {
    /// This process's environment and the standard config directories.
    #[must_use]
    pub fn system() -> Self {
        Sources {
            env: &env_var,
            files: &config_candidates,
        }
    }
}

fn env_var(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

/// The paths `marshal/<name>` is looked for at: `$XDG_CONFIG_HOME`, then
/// `~/.config` (on Windows `%APPDATA%`, then `%PROGRAMDATA%`).
#[must_use]
pub fn config_candidates(name: &str) -> Vec<PathBuf> {
    let mut out = Vec::new();
    #[cfg(windows)]
    {
        for var in ["APPDATA", "PROGRAMDATA"] {
            if let Some(dir) = std::env::var_os(var).filter(|s| !s.is_empty()) {
                out.push(PathBuf::from(dir).join("marshal").join(name));
            }
        }
    }
    #[cfg(not(windows))]
    {
        if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME").filter(|s| !s.is_empty()) {
            out.push(PathBuf::from(xdg).join("marshal").join(name));
        }
        if let Some(home) = std::env::var_os("HOME").filter(|s| !s.is_empty()) {
            out.push(
                PathBuf::from(home)
                    .join(".config")
                    .join("marshal")
                    .join(name),
            );
        }
    }
    out
}

/// The first line of the first of `name`'s candidates that can be read.
fn first_line(sources: &Sources<'_>, name: &str) -> Option<(PathBuf, String)> {
    (sources.files)(name).into_iter().find_map(|path| {
        let text = std::fs::read_to_string(&path).ok()?;
        Some((path, text.lines().next().unwrap_or("").trim().to_string()))
    })
}

/// What a client needs from this machine's pairing (`marshal-shim pair`).
#[derive(Clone, PartialEq, Eq, serde::Deserialize)]
pub struct Pairing {
    /// The daemon's `host:port`.
    pub address: String,
    /// Its hook listener's `host:port`.
    pub hooks: String,
    /// The daemon certificate's fingerprint.
    pub fingerprint: String,
    /// The bearer token.
    pub token: String,
    /// The name this machine is paired under.
    #[serde(default)]
    pub name: String,
}

impl fmt::Debug for Pairing {
    // Never the token.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Pairing")
            .field("address", &self.address)
            .field("hooks", &self.hooks)
            .field("fingerprint", &self.fingerprint)
            .field("name", &self.name)
            .finish_non_exhaustive()
    }
}

impl Pairing {
    /// Read a pairing code (`marshal-pairing-v1:` and base64url JSON), as
    /// `marshal_entities::pairing::Pairing::from_code` does.
    pub fn from_code(code: &str) -> Result<Self, String> {
        let payload = code
            .trim()
            .strip_prefix(PAIRING_PREFIX)
            .ok_or("it isn't a pairing code")?;
        let json = URL_SAFE_NO_PAD
            .decode(payload)
            .map_err(|_| "it's a damaged pairing code")?;
        let pairing: Self =
            serde_json::from_slice(&json).map_err(|_| "it's a damaged pairing code")?;
        if pairing.address.is_empty()
            || pairing.hooks.is_empty()
            || pairing.token.is_empty()
            || valid_pin(&pairing.fingerprint).is_none()
        {
            return Err("it's a damaged pairing code".into());
        }
        Ok(pairing)
    }
}

/// This machine's pairing, if it has one. A file that isn't a pairing code is
/// said in the log and passed over.
#[must_use]
pub fn pairing(sources: &Sources<'_>) -> Option<Pairing> {
    (sources.files)(PAIRING_FILE).into_iter().find_map(|path| {
        let code = std::fs::read_to_string(&path).ok()?;
        match Pairing::from_code(&code) {
            Ok(pairing) => Some(pairing),
            Err(e) => {
                log::warn!("[marshal-tls] ignoring {}: {e}", path.display());
                None
            }
        }
    })
}

/// A pin, and where it came from (for messages).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pin {
    /// 64 lowercase hex characters.
    pub value: String,
    /// `MARSHAL_TLS_PIN`, a file's path, or `the pairing in <path>`.
    pub source: String,
}

/// Why no pin could be used.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PinError {
    /// One was set but isn't a fingerprint: where it came from.
    Invalid { source: String },
}

impl fmt::Display for PinError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PinError::Invalid { source } => {
                write!(f, "{source} isn't a 64-character hex fingerprint")
            }
        }
    }
}

impl std::error::Error for PinError {}

/// The pin: `MARSHAL_TLS_PIN`, else the first `tls-pin` that holds a
/// fingerprint, else the pairing's. `Ok(None)` when none is set. A variable
/// that isn't a fingerprint is an error (it overrides everything, so a typo
/// there mustn't be papered over); a file that isn't one is said in the log
/// and passed over, as the shim always has.
pub fn pin(sources: &Sources<'_>) -> Result<Option<Pin>, PinError> {
    if let Some(value) = (sources.env)(PIN_ENV) {
        return valid_pin(&value)
            .map(|value| {
                Some(Pin {
                    value,
                    source: PIN_ENV.into(),
                })
            })
            .ok_or(PinError::Invalid {
                source: PIN_ENV.into(),
            });
    }
    let from_file = (sources.files)(PIN_FILE).into_iter().find_map(|path| {
        let text = std::fs::read_to_string(&path).ok()?;
        let line = text.lines().next().unwrap_or("");
        let source = path.display().to_string();
        match valid_pin(line) {
            Some(value) => Some(Pin { value, source }),
            None => {
                log::error!("[marshal-tls] {}", PinError::Invalid { source });
                None
            }
        }
    });
    if from_file.is_some() {
        return Ok(from_file);
    }
    Ok((sources.files)(PAIRING_FILE).into_iter().find_map(|path| {
        let code = std::fs::read_to_string(&path).ok()?;
        let pairing = Pairing::from_code(&code).ok()?;
        Some(Pin {
            value: pairing.fingerprint.to_ascii_lowercase(),
            source: format!("the pairing in {}", path.display()),
        })
    }))
}

/// The bearer to present to a `--tls` daemon: `MARSHAL_TOKEN`, else the
/// pairing's token, else the daemon host's `local-token`. `None` means none,
/// which a `--tls` daemon refuses and a plain one never asks for.
#[must_use]
pub fn bearer(sources: &Sources<'_>) -> Option<String> {
    if let Some(token) = (sources.env)(TOKEN_ENV) {
        return Some(token);
    }
    if let Some(pairing) = pairing(sources) {
        return Some(pairing.token);
    }
    first_line(sources, LOCAL_TOKEN_FILE)
        .map(|(_, token)| token)
        .filter(|t| !t.is_empty())
}

/// A pin as given, if it's 64 hex characters: trimmed and lowercased.
#[must_use]
pub fn valid_pin(value: &str) -> Option<String> {
    let value = value.trim();
    (value.len() == 64 && value.bytes().all(|b| b.is_ascii_hexdigit()))
        .then(|| value.to_ascii_lowercase())
}

/// The lowercase hex SHA-256 of a certificate's DER: what a pin is.
#[must_use]
pub fn fingerprint(der: &[u8]) -> String {
    Sha256::digest(der)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Make ring the process's default rustls provider. A tree that also enables
/// aws-lc-rs (myko does) makes rustls's `builder()` panic unless one is
/// installed. The first call wins.
pub fn install_provider() {
    let _ = rustls::crypto::ring::default_provider().install_default();
}

/// A rustls client config that accepts exactly the certificate whose
/// fingerprint is `pin`.
pub fn client_config(pin: &str) -> io::Result<Arc<rustls::ClientConfig>> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let verifier = Arc::new(Pinned {
        pin: pin.to_ascii_lowercase(),
        provider: provider.clone(),
    });
    let config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(io::Error::other)?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_no_client_auth();
    Ok(Arc::new(config))
}

#[derive(Debug)]
struct Pinned {
    pin: String,
    provider: Arc<CryptoProvider>,
}

impl ServerCertVerifier for Pinned {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        if fingerprint(end_entity) == self.pin {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(rustls::Error::InvalidCertificate(
                rustls::CertificateError::ApplicationVerificationFailure,
            ))
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// The SNI name a client sends.
#[must_use]
pub fn server_name() -> ServerName<'static> {
    ServerName::try_from(SERVER_NAME).expect("valid DNS name")
}

/// What a handshake error means, in words: a wrong pin says so.
#[must_use]
pub fn handshake_failure(authority: &str, error: &io::Error) -> String {
    let wrong_pin = error
        .get_ref()
        .and_then(|e| e.downcast_ref::<rustls::Error>())
        .is_some_and(|e| {
            matches!(
                e,
                rustls::Error::InvalidCertificate(
                    rustls::CertificateError::ApplicationVerificationFailure
                )
            )
        });
    if wrong_pin {
        format!("the daemon at {authority} presented a certificate whose fingerprint isn't the pin")
    } else {
        format!("TLS to {authority} failed: {error}")
    }
}

/// Split `wss://host:port/path` into `host:port` and `/path`. The port
/// defaults to 443.
#[must_use]
pub fn split_wss(address: &str) -> Option<(String, String)> {
    let rest = address.strip_prefix("wss://")?;
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, ""),
    };
    if authority.is_empty() {
        return None;
    }
    let has_port = if authority.starts_with('[') {
        !authority.ends_with(']')
    } else {
        authority.contains(':')
    };
    let authority = if has_port {
        authority.to_string()
    } else {
        format!("{authority}:443")
    };
    Some((authority, path.to_string()))
}

/// What a client should dial for an address.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Dial {
    /// Not `wss://`: dial it as it is.
    Plain(String),
    /// `wss://` with a pin: the `ws://` address of the loopback tunnel.
    Tunnel(String),
    /// `wss://` with no pin set. A `--tls` daemon's certificate is
    /// self-signed, so dialled as it is, it's refused; the caller decides
    /// whether to try (a TLS proxy the system trusts) or to say so.
    NoPin(String),
}

impl Dial {
    /// The address to hand myko's client.
    #[must_use]
    pub fn address(&self) -> &str {
        match self {
            Dial::Plain(a) | Dial::Tunnel(a) | Dial::NoPin(a) => a,
        }
    }

    /// Whether this machine's bearer may go on this connection: only where it
    /// can't be read off the wire, over TLS (the tunnel, or `wss://` to a proxy)
    /// or to this host, as the shim's hooks already decide (MAR-81). A plain
    /// `ws://` daemon elsewhere checks no token, and a host that ever ran
    /// `--tls` has a `local-token` that mustn't cross the network in clear.
    #[must_use]
    pub fn carries_bearer(&self) -> bool {
        match self {
            Dial::Tunnel(_) | Dial::NoPin(_) => true,
            Dial::Plain(address) => is_loopback_address(address),
        }
    }
}

/// Whether a plain address (`ws://host:port/path`, or `host:port` with no
/// scheme) names this host: a loopback IP or `localhost`.
#[must_use]
pub fn is_loopback_address(address: &str) -> bool {
    let rest = address.split_once("://").map_or(address, |(_, rest)| rest);
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let authority = authority.rsplit('@').next().unwrap_or(authority);
    let host = if let Some(v6) = authority.strip_prefix('[') {
        v6.split(']').next().unwrap_or("")
    } else {
        authority.rsplit_once(':').map_or(authority, |(h, _)| h)
    };
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// Why an address can't be dialled.
#[derive(Debug)]
pub enum DialError {
    /// The pin set isn't a fingerprint.
    Pin(PinError),
    /// The tunnel couldn't start.
    Tunnel { authority: String, error: io::Error },
}

impl fmt::Display for DialError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DialError::Pin(e) => e.fmt(f),
            DialError::Tunnel { authority, error } => {
                write!(f, "can't start the TLS tunnel to {authority}: {error}")
            }
        }
    }
}

impl std::error::Error for DialError {}

/// The message for [`Dial::NoPin`]: where to put the fingerprint.
#[must_use]
pub fn no_pin_message(address: &str, sources: &Sources<'_>) -> String {
    let file = (sources.files)(PIN_FILE)
        .first()
        .map_or_else(|| PIN_FILE.to_string(), |p| p.display().to_string());
    format!("no TLS pin for {address}: set {PIN_ENV}, or put the daemon's fingerprint in {file}")
}

/// What to dial for `address`: as it is, or, for `wss://` with a pin, the
/// `ws://` address of a pinned loopback tunnel (started once per daemon and
/// pin, and kept for the process).
pub fn dial(address: &str, sources: &Sources<'_>) -> Result<Dial, DialError> {
    let Some((authority, path)) = split_wss(address) else {
        return Ok(Dial::Plain(address.to_string()));
    };
    let Some(pin) = pin(sources).map_err(DialError::Pin)? else {
        return Ok(Dial::NoPin(address.to_string()));
    };
    tunnel(&authority, &pin.value)
        .map(|port| Dial::Tunnel(format!("ws://127.0.0.1:{port}{path}")))
        .map_err(|error| DialError::Tunnel { authority, error })
}

/// The loopback port of the pinned tunnel to `authority`, started on first use.
pub fn tunnel(authority: &str, pin: &str) -> io::Result<u16> {
    static TUNNELS: OnceLock<Mutex<HashMap<(String, String), u16>>> = OnceLock::new();
    let mut tunnels = TUNNELS
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let key = (authority.to_string(), pin.to_ascii_lowercase());
    if let Some(port) = tunnels.get(&key) {
        return Ok(*port);
    }
    let port = start_tunnel(authority.to_string(), pin)?;
    tunnels.insert(key, port);
    Ok(port)
}

/// Bind a loopback port and carry each connection to it over pinned TLS to
/// `authority`, on a thread of its own so it doesn't depend on the caller's
/// runtime. Returns the local port.
fn start_tunnel(authority: String, pin: &str) -> io::Result<u16> {
    let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
    let port = listener.local_addr()?.port();
    listener.set_nonblocking(true)?;
    let connector = tokio_rustls::TlsConnector::from(client_config(pin)?);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    std::thread::Builder::new()
        .name("marshal-tls-tunnel".into())
        .spawn(move || {
            runtime.block_on(async move {
                let listener = match tokio::net::TcpListener::from_std(listener) {
                    Ok(listener) => listener,
                    Err(e) => {
                        log::error!("[marshal-tls] tunnel listener: {e}");
                        return;
                    }
                };
                loop {
                    let (mut local, _) = match listener.accept().await {
                        Ok(pair) => pair,
                        Err(e) => {
                            log::warn!("[marshal-tls] tunnel accept error: {e}");
                            tokio::time::sleep(Duration::from_millis(100)).await;
                            continue;
                        }
                    };
                    let (connector, authority) = (connector.clone(), authority.clone());
                    tokio::spawn(async move {
                        let connect = tokio::net::TcpStream::connect(&authority);
                        let tcp = match tokio::time::timeout(CONNECT_TIMEOUT, connect).await {
                            Ok(Ok(tcp)) => tcp,
                            Ok(Err(e)) => {
                                log::warn!("[marshal-tls] can't reach {authority}: {e}");
                                return;
                            }
                            Err(_) => {
                                log::warn!("[marshal-tls] can't reach {authority}: timed out");
                                return;
                            }
                        };
                        let _ = tcp.set_nodelay(true);
                        let handshake = connector.connect(server_name(), tcp);
                        let mut remote = match tokio::time::timeout(HANDSHAKE_TIMEOUT, handshake)
                            .await
                        {
                            Ok(Ok(tls)) => tls,
                            Ok(Err(e)) => {
                                log::warn!("[marshal-tls] {}", handshake_failure(&authority, &e));
                                return;
                            }
                            Err(_) => {
                                log::warn!("[marshal-tls] TLS to {authority} timed out");
                                return;
                            }
                        };
                        let _ = tokio::io::copy_bidirectional(&mut local, &mut remote).await;
                    });
                }
            });
        })?;
    Ok(port)
}

/// A blocking pinned TLS stream, for plain HTTP over TLS (the hooks, `/pair`).
pub type HttpsStream = rustls::StreamOwned<rustls::ClientConnection, TcpStream>;

/// Wrap `tcp` in TLS pinned to `pin` and complete the handshake, so a wrong
/// pin fails here with its reason. The caller sets its own timeouts after.
pub fn connect_https_pinned(tcp: TcpStream, pin: &str) -> io::Result<HttpsStream> {
    let connection = rustls::ClientConnection::new(client_config(pin)?, server_name())
        .map_err(io::Error::other)?;
    let mut stream = rustls::StreamOwned::new(connection, tcp);
    stream.sock.set_read_timeout(Some(HANDSHAKE_TIMEOUT))?;
    stream.sock.set_write_timeout(Some(HANDSHAKE_TIMEOUT))?;
    while stream.conn.is_handshaking() {
        stream.conn.complete_io(&mut stream.sock)?;
    }
    Ok(stream)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn files_in(dir: &Path) -> impl Fn(&str) -> Vec<PathBuf> + '_ {
        move |name| vec![dir.join("marshal").join(name)]
    }

    fn write(dir: &Path, name: &str, text: &str) {
        std::fs::create_dir_all(dir.join("marshal")).unwrap();
        std::fs::write(dir.join("marshal").join(name), text).unwrap();
    }

    fn code(fingerprint: &str, token: &str) -> String {
        let json = serde_json::json!({
            "address": "murph:6155", "hooks": "murph:6156",
            "fingerprint": fingerprint, "token": token, "name": "a1",
        });
        format!(
            "{PAIRING_PREFIX}{}",
            URL_SAFE_NO_PAD.encode(json.to_string())
        )
    }

    #[test]
    fn a_pin_is_64_hex_characters_in_any_case() {
        let pin = "AB".repeat(32);
        assert_eq!(valid_pin(&format!(" {pin}\n")), Some("ab".repeat(32)));
        assert_eq!(valid_pin(&"ab".repeat(31)), None);
        assert_eq!(valid_pin(&"zz".repeat(32)), None);
    }

    #[test]
    fn a_wss_address_splits_into_authority_and_path() {
        assert_eq!(
            split_wss("wss://murph:6155/myko"),
            Some(("murph:6155".into(), "/myko".into()))
        );
        assert_eq!(
            split_wss("wss://[::1]:6155"),
            Some(("[::1]:6155".into(), String::new()))
        );
        assert_eq!(
            split_wss("wss://[::1]/myko"),
            Some(("[::1]:443".into(), "/myko".into()))
        );
        assert_eq!(
            split_wss("wss://murph/myko"),
            Some(("murph:443".into(), "/myko".into()))
        );
        assert_eq!(split_wss("ws://murph:6155"), None);
        assert_eq!(split_wss("wss:///myko"), None);
    }

    #[test]
    fn the_pin_and_bearer_are_found_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let none = |_: &str| None;
        let files = files_in(dir.path());
        let sources = Sources {
            env: &none,
            files: &files,
        };
        assert_eq!(pin(&sources), Ok(None));
        assert_eq!(bearer(&sources), None);

        write(dir.path(), LOCAL_TOKEN_FILE, "local-secret\n");
        assert_eq!(bearer(&sources).as_deref(), Some("local-secret"));

        write(
            dir.path(),
            PAIRING_FILE,
            &code(&"cd".repeat(32), "paired-secret"),
        );
        assert_eq!(pin(&sources).unwrap().unwrap().value, "cd".repeat(32));
        assert_eq!(
            bearer(&sources).as_deref(),
            Some("paired-secret"),
            "the pairing before local-token"
        );

        write(dir.path(), PIN_FILE, &format!("{}\n", "EF".repeat(32)));
        let found = pin(&sources).unwrap().unwrap();
        assert_eq!(found.value, "ef".repeat(32), "tls-pin before the pairing");
        assert!(found.source.ends_with("tls-pin"));

        let env = |name: &str| match name {
            PIN_ENV => Some("12".repeat(32)),
            TOKEN_ENV => Some("env-secret".into()),
            _ => None,
        };
        let with_env = Sources {
            env: &env,
            files: &files,
        };
        assert_eq!(pin(&with_env).unwrap().unwrap().source, PIN_ENV);
        assert_eq!(bearer(&with_env).as_deref(), Some("env-secret"));
    }

    #[test]
    fn a_bad_pin_variable_is_an_error_and_a_bad_file_is_passed_over() {
        let dir = tempfile::tempdir().unwrap();
        let none = |_: &str| None;
        let files = files_in(dir.path());
        let sources = Sources {
            env: &none,
            files: &files,
        };
        write(dir.path(), PAIRING_FILE, &code(&"cd".repeat(32), "t"));
        write(dir.path(), PIN_FILE, "not a fingerprint\n");
        let found = pin(&sources).unwrap().unwrap();
        assert_eq!(found.value, "cd".repeat(32));
        assert!(
            found.source.starts_with("the pairing in "),
            "{}",
            found.source
        );

        let bad = |name: &str| (name == PIN_ENV).then(|| "nope".to_string());
        let with_bad = Sources {
            env: &bad,
            files: &files,
        };
        let error = pin(&with_bad).unwrap_err();
        assert_eq!(
            error.to_string(),
            "MARSHAL_TLS_PIN isn't a 64-character hex fingerprint"
        );
        assert!(matches!(
            dial("wss://murph:6155", &with_bad),
            Err(DialError::Pin(_))
        ));
    }

    #[test]
    fn a_plain_address_is_dialled_as_it_is_and_wss_without_a_pin_says_so() {
        let dir = tempfile::tempdir().unwrap();
        let none = |_: &str| None;
        let files = files_in(dir.path());
        let sources = Sources {
            env: &none,
            files: &files,
        };
        assert_eq!(
            dial("ws://127.0.0.1:6155", &sources).unwrap(),
            Dial::Plain("ws://127.0.0.1:6155".into())
        );
        assert_eq!(
            dial("wss://murph:6155", &sources).unwrap(),
            Dial::NoPin("wss://murph:6155".into())
        );
        let message = no_pin_message("wss://murph:6155", &sources);
        assert!(
            message.starts_with("no TLS pin for wss://murph:6155: set MARSHAL_TLS_PIN, or put"),
            "{message}"
        );
        assert!(message.ends_with("marshal/tls-pin"), "{message}");
    }

    #[test]
    fn the_bearer_goes_only_over_tls_or_to_this_host() {
        for (address, carries) in [
            ("ws://127.0.0.1:6155", true),
            ("ws://localhost:6155/myko", true),
            ("ws://[::1]:6155", true),
            ("127.0.0.1:6155", true),
            ("ws://murph:6155", false),
            ("ws://10.77.0.1:6155", false),
            ("ws://[fd77::1]:6155", false),
            ("murph.local:6155", false),
            ("ws://localhost.evil.example:6155", false),
        ] {
            assert_eq!(
                Dial::Plain(address.into()).carries_bearer(),
                carries,
                "{address}"
            );
        }
        assert!(Dial::Tunnel("ws://127.0.0.1:40000".into()).carries_bearer());
        assert!(Dial::NoPin("wss://proxy.example".into()).carries_bearer());
    }

    #[test]
    fn a_pairing_shows_no_token_when_printed() {
        let pairing = Pairing::from_code(&code(&"cd".repeat(32), "very-secret")).unwrap();
        assert!(!format!("{pairing:?}").contains("very-secret"));
        assert!(Pairing::from_code("marshal-pairing-v1:!!").is_err());
        assert!(Pairing::from_code(&code("short", "t")).is_err());
    }
}
