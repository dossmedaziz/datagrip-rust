//! Saved connections, application state on disk, and secrets.

use crate::sql::Dialect;
use serde::{Deserialize, Serialize};
use std::{collections::BTreeSet, io, io::Write, path::PathBuf};

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize, Default)]
pub enum TlsMode {
    Disable,
    /// Use TLS if the server offers it, otherwise continue unencrypted.
    #[default]
    Prefer,
    /// Encrypt, but accept any certificate.
    Require,
    /// Encrypt and verify certificate and host name.
    Verify,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize, Default)]
pub enum SshAuth {
    #[default]
    Key,
    Password,
    Agent,
}

#[derive(Clone, PartialEq, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct SshConfig {
    pub enabled: bool,
    pub host: String,
    pub port: u16,
    pub user: String,
    pub auth: SshAuth,
    pub key_path: String,
}

impl Default for SshConfig {
    fn default() -> Self {
        Self { enabled: false, host: String::new(), port: 22, user: String::new(), auth: SshAuth::Key, key_path: "~/.ssh/id_ed25519".into() }
    }
}

#[derive(Clone, PartialEq, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct ConnConfig {
    pub id: String,
    pub name: String,
    pub dialect: Dialect,
    pub host: String,
    pub port: u16,
    pub user: String,
    pub database: String,
    /// SQLite: the full path of the database. Nothing about servers applies then.
    pub file: String,
    pub tls: TlsMode,
    pub ca_path: String,
    pub ssh: SshConfig,
    pub read_only: bool,
    pub save_password: bool,
}

impl Default for ConnConfig {
    fn default() -> Self {
        Self {
            id: new_id(),
            name: String::new(),
            dialect: Dialect::Postgres,
            host: "localhost".into(),
            port: 5432,
            user: "postgres".into(),
            database: String::new(),
            file: String::new(),
            tls: TlsMode::Prefer,
            ca_path: String::new(),
            ssh: SshConfig::default(),
            read_only: false,
            save_password: true,
        }
    }
}

impl ConnConfig {
    pub fn title(&self) -> String {
        if !self.name.trim().is_empty() {
            self.name.clone()
        } else if self.dialect == Dialect::Sqlite {
            std::path::Path::new(self.file.trim()).file_name().unwrap_or_default().to_string_lossy().into_owned()
        } else {
            format!("{}@{}", self.user, self.host)
        }
    }

    /// The database in use when none was chosen. Empty for a MySQL server as a whole.
    pub fn default_db(&self) -> &str {
        match self.dialect {
            Dialect::Sqlite => "main",
            Dialect::Postgres if self.database.trim().is_empty() => "postgres",
            _ => self.database.trim(),
        }
    }
}

pub fn new_id() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    format!("{:x}", SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos()))
}

#[derive(Clone, Default, PartialEq)]
pub struct Secrets {
    pub db_password: String,
    /// SSH password or key passphrase.
    pub ssh_secret: String,
}

impl std::fmt::Debug for Secrets {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Secrets(..)")
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct SavedConsole {
    pub conn_id: String,
    pub database: String,
    pub title: String,
    pub text: String,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct State {
    pub dark: bool,
    pub row_limit: usize,
    pub zoom: f32,
    pub consoles: Vec<SavedConsole>,
    /// Connections that turned out to be MariaDB rather than MySQL, by id.
    pub mariadb: BTreeSet<String>,
}

impl Default for State {
    fn default() -> Self {
        Self { dark: true, row_limit: 500, zoom: 1.0, consoles: vec![], mariadb: BTreeSet::new() }
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct HistoryItem {
    pub at: u64,
    pub conn: String,
    pub database: String,
    pub sql: String,
    pub ok: bool,
    pub ms: u64,
}

/// The name in the Snap Store, where `burrow` was taken.
pub const SNAP: &str = "burrow-db";

/// Whether this is the snap, which may only see what its user allows.
pub fn in_snap() -> bool {
    std::env::var_os("SNAP_NAME").is_some_and(|n| n == SNAP)
}

/// The user's own home folder. In a snap, `HOME` is a folder of the snap itself.
pub fn home() -> Option<PathBuf> {
    std::env::var_os("SNAP_REAL_HOME").filter(|h| in_snap() && !h.is_empty()).map(PathBuf::from).or_else(dirs::home_dir)
}

pub fn downloads() -> Option<PathBuf> {
    // The snap's own settings for these folders can point into the snap.
    let real = || home().map(|h| h.join("Downloads")).filter(|d| d.is_dir()).or_else(home);
    if in_snap() { dirs::download_dir().filter(|d| home().is_some_and(|h| d.starts_with(&h) && !d.starts_with(h.join("snap")))).or_else(real) } else { dirs::download_dir() }
}

pub fn dir() -> PathBuf {
    std::env::var_os("BURROW_CONFIG_DIR")
        .map(PathBuf::from)
        .or_else(|| dirs::config_dir().map(|d| d.join("burrow")))
        .unwrap_or_else(|| PathBuf::from(".burrow"))
}

/// Write atomically, readable only by the owner.
fn write_private(name: &str, data: &[u8]) -> io::Result<()> {
    let d = dir();
    std::fs::create_dir_all(&d)?;
    let tmp = d.join(format!("{name}.tmp"));
    let mut f = open_private(&tmp, false)?;
    f.write_all(data)?;
    f.sync_all()?;
    std::fs::rename(tmp, d.join(name))
}

fn open_private(path: &std::path::Path, append: bool) -> io::Result<std::fs::File> {
    let mut o = std::fs::OpenOptions::new();
    o.create(true).write(true).append(append).truncate(!append);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600);
    }
    o.open(path)
}

fn load<T: serde::de::DeserializeOwned + Default>(name: &str) -> Result<T, String> {
    let path = dir().join(name);
    match std::fs::read(&path) {
        Ok(b) => serde_json::from_slice(&b).map_err(|e| {
            // Never overwrite a file we could not understand.
            let keep = path.with_extension("json.broken");
            let _ = std::fs::copy(&path, &keep);
            format!("Could not read {}: {e}. A copy was kept at {}", path.display(), keep.display())
        }),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(T::default()),
        Err(e) => Err(format!("Could not read {}: {e}", path.display())),
    }
}

pub fn load_connections() -> Result<Vec<ConnConfig>, String> {
    load("connections.json")
}
pub fn save_connections(c: &[ConnConfig]) -> io::Result<()> {
    write_private("connections.json", &serde_json::to_vec_pretty(c)?)
}
pub fn load_state() -> Result<State, String> {
    load("state.json")
}
pub fn save_state(s: &State) -> io::Result<()> {
    write_private("state.json", &serde_json::to_vec(s)?)
}

const HISTORY_KEEP: usize = 1000;

pub fn append_history(h: &HistoryItem) -> io::Result<()> {
    std::fs::create_dir_all(dir())?;
    let mut line = serde_json::to_vec(h)?;
    line.push(b'\n');
    open_private(&dir().join("history.jsonl"), true)?.write_all(&line)
}

/// Newest first. Also trims the file when it has grown well past the limit.
pub fn load_history() -> Vec<HistoryItem> {
    let text = std::fs::read_to_string(dir().join("history.jsonl")).unwrap_or_default();
    let lines: Vec<&str> = text.lines().collect();
    if lines.len() > HISTORY_KEEP * 2 {
        let keep = lines[lines.len() - HISTORY_KEEP..].join("\n") + "\n";
        let _ = write_private("history.jsonl", keep.as_bytes());
    }
    lines.iter().rev().take(HISTORY_KEEP).filter_map(|l| serde_json::from_str(l).ok()).collect()
}

/// Secrets live in the desktop keyring (GNOME Keyring, KWallet), never in our files.
/// These calls block, so run them off the UI thread.
pub mod keyring_store {
    use super::Secrets;
    const SERVICE: &str = "burrow";

    fn entry(id: &str, what: &str) -> Result<keyring::v1::Entry, String> {
        keyring::v1::Entry::new(SERVICE, &format!("{id}:{what}")).map_err(|e| e.to_string())
    }
    fn put(id: &str, what: &str, v: &str) -> Result<(), String> {
        let e = entry(id, what)?;
        if v.is_empty() {
            match e.delete_credential() {
                Ok(()) | Err(keyring::v1::Error::NoEntry) => Ok(()),
                Err(e) => Err(e.to_string()),
            }
        } else {
            e.set_password(v).map_err(|e| e.to_string())
        }
    }
    fn get(id: &str, what: &str) -> Result<Option<String>, String> {
        match entry(id, what)?.get_password() {
            Ok(p) => Ok(Some(p)),
            Err(keyring::v1::Error::NoEntry) => Ok(None),
            Err(e) => Err(e.to_string()),
        }
    }
    pub fn save(id: &str, s: &Secrets) -> Result<(), String> {
        put(id, "db", &s.db_password)?;
        put(id, "ssh", &s.ssh_secret)
    }
    pub fn load(id: &str) -> Result<Secrets, String> {
        Ok(Secrets { db_password: get(id, "db")?.unwrap_or_default(), ssh_secret: get(id, "ssh")?.unwrap_or_default() })
    }
    pub fn delete(id: &str) -> Result<(), String> {
        save(id, &Secrets::default())
    }
}
