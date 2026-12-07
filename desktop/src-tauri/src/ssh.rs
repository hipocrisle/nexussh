//! SSH session manager — wraps russh into Tauri-friendly commands + events.
//!
//! Public surface:
//! - `SessionManager` — Tauri-managed state with a map of active sessions
//! - Tauri commands: `ssh_connect`, `ssh_send`, `ssh_resize`, `ssh_disconnect`
//! - Tauri event "ssh-data" emitted as raw bytes arrive from server
//!   payload: { session_id: String, data: Vec<u8> }
//! - Tauri event "ssh-closed" payload: { session_id, reason }
//!
//! Auth (Phase 1): password OR private key file. Key-passphrase + agent later.

use russh::client::{self, Handler};
use russh::keys::ssh_key::PublicKey;
use russh::keys::{Algorithm, EcdsaCurve, HashAlg};
use russh::{cipher, kex, mac, ChannelMsg, Disconnect, Preferred};
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::Arc;
use tauri::{AppHandle, Emitter, Manager, Runtime, State};
use tokio::sync::{mpsc, Mutex};
use uuid::Uuid;

#[derive(Debug, thiserror::Error)]
pub enum SshError {
    #[error("ssh protocol: {0}")]
    Russh(#[from] russh::Error),
    #[error("ssh keys: {0}")]
    RussshKeys(#[from] russh::keys::Error),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("auth failed")]
    AuthFailed,
    /// Authentication SUCCEEDED, but the server tore the connection down while we
    /// were setting up the session channel (open / pty / shell). Almost always a
    /// server-side restriction rather than a bad credential: a PAM `session`
    /// module failing (common on 2FA hosts), ForceCommand, or a bastion that
    /// refuses a plain interactive shell. Reported separately so the UI never
    /// tells the user their (correct) password/OTP was wrong.
    #[error("server closed the connection after successful authentication (stage: {stage}): {detail}")]
    PostAuthClosed { stage: &'static str, detail: String },
    #[error("session {0} not found")]
    SessionNotFound(String),
    #[error("other: {0}")]
    Other(String),
    /// Server host key isn't pinned — a new host whose key couldn't be auto-pinned,
    /// or the key CHANGED vs the stored pin. Carries the fingerprint so the UI can
    /// prompt the user to accept it (PuTTY-style), then re-connect.
    #[error("host key unverified")]
    HostKeyUnverified {
        host: String,
        port: u16,
        fingerprint: String,
        changed: bool,
    },
}

impl serde::Serialize for SshError {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        use serde::ser::SerializeMap;
        if let SshError::HostKeyUnverified { host, port, fingerprint, changed } = self {
            // Serialize as an object so the UI can detect it (kind discriminator)
            // and show a host-key prompt instead of a plain error toast.
            let mut m = serializer.serialize_map(Some(5))?;
            m.serialize_entry("kind", "host_key_unverified")?;
            m.serialize_entry("host", host)?;
            m.serialize_entry("port", port)?;
            m.serialize_entry("fingerprint", fingerprint)?;
            m.serialize_entry("changed", changed)?;
            m.end()
        } else {
            serializer.serialize_str(&self.to_string())
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "kind")]
pub enum AuthMethod {
    #[serde(rename = "password")]
    Password { password: String },
    #[serde(rename = "key")]
    Key {
        path: String,
        passphrase: Option<String>,
        /// Private-key TEXT. Used on mobile, where the file picker returns a
        /// content-URI that std::fs can't open — we read the key when picked and
        /// pass the contents. When present, it wins over `path`.
        #[serde(default)]
        content: Option<String>,
    },
    /// Resolve credential at runtime from an external secret manager.
    /// `key` is the path the manager will look up (e.g. `tggrep.bot_token` for
    /// our vault CLI). For now we treat the resolved secret as a password.
    #[serde(rename = "vault")]
    Vault { key: String },
}

/// Corp-VPN connect payload: a saved profile plus the per-connect password
/// (never persisted — collected at connect time like an SSH password/2FA).
#[derive(Debug, Clone, Deserialize)]
pub struct CorpVpnConnect {
    pub profile: crate::vpn::CorpVpnProfile,
    pub password: String,
}

/// L2TP/IPsec connect payload: a saved profile plus the per-connect PPP password.
#[derive(Debug, Clone, Deserialize)]
pub struct L2tpConnect {
    pub profile: crate::l2tp::L2tpProfile,
    pub password: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ConnectArgs {
    pub host: String,
    pub port: u16,
    pub user: String,
    pub auth: AuthMethod,
    /// Optional terminal size
    pub cols: Option<u16>,
    pub rows: Option<u16>,
    /// When set, route the SSH TCP connection through a local xray SOCKS proxy
    /// egressing via this VPN node (built-in transport). The frontend resolves
    /// the chosen profile+exit into a node and passes it here.
    #[serde(default)]
    pub vpn: Option<crate::vpn::VpnNode>,
    /// When set, route the SSH TCP connection through a corporate VPN (Cisco
    /// AnyConnect / ocserv) via openconnect+ocproxy SOCKS. Mutually exclusive with
    /// `vpn` (corp takes precedence if both are somehow set). The password is
    /// supplied per-connect and lives only for the duration of the spawn.
    #[serde(default)]
    pub corp_vpn: Option<CorpVpnConnect>,
    /// When set, bring up a SYSTEM L2TP/IPsec VPN (native OS stack) and connect
    /// DIRECTLY — the OS routes the SSH host over the VPN (no SOCKS). Split-tunnel:
    /// only the host (and profile routes) go through it. Reference-counted across
    /// hosts on the same profile.
    #[serde(default)]
    pub l2tp: Option<L2tpConnect>,
    /// Opt-in to weak legacy algorithms (3DES/CBC/SHA-1 KEX+MAC, ssh-rsa) for
    /// reaching old gear (Cisco IOS / ESXi). OFF by default so a MITM can't
    /// downgrade a modern host — the legacy set is offered only for hosts the
    /// user explicitly flagged.
    #[serde(default)]
    pub allow_legacy: bool,
    /// When true (host-list encryption is on), store/verify the host-key pin in
    /// the encrypted vault rather than plaintext known_hosts.json.
    #[serde(default)]
    pub encrypt_known_hosts: bool,
    /// Record this session to encrypted history. Started in the backend BEFORE
    /// the output loop so no banner/prompt is missed (the old frontend-driven
    /// start raced the first bytes → empty recordings).
    #[serde(default)]
    pub record_history: bool,
    #[serde(default)]
    pub history_mode: Option<String>,
    #[serde(default)]
    pub history_host_id: Option<String>,
    #[serde(default)]
    pub history_label: Option<String>,
    /// Connect-phase timeout in seconds: bounds the TCP connect + SSH handshake
    /// (and the SOCKS connect on the VPN path) so a dead host fails fast instead
    /// of hanging for minutes. 0 or absent → [`DEFAULT_CONNECT_TIMEOUT_SECS`].
    /// This is SEPARATE from the post-connect keepalive/inactivity timeout.
    #[serde(default)]
    pub timeout: u64,
    /// Post-connect keepalive interval in seconds (russh `keepalive_interval`).
    /// 0 or absent → [`DEFAULT_KEEPALIVE_SECS`] (the historical hard-coded
    /// value). 0 does NOT disable keepalive — we always want one running so the
    /// liveness/VPN logic keeps working.
    #[serde(default)]
    pub keepalive: u64,
}

/// Fallback connect-phase timeout when the frontend sends 0 / omits the field.
/// Mirrors the UI default (`settings.timeout` = 15s). Never "no timeout".
pub const DEFAULT_CONNECT_TIMEOUT_SECS: u64 = 15;

/// Resolve the effective connect timeout: treat 0 / missing as the default.
pub fn connect_timeout(secs: u64) -> std::time::Duration {
    let secs = if secs == 0 {
        DEFAULT_CONNECT_TIMEOUT_SECS
    } else {
        secs
    };
    std::time::Duration::from_secs(secs)
}

/// Timeout for the whole establish phase (VPN bring-up + TCP/SOCKS + handshake).
/// System L2TP/IPsec bring-up (IKE + L2TP + PPP, possibly a plugin install) is far
/// slower than a userspace SOCKS tunnel, so the short SSH connect timeout mustn't
/// cut it off before it's up — give it a generous floor.
pub fn establish_timeout(args: &ConnectArgs) -> std::time::Duration {
    let base = connect_timeout(args.timeout);
    if args.l2tp.is_some() {
        // Enough for a first-connect plugin install (dnf, behind polkit) plus one
        // time-boxed bring-up. The bring-up itself is capped at ~45s in l2tp.rs, so
        // normal failures surface fast — this floor mainly covers the one-time
        // install, not every connect.
        base.max(std::time::Duration::from_secs(180))
    } else {
        base
    }
}

/// Historical hard-coded keepalive interval (was `from_secs(20)` inline). Used
/// when the frontend sends 0 / omits the field so the default behavior is
/// unchanged for existing users.
pub const DEFAULT_KEEPALIVE_SECS: u64 = 20;

/// Resolve the effective keepalive interval: treat 0 / missing as the default.
/// NOTE: 0 means "use default", NOT "disable keepalive" — we never want to turn
/// keepalive off (the VPN-liveness logic relies on it running). This only sets
/// `keepalive_interval`; `keepalive_max` is governed separately and untouched.
pub fn keepalive_interval(secs: u64) -> std::time::Duration {
    let secs = if secs == 0 { DEFAULT_KEEPALIVE_SECS } else { secs };
    std::time::Duration::from_secs(secs)
}

/// Pre-auth reachability probe: a plain TCP connect to `host:port` with a short
/// timeout, run BEFORE we ask the user for a password — so an offline host is
/// reported as "unreachable" instead of being mistaken for a wrong password
/// after a long hang. Direct path only; VPN/SOCKS hosts skip this on the
/// frontend. Returns true only on a successful connect within the timeout.
#[tauri::command]
pub async fn host_reachable(host: String, port: u16, timeout_secs: u64) -> bool {
    let to = std::time::Duration::from_secs(if timeout_secs == 0 { 5 } else { timeout_secs.min(10) });
    matches!(
        tokio::time::timeout(to, tokio::net::TcpStream::connect((host.as_str(), port))).await,
        Ok(Ok(_))
    )
}

/// TCP ping for the connect-modal quick-connect flow (step 11): returns the
/// round-trip connect time in ms, or Err on timeout/refusal so the frontend's
/// `invoke<number>('tcp_ping')` rejects and shows the "unreachable" state.
#[tauri::command]
pub async fn tcp_ping(host: String, port: u16, timeout_ms: u64) -> Result<u64, String> {
    let to = std::time::Duration::from_millis(if timeout_ms == 0 { 8000 } else { timeout_ms.min(15000) });
    let start = std::time::Instant::now();
    match tokio::time::timeout(to, tokio::net::TcpStream::connect((host.as_str(), port))).await {
        Ok(Ok(_)) => Ok(start.elapsed().as_millis() as u64),
        Ok(Err(e)) => Err(format!("{e}")),
        Err(_) => Err("timeout".into()),
    }
}

#[cfg(test)]
mod reachable_tests {
    use super::host_reachable;

    #[tokio::test]
    async fn closed_port_is_unreachable() {
        // Port 1 on loopback is virtually never listening → false (not a panic).
        assert!(!host_reachable("127.0.0.1".to_string(), 1, 2).await);
    }

    #[tokio::test]
    async fn bogus_dns_is_unreachable() {
        // Unresolvable name (incl. the user's "длоытдлопы" case) → false.
        assert!(!host_reachable("nonexistent-zzz-длоытдлопы.invalid".to_string(), 22, 2).await);
    }

    #[tokio::test]
    async fn open_port_is_reachable() {
        // Bind an ephemeral listener and confirm the probe sees it as reachable.
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        assert!(host_reachable("127.0.0.1".to_string(), port, 2).await);
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ConnectResult {
    pub session_id: String,
    /// Whether history recording actually started for this session.
    pub recording: bool,
}

/// Per-session output gate. Frontend's `listen('ssh-data', ...)` is async
/// — if the server sends a banner before the JS listener finishes
/// attaching, those bytes are lost (terminal stays blank even though the
/// connection succeeded). Backend therefore buffers `ssh-data` payloads
/// until the frontend calls `ssh_ready`, then flushes and switches to
/// direct emit.
pub(crate) enum OutputGate {
    Buffering(Vec<Vec<u8>>),
    Ready,
}

/// One active SSH session.
pub(crate) struct ActiveSession {
    /// Channel handle for sending data/resize to server.
    sender: mpsc::UnboundedSender<SessionCommand>,
    /// Output gate (see `OutputGate`). Shared with the session loop task.
    gate: Arc<Mutex<OutputGate>>,
    /// Transport backing this session (built-in xray sidecar, a shared corp-VPN
    /// tunnel reference, or none for a direct connection). Held here so it's
    /// torn down / released when the session is removed.
    _transport: crate::vpn::TransportHold,
}


pub(crate) enum SessionCommand {
    Data(Vec<u8>),
    Resize { cols: u16, rows: u16 },
    Disconnect,
}

#[derive(Default)]
pub struct SessionManager {
    sessions: Mutex<HashMap<String, ActiveSession>>,
}

impl SessionManager {
    /// Записать в общий список сессию, поднятую не по сети.
    ///
    /// ⛔ Через неё локальная оболочка получает всё остальное даром:
    /// «послать», «изменить размер», «готов», «отключить» работают с
    /// любой записью этого списка и не знают, сеть под ней или нет.
    pub(crate) async fn register(
        &self,
        session_id: String,
        sender: mpsc::UnboundedSender<SessionCommand>,
        gate: Arc<Mutex<OutputGate>>,
    ) {
        self.sessions.lock().await.insert(
            session_id,
            ActiveSession { sender, gate, _transport: crate::vpn::TransportHold::None },
        );
    }

    /// Убрать сессию из списка — когда оболочка завершилась.
    pub(crate) async fn forget(&self, session_id: &str) {
        self.sessions.lock().await.remove(session_id);
    }
}

impl SessionManager {
    pub fn new() -> Self {
        Self::default()
    }
}

/// Trust-on-first-use host-key handler.
///
/// On first connect to a given `host:port` the SHA-256 fingerprint is recorded
/// in `known_hosts.json` under the app data dir. Subsequent connects accept the
/// key only if it still matches; a mismatch returns `false` so russh aborts the
/// handshake (the user sees a connection error rather than transparently
/// talking to a possibly-MITM'd peer).
/// Reserved vault key holding the known_hosts pin map (JSON) when host-list
/// encryption is on, so connected-host addresses don't sit in plaintext on disk.
pub(crate) const KNOWN_HOSTS_VAULT_KEY: &str = "__known_hosts__";

pub(crate) struct TofuHandler {
    pub(crate) host: String,
    pub(crate) port: u16,
    pub(crate) store_path: std::path::PathBuf,
    /// When set, pins live in the encrypted vault (key `__known_hosts__`)
    /// instead of the plaintext file — used when host-list encryption is on.
    pub(crate) app: AppHandle,
    pub(crate) use_vault: bool,
    /// Set by check_server_key when a key is REJECTED — carries (fingerprint,
    /// changed) so ssh_connect can surface a HostKeyUnverified error to the UI
    /// (which prompts the user and re-connects after pinning).
    pub(crate) pending: std::sync::Arc<std::sync::Mutex<Option<(String, bool)>>>,
}

fn fingerprint_sha256(key: &PublicKey) -> String {
    key.fingerprint(russh::keys::HashAlg::Sha256).to_string()
}

/// Serializes the read-modify-write of known_hosts.json so two concurrent
/// first-connects can't clobber each other's pin (lost-update race).
static KNOWN_HOSTS_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

// ===========================================================================
// Keyboard-interactive (MFA / 2FA) — interactive prompt bridged to the UI
// ===========================================================================
/// Pending keyboard-interactive answer channels, keyed by session_id. The auth
/// loop registers a oneshot sender, emits `ssh-kbi` to the UI, and awaits the
/// reply; ssh_kbi_respond resolves it. Lets the user type a 2FA/OTP code instead
/// of us blindly sending the password to every prompt (which broke MFA hosts).
static KBI_PENDING: std::sync::OnceLock<
    std::sync::Mutex<HashMap<String, tokio::sync::oneshot::Sender<Vec<String>>>>,
> = std::sync::OnceLock::new();
fn kbi_map() -> &'static std::sync::Mutex<HashMap<String, tokio::sync::oneshot::Sender<Vec<String>>>>
{
    KBI_PENDING.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

#[derive(serde::Serialize, Clone)]
struct KbiPrompt {
    prompt: String,
    echo: bool,
}
#[derive(serde::Serialize, Clone)]
struct KbiPromptEvent {
    session_id: String,
    name: String,
    instruction: String,
    prompts: Vec<KbiPrompt>,
}

/// Emit a keyboard-interactive request to the UI and await the user's answers
/// (e.g. a 2FA/OTP code). Times out so a dismissed UI never hangs auth forever.
async fn prompt_kbi_ui(
    app: &AppHandle,
    session_id: &str,
    name: String,
    instruction: String,
    prompts: Vec<KbiPrompt>,
) -> Result<Vec<String>, russh::Error> {
    let (tx, rx) = tokio::sync::oneshot::channel::<Vec<String>>();
    kbi_map()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(session_id.to_string(), tx);
    let _ = app.emit(
        "ssh-kbi",
        KbiPromptEvent {
            session_id: session_id.to_string(),
            name,
            instruction,
            prompts,
        },
    );
    match tokio::time::timeout(std::time::Duration::from_secs(180), rx).await {
        Ok(Ok(answers)) => Ok(answers),
        _ => {
            kbi_map()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(session_id);
            Err(russh::Error::from(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "MFA prompt cancelled or timed out",
            )))
        }
    }
}

/// UI calls this with the user's keyboard-interactive answers (2FA code, etc.).
#[tauri::command]
pub fn ssh_kbi_respond(session_id: String, answers: Vec<String>) {
    if let Some(tx) = kbi_map()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&session_id)
    {
        let _ = tx.send(answers);
    }
}

/// Read the pin store. Distinguishes "file absent" (legitimate empty → Ok)
/// from "file present but unparseable" (corruption → Err, so we refuse to
/// silently drop every pin and accept any key).
fn read_known_hosts(path: &std::path::Path) -> std::io::Result<HashMap<String, String>> {
    match std::fs::read_to_string(path) {
        Ok(s) => serde_json::from_str::<HashMap<String, String>>(&s).map_err(|e| {
            std::io::Error::new(std::io::ErrorKind::InvalidData, format!("known_hosts corrupt: {e}"))
        }),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(HashMap::new()),
        Err(e) => Err(e),
    }
}

fn write_known_hosts(path: &std::path::Path, map: &HashMap<String, String>) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let json = serde_json::to_string_pretty(map).unwrap_or_else(|_| "{}".into());
    // Atomic replace so a crash mid-write can't truncate the pin store.
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, json)?;
    std::fs::rename(&tmp, path)
}

/// TOFU verification shared by the shell (`ssh.rs`) and SFTP (`sftp.rs`) so a
/// key trusted on one transport is enforced on the other. Returns Ok(true) to
/// accept, Ok(false) to refuse (changed key), Err on store I/O/corruption — and
/// a first-use pin that can't be persisted is treated as an error (fail closed)
/// rather than silently accepting every future key.
/// Outcome of a host-key check. `Reject{changed}` distinguishes a CHANGED pin
/// (possible MITM) from a new host whose pin couldn't be persisted — both need a
/// user prompt, but the UI shows different wording.
pub(crate) enum KeyVerdict {
    Accept,
    Reject { changed: bool },
}

pub(crate) fn verify_known_host(
    store_path: &std::path::Path,
    host: &str,
    port: u16,
    key: &PublicKey,
) -> std::io::Result<KeyVerdict> {
    let id = format!("{host}:{port}");
    let fp = fingerprint_sha256(key);
    let _guard = KNOWN_HOSTS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let map = read_known_hosts(store_path)?;
    match map.get(&id) {
        Some(known) if known == &fp => Ok(KeyVerdict::Accept),
        Some(_) => Ok(KeyVerdict::Reject { changed: true }), // key changed → ask (MITM warning)
        // First use of a host: do NOT silently trust+pin. Prompt the user with the
        // fingerprint (OpenSSH-style "authenticity can't be established") so a MITM
        // on the very first connect is caught, not blessed. On accept the caller
        // pins via pin_known_host_file. (changed=false → UI shows "Новый ключ сервера".)
        None => Ok(KeyVerdict::Reject { changed: false }),
    }
}

/// Force-write a host-key pin (called after the user accepts a prompt). Overwrites
/// any existing pin for this host:port.
pub(crate) fn pin_known_host_file(
    store_path: &std::path::Path,
    host: &str,
    port: u16,
    fingerprint: &str,
) -> std::io::Result<()> {
    let id = format!("{host}:{port}");
    let _guard = KNOWN_HOSTS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut map = read_known_hosts(store_path).unwrap_or_default();
    map.insert(id, fingerprint.to_string());
    write_known_hosts(store_path, &map)
}

/// TOFU verification against the encrypted vault (`__known_hosts__` JSON map)
/// instead of the plaintext file. Used when host-list encryption is on, so the
/// addresses of hosts you've connected to aren't left readable on disk.
pub(crate) fn verify_known_host_vault(
    app: &AppHandle,
    host: &str,
    port: u16,
    key: &PublicKey,
) -> std::io::Result<KeyVerdict> {
    use tauri::Manager;
    let vault = app.state::<crate::vault::VaultState>();
    let id = format!("{host}:{port}");
    let fp = fingerprint_sha256(key);
    let _guard = KNOWN_HOSTS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let map: HashMap<String, String> = crate::vault::get_opt(&vault, KNOWN_HOSTS_VAULT_KEY)
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    match map.get(&id) {
        Some(known) if known == &fp => Ok(KeyVerdict::Accept),
        Some(_) => Ok(KeyVerdict::Reject { changed: true }),
        // First use: prompt instead of silently trusting+pinning (see file variant).
        None => Ok(KeyVerdict::Reject { changed: false }),
    }
}

/// Force-write a pin into the vault map (after the user accepts a prompt).
pub(crate) fn pin_known_host_vault(
    app: &AppHandle,
    host: &str,
    port: u16,
    fingerprint: &str,
) -> std::io::Result<()> {
    use tauri::Manager;
    let vault = app.state::<crate::vault::VaultState>();
    let id = format!("{host}:{port}");
    let _guard = KNOWN_HOSTS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut map: HashMap<String, String> = crate::vault::get_opt(&vault, KNOWN_HOSTS_VAULT_KEY)
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    map.insert(id, fingerprint.to_string());
    let json = serde_json::to_string(&map).unwrap_or_else(|_| "{}".into());
    crate::vault::put(&vault, KNOWN_HOSTS_VAULT_KEY, json)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e.to_string()))
}

impl Handler for TofuHandler {
    type Error = russh::Error;
    async fn check_server_key(&mut self, key: &PublicKey) -> Result<bool, Self::Error> {
        let fp = fingerprint_sha256(key);
        let verdict = if self.use_vault {
            verify_known_host_vault(&self.app, &self.host, self.port, key)
        } else {
            verify_known_host(&self.store_path, &self.host, self.port, key)
        }
        .map_err(russh::Error::from)?;
        match verdict {
            KeyVerdict::Accept => Ok(true),
            KeyVerdict::Reject { changed } => {
                // Record so ssh_connect can return HostKeyUnverified with the fp.
                *self.pending.lock().unwrap_or_else(|e| e.into_inner()) = Some((fp, changed));
                Ok(false)
            }
        }
    }
}

/// Move the plaintext known_hosts.json into the encrypted vault (called when
/// host-list encryption is turned on), then delete the file. Idempotent.
#[tauri::command]
pub async fn known_hosts_to_vault(
    app: AppHandle,
    vault: State<'_, crate::vault::VaultState>,
) -> Result<(), SshError> {
    let path = known_hosts_path(&app);
    let contents = match std::fs::read_to_string(&path) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(SshError::Io(e)),
    };
    crate::vault::put(&vault, KNOWN_HOSTS_VAULT_KEY, contents)
        .map_err(|e| SshError::Other(e.to_string()))?;
    let _ = std::fs::remove_file(&path);
    Ok(())
}

/// Move known_hosts back from the vault to the plaintext file (called when
/// host-list encryption is turned off). Idempotent.
#[tauri::command]
pub async fn known_hosts_from_vault(
    app: AppHandle,
    vault: State<'_, crate::vault::VaultState>,
) -> Result<(), SshError> {
    if let Some(s) = crate::vault::get_opt(&vault, KNOWN_HOSTS_VAULT_KEY) {
        let path = known_hosts_path(&app);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&path, s)?;
        let _ = crate::vault::put(&vault, KNOWN_HOSTS_VAULT_KEY, String::new());
    }
    Ok(())
}

pub(crate) fn known_hosts_path(app: &AppHandle) -> std::path::PathBuf {
    let mut p = app
        .path()
        .app_data_dir()
        .unwrap_or_else(|_| std::env::temp_dir());
    p.push("known_hosts.json");
    p
}

/// Grab an ephemeral free localhost port for the xray SOCKS inbound.
pub(crate) fn free_local_port() -> std::io::Result<u16> {
    let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
    Ok(listener.local_addr()?.port())
}

/// Poll the local SOCKS port until xray accepts connections (or time out).
/// Poll until a local SOCKS port accepts connections (up to ~10s). Returns
/// whether it came up. Shared by the xray and corp-VPN (openconnect) paths.
pub(crate) async fn wait_socks_port(port: u16) -> bool {
    for _ in 0..100 {
        if tokio::net::TcpStream::connect(("127.0.0.1", port)).await.is_ok() {
            return true;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    false
}

pub(crate) async fn wait_socks_ready(port: u16) -> Result<(), SshError> {
    if wait_socks_port(port).await {
        Ok(())
    } else {
        Err(SshError::Other("VPN SOCKS proxy did not come up in time".into()))
    }
}

/// SOCKS connect via xray with one retry. On a cold start xray accepts the
/// SOCKS port well before the upstream cascade has finished negotiating, so the
/// first `Socks5Stream::connect` to a brand-new VPN can fail before xray has a
/// route. Wait 1.2s and try again — solves the cold-SFTP-via-VPN case the user
/// hit (SSH worked because they sat on the "connecting…" screen long enough to
/// retry implicitly; SFTPPanel did one attempt and gave up).
pub(crate) async fn socks_connect_with_retry(
    proxy: &str,
    host: &str,
    port: u16,
) -> Result<tokio_socks::tcp::Socks5Stream<tokio::net::TcpStream>, tokio_socks::Error>
{
    use tokio_socks::tcp::Socks5Stream;
    match Socks5Stream::connect(proxy, (host, port)).await {
        Ok(s) => Ok(s),
        Err(_) => {
            tokio::time::sleep(std::time::Duration::from_millis(1200)).await;
            Socks5Stream::connect(proxy, (host, port)).await
        }
    }
}

/// Permissive algorithm set: modern algorithms first (negotiated whenever the
/// peer supports them), with legacy SHA-1 KEX/MAC and CBC/3DES cipher fallbacks
/// appended so we can still reach old network gear — Cisco IOS, older ESXi,
/// switches/routers — the way PuTTY does. russh's defaults omit the legacy
/// algorithms for security, which leaves that hardware unreachable (KEX/MAC "no
/// match" → connection drops at handshake). Host-key `ssh-rsa` (SHA-1) is the
/// `Rsa { hash: None }` entry. We never *prefer* the weak ones — they only get
/// picked when the device offers nothing stronger.
pub(crate) fn permissive_preferred() -> Preferred {
    Preferred {
        kex: Cow::Owned(vec![
            kex::CURVE25519,
            kex::CURVE25519_PRE_RFC_8731,
            kex::DH_GEX_SHA256,
            kex::DH_G18_SHA512,
            kex::DH_G16_SHA512,
            kex::DH_G14_SHA256,
            // legacy fallback for old gear
            kex::DH_G14_SHA1,
            kex::DH_GEX_SHA1,
            kex::DH_G1_SHA1,
            // capability markers (mirror russh defaults)
            kex::EXTENSION_SUPPORT_AS_CLIENT,
            kex::EXTENSION_OPENSSH_STRICT_KEX_AS_CLIENT,
        ]),
        key: Cow::Owned(vec![
            Algorithm::Ed25519,
            Algorithm::Ecdsa { curve: EcdsaCurve::NistP256 },
            Algorithm::Ecdsa { curve: EcdsaCurve::NistP384 },
            Algorithm::Ecdsa { curve: EcdsaCurve::NistP521 },
            Algorithm::Rsa { hash: Some(HashAlg::Sha512) },
            Algorithm::Rsa { hash: Some(HashAlg::Sha256) },
            Algorithm::Rsa { hash: None }, // ssh-rsa (SHA-1) — old gear
        ]),
        cipher: Cow::Owned(vec![
            cipher::CHACHA20_POLY1305,
            cipher::AES_256_GCM,
            cipher::AES_128_GCM,
            cipher::AES_256_CTR,
            cipher::AES_192_CTR,
            cipher::AES_128_CTR,
            // legacy fallback
            cipher::AES_256_CBC,
            cipher::AES_192_CBC,
            cipher::AES_128_CBC,
            cipher::TRIPLE_DES_CBC,
        ]),
        mac: Cow::Owned(vec![
            mac::HMAC_SHA512_ETM,
            mac::HMAC_SHA256_ETM,
            mac::HMAC_SHA512,
            mac::HMAC_SHA256,
            // legacy fallback
            mac::HMAC_SHA1_ETM,
            mac::HMAC_SHA1,
        ]),
        compression: Preferred::DEFAULT.compression.clone(),
    }
}

/// Algorithm set for every connection. We ALWAYS offer the permissive set —
/// modern algorithms first, legacy (SHA-1 KEX/MAC, CBC/3DES, ssh-rsa) only as a
/// fallback. SSH negotiates the STRONGEST mutually-supported algorithm and the
/// negotiation is covered by the signed exchange hash, so a modern host is never
/// downgraded; old gear (Cisco IOS/SX, ESXi) just connects. This replaces the
/// per-host "legacy algorithms" toggle — the client figures it out itself.
pub(crate) fn preferred_for(_allow_legacy: bool) -> Preferred {
    permissive_preferred()
}

/// Keyboard-interactive auth, answering username-ish prompts with the user and
/// every other prompt with the password (covers the typical single "Password:").
async fn try_keyboard_interactive<H: russh::client::Handler>(
    session: &mut russh::client::Handle<H>,
    user: &str,
    password: &str,
    app: &AppHandle,
    session_id: &str,
) -> Result<bool, russh::Error> {
    use russh::client::KeyboardInteractiveAuthResponse as Ki;
    let mut resp = session
        .authenticate_keyboard_interactive_start(user, None)
        .await?;
    for _ in 0..16 {
        match resp {
            Ki::Success => return Ok(true),
            Ki::Failure { .. } => return Ok(false),
            Ki::InfoRequest {
                name,
                instructions,
                prompts,
            } => {
                // Answer automatically ONLY when every prompt is a known field
                // (password/login) and we have a password — the plain first step.
                // Anything else (OTP / 2FA / verification code / an echoed prompt)
                // is asked interactively via the UI: blindly sending the password
                // to a 2FA prompt is exactly what broke MFA hosts.
                let all_known = !prompts.is_empty()
                    && prompts.iter().all(|p| {
                        let l = p.prompt.to_lowercase();
                        l.contains("password")
                            || l.contains("пароль")
                            || l.contains("user")
                            || l.contains("login")
                            || l.contains("name")
                    });
                let answers: Vec<String> = if prompts.is_empty() {
                    // RFC 4256 info-only message (0 prompts) — just acknowledge
                    // with an empty response, no dialog. This was the pointless
                    // extra "OK" popup the server sends right after the 2FA code.
                    Vec::new()
                } else if all_known && !password.is_empty() {
                    prompts
                        .iter()
                        .map(|p| {
                            let l = p.prompt.to_lowercase();
                            if l.contains("user") || l.contains("login") || l.contains("name") {
                                user.to_string()
                            } else {
                                password.to_string()
                            }
                        })
                        .collect()
                } else {
                    let ui_prompts = prompts
                        .iter()
                        .map(|p| KbiPrompt {
                            prompt: p.prompt.to_string(),
                            echo: p.echo,
                        })
                        .collect();
                    prompt_kbi_ui(
                        app,
                        session_id,
                        name.to_string(),
                        instructions.to_string(),
                        ui_prompts,
                    )
                    .await?
                };
                resp = session
                    .authenticate_keyboard_interactive_respond(answers)
                    .await?;
            }
        }
    }
    Ok(false)
}

/// Password / keyboard-interactive auth, the RFC 4252 way: probe with "none"
/// first to learn the methods the server actually accepts, then use them.
///
/// This is what fixed old Cisco (SX550): sending a method UNSOLICITED (no "none"
/// probe) made the switch reply with an empty method set and drop the session
/// ("Channel send error" — confirmed via the protocol log). With the "none"
/// probe it advertises its real methods and we pick the right one.
async fn authenticate<H: russh::client::Handler>(
    session: &mut russh::client::Handle<H>,
    user: &str,
    password: &str,
    app: &AppHandle,
    session_id: &str,
) -> Result<bool, russh::Error> {
    use russh::client::AuthResult;
    crate::sshlog::note("phase=auth-none-probe".into());
    let methods = match session.authenticate_none(user).await? {
        AuthResult::Success => return Ok(true), // server allows no-auth
        AuthResult::Failure {
            remaining_methods, ..
        } => remaining_methods,
    };
    // MethodKind isn't nameable (private module), so match by its wire name.
    // Empty set → server didn't list anything useful; try both as a last resort.
    let offers = |name: &str| {
        methods.is_empty()
            || methods.iter().any(|m| {
                let s: &str = m.into();
                s == name
            })
    };
    crate::sshlog::note(format!("auth_offers password={} keyboard_interactive={}", offers("password"), offers("keyboard-interactive")));
    if offers("password") {
        crate::sshlog::note("phase=auth-password".into());
        if session.authenticate_password(user, password).await?.success() {
            return Ok(true);
        }
    }
    if offers("keyboard-interactive") {
        crate::sshlog::note("phase=auth-keyboard-interactive".into());
        return try_keyboard_interactive(session, user, password, app, session_id).await;
    }
    Ok(false)
}

/// Pin a server host key after the user accepts the prompt (PuTTY-style). Called
/// by the UI when ssh_connect returned HostKeyUnverified; the UI then re-connects.
#[tauri::command]
pub async fn ssh_pin_host_key(
    app: AppHandle,
    host: String,
    port: u16,
    fingerprint: String,
    encrypt_known_hosts: bool,
) -> Result<(), SshError> {
    if encrypt_known_hosts {
        pin_known_host_vault(&app, &host, port, &fingerprint)?;
    } else {
        pin_known_host_file(&known_hosts_path(&app), &host, port, &fingerprint)?;
    }
    Ok(())
}

async fn observed_handshake(
    config: Arc<client::Config>,
    socket: tokio::net::TcpStream,
    handler: TofuHandler,
    route: &'static str,
) -> Result<client::Handle<TofuHandler>, russh::Error> {
    crate::sshlog::note(format!(
        "route={route} local={:?} peer={:?} nodelay={:?} phase=identification-and-kex",
        socket.local_addr().ok(), socket.peer_addr().ok(), socket.nodelay().ok()
    ));
    let (socket, probe) = crate::ssh_transport::Observed::new(socket);
    // The outer deadline cancels this future. Report counters on cancellation
    // too; otherwise precisely the hanging handshake loses its evidence.
    struct Report {
        probe: crate::ssh_transport::Probe,
        started: std::time::Instant,
        outcome: Option<bool>,
    }
    impl Drop for Report {
        fn drop(&mut self) {
            let snapshot = self.probe.finish();
            crate::sshlog::note(format!(
                "handshake_ok={:?} cancelled={} elapsed_ms={} received={} sent={} server_id={} eof={} io_error={:?}",
                self.outcome, self.outcome.is_none(), self.started.elapsed().as_millis(),
                snapshot.received, snapshot.sent, snapshot.server_id, snapshot.eof, snapshot.io_error
            ));
        }
    }
    let mut report = Report { probe, started: std::time::Instant::now(), outcome: None };
    let result = client::connect_stream(config, socket, handler).await;
    report.outcome = Some(result.is_ok());
    // Freeze before authentication; credentials/terminal data are never counted.
    drop(report);
    result
}

async fn observed_direct_connect(
    config: Arc<client::Config>,
    address: &str,
    handler: TofuHandler,
    route: &'static str,
) -> Result<client::Handle<TofuHandler>, russh::Error> {
    // Same socket/nodelay policy as russh::client::connect, with visible endpoints.
    let socket = tokio::net::TcpStream::connect(address).await?;
    if config.nodelay {
        if let Err(e) = socket.set_nodelay(true) {
            crate::sshlog::note(format!("nodelay_error={:?}", e.kind()));
        }
    }
    observed_handshake(config, socket, handler, route).await
}

#[tauri::command]
pub async fn ssh_connect(
    app: AppHandle,
    state: State<'_, Arc<SessionManager>>,
    vault: State<'_, crate::vault::VaultState>,
    args: ConnectArgs,
) -> Result<ConnectResult, SshError> {
    // Fresh protocol trace for this attempt so a failure shows just its lines.
    crate::sshlog::clear();
    let session_id = Uuid::new_v4().to_string();
    // Keepalive keeps the tunnel warm so idle middleboxes (e.g. a WS proxy in
    // front of a VPN entry) don't close an idle session. keepalive_max = 0 is
    // critical for VPN-tunnelled sessions: a high-latency / lossy cascade can
    // delay or drop keepalive replies, and with a non-zero max russh would
    // force-disconnect after that many unanswered keepalives (KeepaliveTimeout)
    // — the real cause of variable VPN drops. With 0, we never proactively
    // disconnect; a truly dead link is still caught when the TCP socket closes.
    let mut cfg = client::Config::default();
    // russh's BUILT-IN keepalive timer is deliberately OFF: it runs from the
    // moment the session loop starts, i.e. it fires SSH_MSG_GLOBAL_REQUEST
    // ("keepalive@openssh.com") while we are still authenticating. Global
    // requests belong AFTER authentication (RFC 4254); tolerant servers just
    // answer REQUEST_FAILURE, but it is needless noise on a 2FA handshake and
    // a stricter peer or middlebox may object. We keep our OWN keepalive in
    // `run_session_loop`, which by construction only runs post-auth and honours
    // the same user-configurable interval.
    cfg.keepalive_interval = None;
    // Irrelevant while the built-in timer is off, but keep 0 so that re-enabling
    // it can never force-disconnect on missed replies (critical for VPN sessions:
    // a lossy cascade delays keepalive replies — the real cause of variable drops).
    cfg.keepalive_max = 0;
    // Offer legacy algorithms only when the host opted in (old gear Cisco/ESXi).
    cfg.preferred = preferred_for(args.allow_legacy);
    let config = Arc::new(cfg);

    // Establish the transport stream: either a direct TCP connect, or — when
    // the host is flagged "via built-in VPN" — through a local xray SOCKS5
    // proxy that egresses via the chosen node (userspace, no TUN/admin).
    let pending_key: std::sync::Arc<std::sync::Mutex<Option<(String, bool)>>> =
        std::sync::Arc::new(std::sync::Mutex::new(None));
    let handler = TofuHandler {
        host: args.host.clone(),
        port: args.port,
        store_path: known_hosts_path(&app),
        app: app.clone(),
        use_vault: args.encrypt_known_hosts,
        pending: pending_key.clone(),
    };
    // Bound the whole connect phase (TCP/SOCKS connect + russh handshake) so a
    // dead host fails fast instead of hanging for minutes. Separate from the
    // post-connect keepalive timeout configured above.
    let timeout = establish_timeout(&args);
    let phase = std::sync::atomic::AtomicUsize::new(0);
    let phases = ["transport-start", "system-vpn-start", "corporate-vpn-start", "xray-start", "xray-socks-ready", "socks-connect", "ssh-identification-and-kex", "tcp-and-ssh-handshake"];
    let route = if args.l2tp.is_some() { "system-l2tp" }
        else if args.corp_vpn.is_some() { "openconnect-socks" }
        else if args.vpn.is_some() { "xray-socks" } else { "direct" };
    crate::sshlog::note(format!("attempt={session_id} route={route} target={}:{} timeout_s={}",
        args.host, args.port, timeout.as_secs()));
    let establish = async {
        if let Some(l2) = &args.l2tp {
            // Bring up the SHARED system L2TP/IPsec VPN, then connect DIRECT — the
            // OS routes the host over the (split-tunnel) VPN. No SOCKS.
            phase.store(1, std::sync::atomic::Ordering::Relaxed);
            let guard = crate::l2tp::acquire_system_vpn(
                &app,
                &l2.profile,
                &l2.password,
                &args.host,
            )
            .await
            .map_err(SshError::Other)?;
            let addr = format!("{}:{}", args.host, args.port);
            let session = observed_direct_connect(config, addr.as_str(), handler, "system-l2tp").await?;
            Ok::<_, SshError>((session, crate::vpn::TransportHold::System(guard)))
        } else if let Some(corp) = &args.corp_vpn {
            // Acquire the SHARED corp tunnel (established once per profile, reused
            // by every host on it). On first/failed bring-up this returns
            // openconnect's OWN reason (auth/cert/DNS) — not "host unreachable".
            phase.store(2, std::sync::atomic::Ordering::Relaxed);
            let guard = crate::vpn::acquire_tunnel(&app, &corp.profile, &corp.password)
                .await
                .map_err(SshError::Other)?;
            let proxy = format!("127.0.0.1:{}", guard.socks_port);
            phase.store(5, std::sync::atomic::Ordering::Relaxed);
            let stream = socks_connect_with_retry(proxy.as_str(), &args.host, args.port)
                .await
                .map_err(|e| SshError::Other(format!("socks connect: {e}")))?;
            phase.store(6, std::sync::atomic::Ordering::Relaxed);
            let session =
                observed_handshake(config, stream.into_inner(), handler, "openconnect-socks").await?;
            Ok::<_, SshError>((session, crate::vpn::TransportHold::Corp(guard)))
        } else if let Some(node) = &args.vpn {
            let socks_port = free_local_port()?;
            phase.store(3, std::sync::atomic::Ordering::Relaxed);
            let mut child = crate::vpn::spawn_xray(node, socks_port)
                .map_err(|e| SshError::Other(format!("xray spawn: {e}")))?;
            phase.store(4, std::sync::atomic::Ordering::Relaxed);
            // Fail fast when the sidecar exits; a dead proxy must not become a
            // misleading generic SSH timeout. Child is still killed on drop.
            loop {
                if let Some(status) = child.try_wait()? {
                    return Err(SshError::Other(format!("VPN xray exited before SOCKS readiness: {status}")));
                }
                if tokio::net::TcpStream::connect(("127.0.0.1", socks_port)).await.is_ok() { break; }
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
            let proxy = format!("127.0.0.1:{socks_port}");
            phase.store(5, std::sync::atomic::Ordering::Relaxed);
            let stream = socks_connect_with_retry(proxy.as_str(), &args.host, args.port)
                .await
                .map_err(|e| SshError::Other(format!("socks connect: {e}")))?;
            phase.store(6, std::sync::atomic::Ordering::Relaxed);
            let session =
                observed_handshake(config, stream.into_inner(), handler, "xray-socks").await?;
            Ok::<_, SshError>((session, crate::vpn::TransportHold::Xray(child)))
        } else {
            let addr = format!("{}:{}", args.host, args.port);
            phase.store(7, std::sync::atomic::Ordering::Relaxed);
            let session = observed_direct_connect(config, addr.as_str(), handler, "direct").await?;
            Ok((session, crate::vpn::TransportHold::None))
        }
    };
    let (mut session, transport_hold) = match tokio::time::timeout(timeout, establish).await {
        Ok(Ok(v)) => v,
        Ok(Err(e)) => {
            // Handshake failed. If it was a host-key rejection (new key that
            // couldn't auto-pin, or a CHANGED key), surface the fingerprint so
            // the UI can prompt the user to accept it and re-connect.
            if let Some((fingerprint, changed)) =
                pending_key.lock().unwrap_or_else(|x| x.into_inner()).take()
            {
                return Err(SshError::HostKeyUnverified {
                    host: args.host.clone(),
                    port: args.port,
                    fingerprint,
                    changed,
                });
            }
            return Err(e);
        }
        Err(_) => {
            return Err(SshError::Other(format!(
                "connection timed out after {}s (route={route}, stage={}, target={}:{})",
                timeout.as_secs(), phases[phase.load(std::sync::atomic::Ordering::Relaxed)], args.host, args.port
            )))
        }
    };

    crate::sshlog::note("phase=authentication".into());
    let auth_ok = match &args.auth {
        AuthMethod::Password { password } => {
            authenticate(&mut session, &args.user, password, &app, &session_id).await?
        }
        AuthMethod::Key { path, passphrase, content } => {
            // Prefer in-memory key TEXT (mobile: file picker gives a content-URI
            // std::fs can't open); fall back to reading the file path (desktop).
            let key = match content.as_deref().filter(|s| !s.trim().is_empty()) {
                Some(text) => russh::keys::decode_secret_key(text, passphrase.as_deref())?,
                None => russh::keys::load_secret_key(path, passphrase.as_deref())?,
            };
            session
                .authenticate_publickey(
                    &args.user,
                    russh::keys::PrivateKeyWithHashAlg::new(
                        Arc::new(key),
                        session.best_supported_rsa_hash().await?.flatten(),
                    ),
                )
                .await?
                .success()
        }
        AuthMethod::Vault { key } => {
            // Resolve secret from our in-memory vault (must be unlocked).
            let secret = crate::vault::resolve(&vault, key)
                .map_err(|e| SshError::Other(e.to_string()))?;
            authenticate(&mut session, &args.user, &secret, &app, &session_id).await?
        }
    };
    if !auth_ok {
        crate::sshlog::note("phase=authentication-rejected".into());
        return Err(SshError::AuthFailed);
    }

    // Past this point authentication has SUCCEEDED. Any failure here is the
    // server refusing/killing the session, so map it to PostAuthClosed instead
    // of a bare protocol error — otherwise the user sees "Disconnected" and
    // reasonably assumes their 2FA code was wrong (it was not).
    crate::sshlog::note("phase=authenticated-opening-channel".into());
    let mut channel = session
        .channel_open_session()
        .await
        .map_err(|e| SshError::PostAuthClosed { stage: "channel-open", detail: e.to_string() })?;
    let cols = args.cols.unwrap_or(80);
    let rows = args.rows.unwrap_or(24);
    channel
        .request_pty(false, "xterm-256color", cols as u32, rows as u32, 0, 0, &[])
        .await
        .map_err(|e| SshError::PostAuthClosed { stage: "pty", detail: e.to_string() })?;
    channel
        .request_shell(false)
        .await
        .map_err(|e| SshError::PostAuthClosed { stage: "shell", detail: e.to_string() })?;

    let (tx, mut rx) = mpsc::unbounded_channel::<SessionCommand>();
    let gate = Arc::new(Mutex::new(OutputGate::Buffering(Vec::new())));
    state.sessions.lock().await.insert(
        session_id.clone(),
        ActiveSession {
            sender: tx.clone(),
            gate: gate.clone(),
            _transport: transport_hold,
        },
    );

    // Register the recorder BEFORE spawning the output loop so the very first
    // server bytes (banner/prompt) are captured. No-op/false if not requested
    // or history isn't set up.
    let recording = if args.record_history {
        crate::history::start_recording(
            &app,
            &session_id,
            args.history_host_id.clone().unwrap_or_default(),
            args.history_label.clone().unwrap_or_default(),
            cols,
            rows,
            args.history_mode.clone().unwrap_or_else(|| "light".into()),
        )
    } else {
        false
    };

    let sid = session_id.clone();
    let app_handle = app.clone();
    let manager = state.inner().clone();
    // Post-auth keepalive interval (0/absent → DEFAULT_KEEPALIVE_SECS).
    let ka = keepalive_interval(args.keepalive);

    tokio::spawn(async move {
        let close_reason = run_session_loop(
            &app_handle,
            &sid,
            &mut channel,
            &mut rx,
            session,
            gate,
            ka,
        )
        .await;
        manager.sessions.lock().await.remove(&sid);
        // Flush + seal the recording for this session (no-op if not recording).
        crate::history::finalize_session(&app_handle, &sid);
        let _ = app_handle.emit(
            "ssh-closed",
            ClosedEvent {
                session_id: sid,
                reason: close_reason,
            },
        );
    });

    Ok(ConnectResult { session_id, recording })
}

#[derive(Clone, Serialize)]
pub(crate) struct DataEvent {
    pub(crate) session_id: String,
    pub(crate) data: Vec<u8>,
}

#[derive(Clone, Serialize)]
pub(crate) struct ClosedEvent {
    pub(crate) session_id: String,
    pub(crate) reason: String,
}

async fn run_session_loop(
    app: &AppHandle,
    sid: &str,
    channel: &mut russh::Channel<client::Msg>,
    rx: &mut mpsc::UnboundedReceiver<SessionCommand>,
    session: client::Handle<TofuHandler>,
    gate: Arc<Mutex<OutputGate>>,
    // Post-auth keepalive interval (user-configurable; russh's built-in timer
    // is off — see the client::Config comment in `connect`).
    ka_interval: std::time::Duration,
) -> String {
    // Emit-or-buffer for ssh-data. Atomic under the gate Mutex so that
    // `ssh_ready` either sees this push (and flushes it) or runs first
    // and we hit the Ready branch — no event is lost between them.
    async fn ship(
        app: &AppHandle,
        sid: &str,
        gate: &Mutex<OutputGate>,
        bytes: Vec<u8>,
    ) {
        // Feed the (optional) history recorder before we hand the bytes off to
        // the frontend — a no-op unless this session is being recorded. Does NOT
        // delay display: the emit/buffer happens right after.
        crate::history::record_output(app, sid, &bytes);
        let mut g = gate.lock().await;
        match &mut *g {
            OutputGate::Buffering(buf) => buf.push(bytes),
            OutputGate::Ready => {
                drop(g);
                let _ = app.emit(
                    "ssh-data",
                    DataEvent {
                        session_id: sid.to_string(),
                        data: bytes,
                    },
                );
            }
        }
    }

    // Explicit application-level keepalive. russh's built-in client keepalive
    // timer didn't keep VPN-tunnelled (WS-proxied) sessions alive in practice,
    // so we drive it ourselves: every 25s send keepalive@openssh.com (want_reply)
    // via the Handle's Msg channel — the server's reply generates bidirectional
    // traffic that resets the WS proxy's ~60s idle timeout. Harmless for direct
    // sessions too. First tick is immediate; consume it so we don't fire at t=0.
    let mut keepalive = tokio::time::interval(ka_interval);
    keepalive.tick().await;

    loop {
        tokio::select! {
            _ = keepalive.tick() => {
                let _ = session.send_keepalive(true).await;
            }
            cmd = rx.recv() => {
                let Some(cmd) = cmd else { return "channel closed".into(); };
                match cmd {
                    SessionCommand::Data(bytes) => {
                        if let Err(e) = channel.data(bytes.as_slice()).await {
                            return format!("send error: {e}");
                        }
                    }
                    SessionCommand::Resize { cols, rows } => {
                        if let Err(e) = channel.window_change(cols as u32, rows as u32, 0, 0).await {
                            return format!("resize error: {e}");
                        }
                    }
                    SessionCommand::Disconnect => {
                        let _ = channel.eof().await;
                        let _ = session.disconnect(Disconnect::ByApplication, "user closed", "en").await;
                        return "user disconnected".into();
                    }
                }
            }
            msg = channel.wait() => {
                let Some(msg) = msg else { return "server closed channel".into(); };
                match msg {
                    ChannelMsg::Data { data } => {
                        ship(app, sid, &gate, data.to_vec()).await;
                    }
                    ChannelMsg::ExtendedData { data, .. } => {
                        // stderr arrives here in some shells; merge into the same stream
                        ship(app, sid, &gate, data.to_vec()).await;
                    }
                    ChannelMsg::ExitStatus { exit_status } => {
                        return format!("exit status {exit_status}");
                    }
                    ChannelMsg::Eof | ChannelMsg::Close => {
                        return "channel eof/close".into();
                    }
                    _ => {}
                }
            }
        }
    }
}

#[tauri::command]
pub async fn ssh_send(
    state: State<'_, Arc<SessionManager>>,
    session_id: String,
    data: Vec<u8>,
) -> Result<(), SshError> {
    let sessions = state.sessions.lock().await;
    let s = sessions
        .get(&session_id)
        .ok_or_else(|| SshError::SessionNotFound(session_id.clone()))?;
    s.sender
        .send(SessionCommand::Data(data))
        .map_err(|e| SshError::Other(e.to_string()))?;
    Ok(())
}

#[tauri::command]
pub async fn ssh_resize(
    state: State<'_, Arc<SessionManager>>,
    session_id: String,
    cols: u16,
    rows: u16,
) -> Result<(), SshError> {
    let sessions = state.sessions.lock().await;
    let s = sessions
        .get(&session_id)
        .ok_or_else(|| SshError::SessionNotFound(session_id.clone()))?;
    s.sender
        .send(SessionCommand::Resize { cols, rows })
        .map_err(|e| SshError::Other(e.to_string()))?;
    Ok(())
}

/// Signal that the frontend's `listen('ssh-data')` handler is attached and
/// ready to receive events. Backend flushes any buffered output through
/// the same `ssh-data` channel, then switches to direct emit. Idempotent.
#[tauri::command]
pub async fn ssh_ready<R: Runtime>(
    app: AppHandle<R>,
    state: State<'_, Arc<SessionManager>>,
    session_id: String,
) -> Result<(), SshError> {
    let gate = {
        let sessions = state.sessions.lock().await;
        let s = sessions
            .get(&session_id)
            .ok_or_else(|| SshError::SessionNotFound(session_id.clone()))?;
        s.gate.clone()
    };
    let mut g = gate.lock().await;
    let buffered = match std::mem::replace(&mut *g, OutputGate::Ready) {
        OutputGate::Buffering(v) => v,
        OutputGate::Ready => return Ok(()),
    };
    drop(g);
    for bytes in buffered {
        let _ = app.emit(
            "ssh-data",
            DataEvent {
                session_id: session_id.clone(),
                data: bytes,
            },
        );
    }
    Ok(())
}

#[tauri::command]
pub async fn ssh_disconnect(
    state: State<'_, Arc<SessionManager>>,
    session_id: String,
) -> Result<(), SshError> {
    let sessions = state.sessions.lock().await;
    let s = sessions
        .get(&session_id)
        .ok_or_else(|| SshError::SessionNotFound(session_id.clone()))?;
    let _ = s.sender.send(SessionCommand::Disconnect);
    Ok(())
}
