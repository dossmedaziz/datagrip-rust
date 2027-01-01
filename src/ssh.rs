//! SSH local port forwarding with strict host key checking.

use crate::config::{ConnConfig, Secrets, SshAuth, SshConfig};
use crate::db::Error;
use russh::client::{self, AuthResult, Handle, KeyboardInteractiveAuthResponse};
use russh::keys::{self, HashAlg, PrivateKeyWithHashAlg, PublicKey, PublicKeyOrCertificate, agent};
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::net::TcpListener;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

/// Shown to the user the first time a server is seen.
#[derive(Clone, Debug)]
pub struct HostKeyPrompt {
    pub host: String,
    pub port: u16,
    pub fingerprint: String,
    pub algorithm: String,
    /// The server is known, but under another type of key.
    pub other_type_known: bool,
    key: PublicKey,
}

fn known_hosts() -> PathBuf {
    std::env::var_os("BURROW_KNOWN_HOSTS")
        .map(PathBuf::from)
        .or_else(|| crate::config::home().map(|h| h.join(".ssh/known_hosts")))
        .unwrap_or_default()
}

pub fn trust(p: &HostKeyPrompt) -> Result<(), String> {
    keys::known_hosts::learn_known_hosts_path(&p.host, p.port, &p.key, known_hosts()).map_err(|e| e.to_string())
}

struct Verifier {
    host: String,
    port: u16,
}

#[derive(Debug)]
enum HandlerError {
    Ssh(russh::Error),
    App(Error),
}
impl From<russh::Error> for HandlerError {
    fn from(e: russh::Error) -> Self {
        Self::Ssh(e)
    }
}

impl client::Handler for Verifier {
    type Error = HandlerError;

    async fn check_server_key(&mut self, presented: &PublicKeyOrCertificate) -> Result<bool, HandlerError> {
        let key = match presented {
            PublicKeyOrCertificate::PublicKey { key, .. } => key.clone(),
            PublicKeyOrCertificate::Certificate(c) => PublicKey::new(c.public_key().clone(), ""),
        };
        match keys::check_known_hosts_path(&self.host, self.port, &key, known_hosts()) {
            Ok(true) => Ok(true),
            Ok(false) => {
                let other = keys::known_hosts::known_host_keys_path(&self.host, self.port, known_hosts())
                    .is_ok_and(|k| !k.is_empty());
                Err(HandlerError::App(Error::UnknownHostKey(Box::new(HostKeyPrompt {
                    host: self.host.clone(),
                    port: self.port,
                    fingerprint: key.fingerprint(HashAlg::Sha256).to_string(),
                    algorithm: key.algorithm().to_string(),
                    other_type_known: other,
                    key,
                }))))
            }
            Err(keys::Error::KeyChanged { line }) => Err(HandlerError::App(Error::msg(format!(
                "The SSH host key of {} has CHANGED (known_hosts line {line}). Someone may be intercepting the \
                 connection, so it was refused. If you know the server was reinstalled, remove that line from {} and retry.",
                self.host,
                known_hosts().display()
            )))),
            Err(e) => Err(HandlerError::App(Error::msg(format!("Could not check known_hosts: {e}")))),
        }
    }
}

fn expand(path: &str) -> PathBuf {
    match (path.strip_prefix("~/"), crate::config::home()) {
        (Some(rest), Some(h)) => h.join(rest),
        _ => PathBuf::from(path),
    }
}

async fn open(cfg: &SshConfig, secret: &str) -> Result<Handle<Verifier>, Error> {
    let host = cfg.host.trim();
    if host.is_empty() || cfg.user.trim().is_empty() {
        return Err(Error::msg("SSH host and user are required"));
    }
    let mut config = client::Config::default();
    config.keepalive_interval = Some(Duration::from_secs(20));
    config.keepalive_max = 3;
    config.nodelay = true;
    // Ask first for the key types we already know, as OpenSSH does.
    if let Ok(known) = keys::known_hosts::known_host_keys_path(host, cfg.port, known_hosts()) {
        let known: Vec<_> = known.into_iter().map(|(_, k)| k.algorithm()).collect();
        let mut order = config.preferred.key.to_vec();
        let same = |a: &keys::Algorithm| {
            known.iter().any(|k| k == a || (matches!(k, keys::Algorithm::Rsa { .. }) && matches!(a, keys::Algorithm::Rsa { .. })))
        };
        order.sort_by_key(|a| !same(a));
        config.preferred.key = order.into();
    }
    let verifier = Verifier { host: host.to_string(), port: cfg.port };
    let connect = client::connect(Arc::new(config), (host, cfg.port), verifier);
    let mut h = match tokio::time::timeout(CONNECT_TIMEOUT, connect).await {
        Err(_) => return Err(Error::msg(format!("SSH: connecting to {host}:{} timed out", cfg.port))),
        Ok(Err(HandlerError::App(e))) => return Err(e),
        Ok(Err(HandlerError::Ssh(e))) => return Err(Error::msg(format!("SSH: cannot connect to {host}:{}: {e}", cfg.port))),
        Ok(Ok(h)) => h,
    };
    match tokio::time::timeout(CONNECT_TIMEOUT, authenticate(&mut h, cfg, secret)).await {
        Err(_) => Err(Error::msg("SSH: authentication timed out")),
        Ok(r) => r.map(|()| h),
    }
}

async fn authenticate(h: &mut Handle<Verifier>, cfg: &SshConfig, secret: &str) -> Result<(), Error> {
    let ssh = |e: russh::Error| Error::msg(format!("SSH: {e}"));
    let user = cfg.user.trim();
    match cfg.auth {
        SshAuth::Password => {
            if h.authenticate_password(user, secret).await.map_err(ssh)?.success() {
                return Ok(());
            }
            // Many servers only offer the password prompt through keyboard-interactive.
            let mut r = h.authenticate_keyboard_interactive_start(user, None::<String>).await.map_err(ssh)?;
            for _ in 0..5 {
                match r {
                    KeyboardInteractiveAuthResponse::Success => return Ok(()),
                    KeyboardInteractiveAuthResponse::Failure { .. } => break,
                    KeyboardInteractiveAuthResponse::InfoRequest { prompts, .. } => {
                        let answers = prompts.iter().map(|_| secret.to_string()).collect();
                        r = h.authenticate_keyboard_interactive_respond(answers).await.map_err(ssh)?;
                    }
                }
            }
            Err(Error::msg(format!("SSH: wrong password for {user}, or password login is disabled")))
        }
        SshAuth::Key => {
            let path = expand(cfg.key_path.trim());
            let pass = (!secret.is_empty()).then_some(secret);
            let key = keys::load_secret_key(&path, pass).map_err(|e| match e {
                keys::Error::IO(e) if e.kind() == std::io::ErrorKind::PermissionDenied && crate::config::in_snap() => Error::msg(format!(
                    "SSH: Burrow is not allowed to read {} yet. Run this once in a terminal, then try again:\nsudo snap connect {}:ssh-keys",
                    path.display(),
                    crate::config::SNAP
                )),
                keys::Error::KeyIsEncrypted => Error::msg(format!("SSH: {} needs its passphrase", path.display())),
                e if pass.is_some() => Error::msg(format!("SSH: cannot open {} (wrong passphrase?): {e}", path.display())),
                e => Error::msg(format!("SSH: cannot read private key {}: {e}", path.display())),
            })?;
            let hash = rsa_hash(h).await;
            let r = h.authenticate_publickey(user, PrivateKeyWithHashAlg::new(Arc::new(key), hash)).await.map_err(ssh)?;
            accepted(r, || format!("SSH: the server rejected key {} for user {user}", path.display()))
        }
        SshAuth::Agent => {
            let mut a = agent::client::AgentClient::connect_env()
                .await
                .map_err(|e| Error::msg(format!("SSH: no running ssh-agent: {e}")))?;
            let ids = a.request_identities().await.map_err(|e| Error::msg(format!("SSH agent: {e}")))?;
            if ids.is_empty() {
                return Err(Error::msg("SSH: the agent holds no keys. Add one with ssh-add"));
            }
            let hash = rsa_hash(h).await;
            for id in ids {
                let agent::AgentIdentity::PublicKey { key, .. } = id else { continue };
                let hash = if key.algorithm().is_rsa() { hash } else { None };
                if let Ok(r) = h.authenticate_publickey_with(user, key, hash, &mut a).await
                    && r.success()
                {
                    return Ok(());
                }
            }
            Err(Error::msg(format!("SSH: the server rejected every key in the agent for user {user}")))
        }
    }
}

async fn rsa_hash(h: &Handle<Verifier>) -> Option<HashAlg> {
    // If the server does not say, SHA-256 is accepted by every maintained SSH server.
    h.best_supported_rsa_hash().await.ok().flatten().unwrap_or(Some(HashAlg::Sha256))
}

fn accepted(r: AuthResult, msg: impl Fn() -> String) -> Result<(), Error> {
    if r.success() { Ok(()) } else { Err(Error::msg(msg())) }
}

pub struct Tunnel {
    pub local_port: u16,
    handle: Arc<Handle<Verifier>>,
    accept: tokio::task::AbortHandle,
    config: (SshConfig, String, u16),
    last_error: Arc<Mutex<Option<String>>>,
}

impl Tunnel {
    /// Why the most recent forwarded connection failed, if it did.
    pub fn take_error(&self) -> Option<String> {
        self.last_error.lock().unwrap().take()
    }
}

impl Drop for Tunnel {
    fn drop(&mut self) {
        self.accept.abort();
    }
}

async fn start(cfg: &ConnConfig, secrets: &Secrets) -> Result<Tunnel, Error> {
    let handle = Arc::new(open(&cfg.ssh, &secrets.ssh_secret).await?);
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.map_err(|e| Error::msg(format!("SSH tunnel: {e}")))?;
    let local_port = listener.local_addr().map_err(|e| Error::msg(e.to_string()))?.port();
    let last_error = Arc::new(Mutex::new(None));
    let (h, errs, host, port) = (handle.clone(), last_error.clone(), cfg.host.trim().to_string(), cfg.port);
    let task = tokio::spawn(async move {
        loop {
            let Ok((mut tcp, peer)) = listener.accept().await else {
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            };
            let _ = tcp.set_nodelay(true);
            let (h, errs, host) = (h.clone(), errs.clone(), host.clone());
            tokio::spawn(async move {
                match h.channel_open_direct_tcpip(host.clone(), port as u32, "127.0.0.1", peer.port() as u32).await {
                    Ok(ch) => {
                        let _ = tokio::io::copy_bidirectional(&mut tcp, &mut ch.into_stream()).await;
                    }
                    Err(e) => {
                        *errs.lock().unwrap() =
                            Some(format!("the SSH server could not reach {host}:{port} ({e}). The host is resolved from the SSH server, so use localhost if the database runs on it"));
                    }
                }
            });
        }
    });
    Ok(Tunnel {
        local_port,
        handle,
        accept: task.abort_handle(),
        config: (cfg.ssh.clone(), cfg.host.clone(), cfg.port),
        last_error,
    })
}

type Slot = Arc<tokio::sync::Mutex<Option<Arc<Tunnel>>>>;

/// One tunnel per connection, shared by all its sessions and reopened when it dies.
#[derive(Default)]
pub struct Tunnels(Mutex<HashMap<String, Slot>>);

impl Tunnels {
    pub async fn get(&self, cfg: &ConnConfig, secrets: &Secrets) -> Result<Arc<Tunnel>, Error> {
        let slot = self.0.lock().unwrap().entry(cfg.id.clone()).or_default().clone();
        let mut slot = slot.lock().await;
        if let Some(t) = &*slot
            && !t.handle.is_closed()
            && t.config == (cfg.ssh.clone(), cfg.host.clone(), cfg.port)
        {
            return Ok(t.clone());
        }
        *slot = None;
        let t = Arc::new(start(cfg, secrets).await?);
        *slot = Some(t.clone());
        Ok(t)
    }

    pub fn close(&self, id: &str) {
        self.0.lock().unwrap().remove(id);
    }
}
