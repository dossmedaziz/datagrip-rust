//! Database sessions. A `Session` owns one server connection and runs one job at a time.

pub mod dump;
pub mod lite;
pub mod meta;
pub mod my;
pub mod pg;
mod script;

use crate::config::{ConnConfig, Secrets};
use crate::sql::{self, Dialect};
use crate::ssh::{HostKeyPrompt, Tunnel, Tunnels};
use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::sync::Notify;

pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// Text kept per result. Protects memory when a few rows hold enormous values.
pub const MAX_RESULT_BYTES: usize = 128 << 20;

#[derive(Clone, Debug)]
pub enum Error {
    Db(DbError),
    UnknownHostKey(Box<HostKeyPrompt>),
    Cancelled,
}

#[derive(Clone, Debug, Default)]
pub struct DbError {
    pub message: String,
    pub code: String,
    pub detail: String,
    pub hint: String,
    /// Byte offset into the statement text.
    pub position: Option<usize>,
}

impl Error {
    pub fn msg(m: impl Into<String>) -> Self {
        Error::Db(DbError { message: m.into(), ..Default::default() })
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Db(e) => {
                if !e.code.is_empty() {
                    write!(f, "[{}] ", e.code)?;
                }
                f.write_str(&e.message)?;
                if !e.detail.is_empty() {
                    write!(f, "\nDetail: {}", e.detail)?;
                }
                if !e.hint.is_empty() {
                    write!(f, "\nHint: {}", e.hint)?;
                }
                Ok(())
            }
            Error::UnknownHostKey(p) => write!(f, "Unknown SSH host key for {}", p.host),
            Error::Cancelled => f.write_str("Cancelled"),
        }
    }
}
impl std::error::Error for Error {}

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Column {
    pub name: String,
    pub type_name: String,
    pub numeric: bool,
    pub binary: bool,
    /// The table column this value was read from; none for expressions.
    pub origin: Option<Origin>,
}

/// Where a result column comes from, as reported by the server.
#[derive(Clone, Debug, PartialEq)]
pub enum Origin {
    Pg { table: u32, column: i16 },
    My { schema: String, table: String, column: String },
    Lite { schema: String, table: String, column: String },
}

/// How SQLite stores a value. There each value has a type of its own, whatever its column says.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Stored {
    /// From a server where the column tells the type
    #[default]
    Any,
    Null,
    Integer,
    Real,
    Text,
    Blob,
    /// Binary data too long to show
    Cut,
}

const NULL_BIT: u32 = 1 << 31;

/// Rows packed into one text buffer: 4 bytes of overhead per cell instead of a heap string each.
#[derive(Clone, Debug, Default)]
pub struct ResultSet {
    pub columns: Vec<Column>,
    data: String,
    ends: Vec<u32>,
    /// SQLite only, otherwise empty.
    stored: Vec<Stored>,
    /// More rows existed than were kept.
    pub truncated: bool,
}

impl ResultSet {
    pub fn new(columns: Vec<Column>) -> Self {
        Self { columns, ..Default::default() }
    }
    pub fn push(&mut self, v: Option<&str>) {
        if let Some(v) = v {
            self.data.push_str(v);
        }
        self.ends.push(self.data.len() as u32 | if v.is_none() { NULL_BIT } else { 0 });
    }
    pub fn push_as(&mut self, v: Option<&String>, kind: Stored) {
        self.push(v.map(String::as_str));
        self.stored.push(kind);
    }
    pub fn stored(&self, row: usize, col: usize) -> Stored {
        self.stored.get(row * self.columns.len() + col).copied().unwrap_or_default()
    }
    pub fn rows(&self) -> usize {
        self.ends.len().checked_div(self.columns.len()).unwrap_or(0)
    }
    pub fn get(&self, row: usize, col: usize) -> Option<&str> {
        let i = row * self.columns.len() + col;
        let end = self.ends[i];
        if end & NULL_BIT != 0 {
            return None;
        }
        let start = if i == 0 { 0 } else { self.ends[i - 1] & !NULL_BIT };
        Some(&self.data[start as usize..end as usize])
    }
    pub fn text(&self, row: usize, col: usize) -> &str {
        self.get(row, col).unwrap_or("")
    }
    pub fn is_full(&self, limit: usize) -> bool {
        self.rows() >= limit || self.data.len() >= MAX_RESULT_BYTES
    }
    pub fn shrink(&mut self) {
        self.data.shrink_to_fit();
        self.ends.shrink_to_fit();
        self.stored.shrink_to_fit();
    }
    pub fn bytes(&self) -> usize {
        self.data.capacity() + self.ends.capacity() * 4 + self.stored.capacity()
    }
}

#[derive(Debug)]
pub enum Output {
    Rows(ResultSet),
    Affected(u64),
}

#[derive(Debug)]
pub struct StmtOutcome {
    pub sql: String,
    /// Offset of the statement in the submitted script.
    pub offset: usize,
    pub elapsed: Duration,
    /// Usually one; a MySQL CALL can return several.
    pub result: Result<Vec<Output>>,
    pub notices: Vec<String>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Txn {
    #[default]
    Idle,
    Open,
    Failed,
}

pub(crate) enum Conn {
    Pg(pg::Pg),
    My(Box<my::My>),
    Lite(lite::Lite),
}

#[derive(Clone)]
pub(crate) enum Canceller {
    Pg(pg::PgCancel),
    My(my::MyCancel),
    Lite(Arc<rusqlite::InterruptHandle>),
}

impl Canceller {
    async fn cancel(&self) {
        let _ = match self {
            Canceller::Pg(c) => tokio::time::timeout(Duration::from_secs(5), c.cancel()).await,
            Canceller::My(c) => tokio::time::timeout(Duration::from_secs(5), c.cancel()).await,
            Canceller::Lite(c) => {
                c.interrupt();
                Ok(())
            }
        };
    }
}

pub struct Session {
    pub config: Arc<ConnConfig>,
    secrets: Secrets,
    /// PostgreSQL: the database connected to. MySQL: the default schema. SQLite: always "main".
    pub database: String,
    /// Report matched instead of changed rows (MySQL), needed to verify grid edits.
    found_rows: bool,
    tunnels: Arc<Tunnels>,
    conn: tokio::sync::Mutex<Option<Conn>>,
    canceller: Mutex<Option<Canceller>>,
    txn: Mutex<Txn>,
    abort: Notify,
}

impl Session {
    pub fn new(config: Arc<ConnConfig>, secrets: Secrets, database: &str, found_rows: bool, tunnels: Arc<Tunnels>) -> Arc<Self> {
        let database = match config.dialect {
            Dialect::Sqlite => config.default_db(),
            _ if database.is_empty() => config.database.trim(),
            _ => database,
        }
        .to_string();
        Arc::new(Self {
            config,
            secrets,
            database,
            found_rows,
            tunnels,
            conn: Default::default(),
            canceller: Default::default(),
            txn: Default::default(),
            abort: Notify::new(),
        })
    }

    pub fn dialect(&self) -> Dialect {
        self.config.dialect
    }

    pub fn txn(&self) -> Txn {
        *self.txn.lock().unwrap()
    }

    /// Ask the server to stop. If it does not react, drop the connection.
    pub async fn cancel(&self) {
        let c = self.canceller.lock().unwrap().clone();
        match c {
            Some(c) => {
                c.cancel().await;
                for _ in 0..30 {
                    if self.conn.try_lock().is_ok() {
                        return;
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                self.abort.notify_waiters();
            }
            None => self.abort.notify_waiters(), // still connecting
        }
    }

    async fn connect(&self) -> Result<Conn> {
        let c = &self.config;
        if c.dialect == Dialect::Sqlite {
            return lite::Lite::connect(c).await.map(Conn::Lite);
        }
        if c.host.trim().is_empty() {
            return Err(Error::msg("Host is empty"));
        }
        let tunnel: Option<Arc<Tunnel>> =
            if c.ssh.enabled { Some(self.tunnels.get(c, &self.secrets).await?) } else { None };
        if let Some(t) = &tunnel {
            t.take_error();
        }
        let port = tunnel.as_ref().map(|t| t.local_port);
        let attempt = async {
            match c.dialect {
                Dialect::Postgres => pg::Pg::connect(c, &self.secrets, &self.database, port).await.map(Conn::Pg),
                Dialect::MySql => {
                    my::My::connect(c, &self.secrets, &self.database, port, self.found_rows).await.map(|m| Conn::My(Box::new(m)))
                }
                Dialect::Sqlite => unreachable!("has no server"),
            }
        };
        let r = tokio::time::timeout(CONNECT_TIMEOUT * 2, attempt)
            .await
            .unwrap_or_else(|_| Err(Error::msg(format!("Connecting to {}:{} timed out", c.host, c.port))));
        r.map_err(|e| match tunnel.and_then(|t| t.take_error()) {
            Some(t) => Error::msg(format!("SSH tunnel is up, but {t}")),
            None => e,
        })
    }

    /// Run `job` with the connection, opening it first when needed.
    async fn with<T>(&self, job: impl AsyncFnOnce(&mut Conn) -> Result<T>) -> Result<T> {
        let mut guard = self.conn.lock().await;
        let work = async {
            let alive = match &*guard {
                Some(Conn::Pg(p)) => !p.is_closed(),
                Some(Conn::My(m)) => !m.is_closed(),
                Some(Conn::Lite(l)) => !l.is_closed(),
                None => false,
            };
            if !alive {
                let lost_txn = guard.take().is_some() && self.txn() != Txn::Idle;
                *self.txn.lock().unwrap() = Txn::Idle;
                *self.canceller.lock().unwrap() = None;
                if lost_txn {
                    return Err(Error::msg(if self.dialect() == Dialect::Sqlite {
                        "The database file was replaced or removed, so the changes in the open transaction are lost. Run again to open the file that is there now"
                    } else {
                        "The connection was lost and the open transaction was rolled back by the server. Run again to reconnect"
                    }));
                }
                let c = self.connect().await?;
                *self.canceller.lock().unwrap() = Some(match &c {
                    Conn::Pg(p) => Canceller::Pg(p.canceller()),
                    Conn::My(m) => Canceller::My(m.canceller()),
                    Conn::Lite(l) => Canceller::Lite(l.canceller()),
                });
                *guard = Some(c);
            }
            job(guard.as_mut().unwrap()).await
        };
        let r = tokio::select! {
            r = work => r,
            _ = self.abort.notified() => {
                *guard = None;
                *self.canceller.lock().unwrap() = None;
                *self.txn.lock().unwrap() = Txn::Idle;
                return Err(Error::Cancelled);
            }
        };
        let txn = match &*guard {
            Some(Conn::Pg(p)) => p.txn,
            Some(Conn::My(m)) => m.txn(),
            Some(Conn::Lite(l)) => l.txn,
            None => Txn::Idle,
        };
        *self.txn.lock().unwrap() = txn;
        r
    }

    /// Check that we can log in; returns the server version.
    pub async fn ping(&self) -> Result<String> {
        let lite = self.dialect() == Dialect::Sqlite;
        let r = self.query(if lite { "select 'SQLite ' || sqlite_version()" } else { "select version()" }).await?;
        // A line of its own for what else is worth knowing
        let warning = self.warning().await.map_or(String::new(), |w| format!("\n{w}"));
        Ok(format!("{}{warning}", r.text(0, 0)))
    }

    /// SQLite: why the database can only be read, when that was not asked for.
    pub async fn warning(&self) -> Option<String> {
        let found = self.with(async |c: &mut Conn| Ok(if let Conn::Lite(l) = c { l.warning.clone() } else { None })).await;
        found.ok().flatten()
    }

    /// Refuse to write to or read from `path` when it is the open SQLite database itself. Even
    /// closing such a file again would take away the locks SQLite holds on it.
    pub(crate) fn not_itself(&self, path: &std::path::Path) -> Result<()> {
        if self.dialect() == Dialect::Sqlite
            && let id @ Some(_) = lite::file_id(path)
            && ["", "-wal", "-shm", "-journal"].iter().any(|x| lite::file_id(format!("{}{x}", self.config.file.trim()).as_ref()) == id)
        {
            return Err(Error::msg(format!("{} is the open database itself. Choose another file", path.display())));
        }
        Ok(())
    }

    /// Run a script statement by statement, stopping at the first error. At most `limit` rows
    /// are fetched per result.
    pub async fn run(&self, script: &str, limit: usize) -> Vec<StmtOutcome> {
        let mut out: Vec<StmtOutcome> = Vec::new();
        for s in sql::split(script, self.dialect()) {
            let text = &script[s.start..s.end];
            let t0 = Instant::now();
            let mut notices = vec![];
            let result = self
                .with(async |c: &mut Conn| match c {
                    Conn::Pg(p) => {
                        let r = p.execute(text, limit).await;
                        notices = p.take_notices();
                        r
                    }
                    Conn::My(m) => m.execute(text, limit).await,
                    Conn::Lite(l) => l.execute(text, limit).await,
                })
                .await;
            let failed = result.is_err();
            out.push(StmtOutcome { sql: text.to_string(), offset: s.start, elapsed: t0.elapsed(), result, notices });
            if failed {
                break;
            }
        }
        out
    }

    /// One statement, all rows, as text. For our own catalog queries.
    pub async fn query(&self, sql: &str) -> Result<ResultSet> {
        let out = self
            .with(async |c: &mut Conn| match c {
                Conn::Pg(p) => p.plain(sql, usize::MAX).await,
                Conn::My(m) => m.execute(sql, usize::MAX).await,
                Conn::Lite(l) => l.execute(sql, usize::MAX).await,
            })
            .await?;
        Ok(out
            .into_iter()
            .find_map(|o| if let Output::Rows(r) = o { Some(r) } else { None })
            .unwrap_or_default())
    }

    /// Apply grid edits in one transaction. Every statement must hit exactly one row.
    /// Inside a transaction the user opened, the edits join it and wait for its commit.
    pub async fn apply(&self, stmts: &[String]) -> Result<()> {
        self.with(async |c: &mut Conn| {
            let txn = match c {
                Conn::Pg(p) => p.txn,
                Conn::My(m) => m.txn(),
                Conn::Lite(l) => l.txn,
            };
            let (begin, commit, rollback) = match txn {
                // Ask for the right to write at once instead of halfway through.
                Txn::Idle if matches!(c, Conn::Lite(_)) => ("BEGIN IMMEDIATE", "COMMIT", "ROLLBACK"),
                Txn::Idle => ("BEGIN", "COMMIT", "ROLLBACK"),
                Txn::Open => ("SAVEPOINT burrow_save", "RELEASE SAVEPOINT burrow_save", "ROLLBACK TO SAVEPOINT burrow_save"),
                Txn::Failed => return Err(Error::msg("Nothing was saved: the open transaction has failed. Roll it back first")),
            };
            let mut exec = async |s: &str| -> Result<u64> {
                let r = match c {
                    Conn::Pg(p) => p.plain(s, 0).await?,
                    Conn::Lite(l) => l.execute(s, 0).await?,
                    Conn::My(m) => {
                        let r = m.execute(s, 0).await?;
                        // Writing the value a row already has still counts as a match.
                        if let Some(n) = m.matched() {
                            return Ok(n);
                        }
                        r
                    }
                };
                Ok(r.iter().map(|o| if let Output::Affected(n) = o { *n } else { 0 }).sum())
            };
            exec(begin).await?;
            for s in stmts {
                let err = match exec(s).await {
                    Ok(1) => continue,
                    Ok(n) => Error::msg(format!(
                        "Nothing was saved: this change matched {n} rows instead of 1. The row may have been changed by \
                         someone else, so refresh and try again.\n{s}"
                    )),
                    Err(Error::Db(mut e)) => {
                        e.position = None;
                        e.message = format!("Nothing was saved: {}\n{s}", e.message);
                        Error::Db(e)
                    }
                    Err(e) => e,
                };
                let _ = exec(rollback).await;
                return Err(err);
            }
            if let Err(e) = exec(commit).await {
                let _ = exec(rollback).await;
                return Err(e);
            }
            Ok(())
        })
        .await
    }

    /// Stream every row of a query without holding them in memory.
    pub async fn stream(&self, sql: &str, sink: &mut (dyn RowSink + Send)) -> Result<u64> {
        self.with(async |c: &mut Conn| match c {
            Conn::Pg(p) => p.stream(sql, sink).await,
            Conn::My(m) => m.stream(sql, sink).await,
            Conn::Lite(l) => l.stream(sql, sink).await,
        })
        .await
    }
}

pub trait RowSink {
    fn columns(&mut self, cols: &[Column]) -> std::io::Result<()>;
    /// `stored` is empty unless the values have types of their own.
    fn row(&mut self, cells: &[Option<&str>], stored: &[Stored]) -> std::io::Result<()>;
}
