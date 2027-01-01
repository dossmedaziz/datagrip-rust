//! SQLite: a file opened inside this program instead of a server.
//!
//! Its calls block, so every connection lives on a thread of its own, which is handed the work.

use super::*;
use crate::{config, export::is_number, sql::quote_str};
use rusqlite::{Connection, ErrorCode, InterruptHandle, OpenFlags, Statement, ffi, types::ValueRef};
use std::{
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::{Path, PathBuf},
    sync::{Condvar, mpsc},
    thread::JoinHandle,
};
use tokio::sync::oneshot;

/// How long to wait for another program that is writing.
const BUSY: Duration = Duration::from_secs(5);
/// Longer binary values are not shown.
const MAX_BLOB: usize = 16 << 20;
/// Rows travel between the threads in pieces of about this size.
const BATCH_ROWS: usize = 1000;
const BATCH_BYTES: usize = 1 << 20;

/// A connection, as its own thread sees it.
pub struct Db {
    pub conn: Connection,
    place: Place,
}

type Job = Box<dyn FnOnce(&mut Db) + Send>;

/// The other end of the thread.
pub struct Lite {
    jobs: mpsc::Sender<Job>,
    stop: Arc<InterruptHandle>,
    thread: JoinHandle<()>,
    place: Place,
    /// Device and number of the file that was opened.
    file: Option<(u64, u64)>,
    pub txn: Txn,
    /// Why the database cannot be changed although the connection is not read-only.
    pub warning: Option<String>,
}

/// Connections that are not closed yet.
static OPEN: (Mutex<usize>, Condvar) = (Mutex::new(0), Condvar::new());

struct Counted;
impl Counted {
    fn new() -> Self {
        *OPEN.0.lock().unwrap() += 1;
        Self
    }
}
impl Drop for Counted {
    fn drop(&mut self) {
        *OPEN.0.lock().unwrap() -= 1;
        OPEN.1.notify_all();
    }
}

/// Give connections that were dropped a moment to close, so that they can tidy up their files.
pub fn wait_closed(limit: Duration) {
    drop(OPEN.1.wait_timeout_while(OPEN.0.lock().unwrap(), limit, |n| *n > 0));
}

/// Device and number, which tell whether two paths are the same file.
pub fn file_id(p: &Path) -> Option<(u64, u64)> {
    std::fs::metadata(p).ok().map(|m| (m.dev(), m.ino()))
}

fn can_write(p: &Path) -> bool {
    std::ffi::CString::new(p.as_os_str().as_bytes()).is_ok_and(|p| unsafe { libc::access(p.as_ptr(), libc::W_OK) } == 0)
}

/// What error messages need to know.
#[derive(Clone)]
struct Place {
    path: PathBuf,
    read_only: bool,
}

impl Place {
    /// Files outside a snap's reach come through the desktop, one by one and under another path.
    /// SQLite's journal and locks would not work there, so they are only read.
    fn portal(&self) -> bool {
        let p = &self.path;
        p.starts_with("/run/flatpak/doc") || (p.starts_with("/run/user") && p.iter().nth(4).is_some_and(|d| d == "doc"))
    }

    /// What stands in the way of changing the database, if that can be seen from outside.
    fn obstacle(&self) -> Option<String> {
        let dir = self.path.parent().unwrap_or(Path::new("/"));
        if self.portal() {
            let drives = if config::in_snap() { format!(". For a database on a removable drive, run this once in a terminal and choose the file again:\nsudo snap connect {}:removable-media", config::SNAP) } else { String::new() };
            Some(format!(
                "Burrow was given only this one file, not its folder. SQLite keeps a second file next to a database while it is changed, \
                 so this one can only be read. To change it, move it to your home folder, outside hidden folders, and open it there{drives}"
            ))
        } else if !can_write(&self.path) {
            Some(format!("You do not have permission to change {}", self.path.display()))
        } else if !can_write(dir) {
            Some(format!("SQLite keeps a second file next to a database while it is changed, and you do not have permission to write to {}", dir.display()))
        } else {
            None
        }
    }

    fn error(&self, e: rusqlite::Error) -> Error {
        let (e, message, position) = match e {
            rusqlite::Error::SqliteFailure(e, m) => (e, m.unwrap_or_else(|| ffi::code_to_str(e.extended_code.get()).into()), None),
            rusqlite::Error::SqlInputError { error, msg, offset, .. } => (error, msg, usize::try_from(offset).ok()),
            e => return Error::msg(e.to_string()),
        };
        let say = |message: String, hint: &str| Error::Db(DbError { message, hint: hint.into(), ..Default::default() });
        let path = self.path.display();
        match e.code {
            ErrorCode::OperationInterrupted => Error::Cancelled,
            ErrorCode::NotADatabase => say(format!("{path} is not a SQLite database, or it is encrypted"), ""),
            ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked => say(
                "The database is locked. Another program, or another tab with an open transaction, is using it".into(),
                "Finish or close it there, then try again",
            ),
            ErrorCode::ReadOnly if self.read_only => say("This connection is read-only".into(), ""),
            ErrorCode::ReadOnly | ErrorCode::CannotOpen | ErrorCode::PermissionDenied if self.obstacle().is_some() => say(self.obstacle().unwrap(), ""),
            ErrorCode::CannotOpen => say(format!("SQLite cannot open {path} or a file it needs next to it: {message}"), ""),
            _ => {
                // 1 stands for any mistake in the SQL.
                let code = if e.extended_code.get() == 1 { String::new() } else { e.extended_code.to_string() };
                Error::Db(DbError { message, code, position, ..Default::default() })
            }
        }
    }

    /// Never creates a file: a mistyped path must not end in an empty database.
    fn open(&self) -> Result<Connection> {
        let path = self.path.display();
        let snap = match config::in_snap() {
            true => format!(
                ". The snap of Burrow can open files in your home folder, except in hidden folders, and on removable drives after this command:\nsudo snap connect {}:removable-media",
                config::SNAP
            ),
            false => String::new(),
        };
        if self.path.as_os_str().is_empty() {
            return Err(Error::msg("Choose a database file"));
        }
        match std::fs::metadata(&self.path) {
            Ok(m) if m.is_dir() => return Err(Error::msg(format!("{path} is a folder, not a database file"))),
            Ok(m) if !m.is_file() => return Err(Error::msg(format!("{path} is not a normal file"))),
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(Error::msg(format!("There is no file {path}"))),
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => return Err(Error::msg(format!("You do not have permission to read {path}{snap}"))),
            Err(e) => return Err(Error::msg(format!("Cannot open {path}: {e}"))),
        }
        let rw = if self.read_only || self.portal() { OpenFlags::SQLITE_OPEN_READ_ONLY } else { OpenFlags::SQLITE_OPEN_READ_WRITE };
        let conn = Connection::open_with_flags(&self.path, rw | OpenFlags::SQLITE_OPEN_NO_MUTEX).map_err(|e| match e {
            rusqlite::Error::SqliteFailure(f, _) if f.code == ErrorCode::CannotOpen => Error::msg(format!("You do not have permission to read {path}{snap}")),
            e => self.error(e),
        })?;
        conn.busy_timeout(BUSY).map_err(|e| self.error(e))?;
        // Opening reads nothing yet, so a wrong file would only be noticed later.
        conn.query_row("SELECT count(*) FROM sqlite_master", [], |_| Ok(())).map_err(|e| self.error(e))?;
        Ok(conn)
    }
}

impl Db {
    pub fn error(&self, e: rusqlite::Error) -> Error {
        self.place.error(e)
    }

    pub fn prepare(&self, sql: &str) -> Result<Statement<'_>> {
        let st = self.conn.prepare(sql).map_err(|e| self.error(e))?;
        // SQLite would quietly run it with NULL in its place.
        if st.parameter_count() > 0 {
            let name = st.parameter_name(1).unwrap_or("?");
            return Err(Error::msg(format!("The statement has a parameter without a value: {name}. Write the value in its place")));
        }
        Ok(st)
    }

    /// Run a statement whose rows do not matter.
    pub fn exec(&self, sql: &str) -> Result<()> {
        let mut st = self.prepare(sql)?;
        let mut rows = st.raw_query();
        while rows.next().map_err(|e| self.error(e))?.is_some() {}
        Ok(())
    }

    fn execute(&self, sql: &str, limit: usize) -> Result<Output> {
        let err = |e| self.error(e);
        let mut st = self.prepare(sql)?;
        let reads = st.readonly();
        let before = self.conn.total_changes();
        let mut found: Option<ResultSet> = None;
        let mut buf = String::new();
        let mut rows = st.raw_query();
        while let Some(row) = rows.next().map_err(err)? {
            // The first step may find that the table has changed, so columns are only known now.
            let rs = found.get_or_insert_with(|| ResultSet::new(columns(row.as_ref())));
            if rs.is_full(limit) {
                rs.truncated = true;
                if reads {
                    break;
                }
                continue; // a write has to run to its end
            }
            for i in 0..rs.columns.len() {
                let kind = render(row.get_ref(i).map_err(err)?, MAX_BLOB, &mut buf);
                rs.push_as((kind != Stored::Null).then_some(&buf), kind);
            }
        }
        drop(rows);
        if found.is_none() && st.column_count() == 0 {
            let changed = self.conn.total_changes() != before;
            return Ok(Output::Affected(if changed { self.conn.changes() } else { 0 }));
        }
        let mut rs = found.unwrap_or_else(|| ResultSet::new(columns(&st)));
        for c in 0..rs.columns.len() {
            // An expression has no declared type: see what it gave.
            if rs.columns[c].type_name.is_empty() {
                let mut kinds = (0..rs.rows()).map(|r| rs.stored(r, c)).filter(|k| *k != Stored::Null).peekable();
                rs.columns[c].numeric = kinds.peek().is_some() && kinds.all(|k| matches!(k, Stored::Integer | Stored::Real));
            }
        }
        rs.shrink();
        Ok(Output::Rows(rs))
    }

    fn stream(&self, sql: &str, to: tokio::sync::mpsc::Sender<ResultSet>) -> Result<()> {
        let err = |e| self.error(e);
        let mut st = self.prepare(sql)?;
        if !st.readonly() || st.column_count() == 0 {
            return Err(Error::msg("Only SELECT queries can be exported"));
        }
        let mut batch: Option<ResultSet> = None;
        let mut buf = String::new();
        let mut rows = st.raw_query();
        while let Some(row) = rows.next().map_err(err)? {
            let rs = batch.get_or_insert_with(|| ResultSet::new(columns(row.as_ref())));
            for i in 0..rs.columns.len() {
                let kind = render(row.get_ref(i).map_err(err)?, usize::MAX, &mut buf);
                rs.push_as((kind != Stored::Null).then_some(&buf), kind);
            }
            if rs.rows() >= BATCH_ROWS || rs.data.len() >= BATCH_BYTES {
                let next = ResultSet::new(rs.columns.clone());
                // Nobody listens any more when writing the file failed or was stopped.
                to.blocking_send(std::mem::replace(rs, next)).map_err(|_| Error::Cancelled)?;
            }
        }
        drop(rows);
        // Also without rows: the columns make the header of the file.
        let last = batch.unwrap_or_else(|| ResultSet::new(columns(&st)));
        to.blocking_send(last).map_err(|_| Error::Cancelled)
    }
}

fn columns(st: &Statement) -> Vec<Column> {
    st.columns()
        .zip(st.columns_with_metadata())
        .map(|(c, m)| {
            let type_name = c.decl_type().unwrap_or_default().to_string();
            Column {
                name: c.name().to_string(),
                numeric: !type_name.is_empty() && affinity(&type_name) == Affinity::Numeric,
                type_name,
                binary: false,
                origin: m.database_name().zip(m.table_name()).zip(m.origin_name()).map(|((s, t), c)| Origin::Lite { schema: s.into(), table: t.into(), column: c.into() }),
            }
        })
        .collect()
}

/// Text form of a value, reusing `buf`.
fn render(v: ValueRef, max_blob: usize, buf: &mut String) -> Stored {
    use std::fmt::Write;
    buf.clear();
    match v {
        ValueRef::Null => Stored::Null,
        ValueRef::Integer(n) => {
            let _ = write!(buf, "{n}");
            Stored::Integer
        }
        ValueRef::Real(n) => {
            buf.push_str(&real(n));
            Stored::Real
        }
        ValueRef::Text(t) => {
            buf.push_str(&String::from_utf8_lossy(t));
            Stored::Text
        }
        ValueRef::Blob(b) if b.len() > max_blob => {
            let _ = write!(buf, "({:.1} MB of binary data)", b.len() as f64 / 1_048_576.0);
            Stored::Cut
        }
        ValueRef::Blob(b) => {
            buf.push_str("0x");
            push_hex(buf, b);
            Stored::Blob
        }
    }
}

pub fn push_hex(buf: &mut String, b: &[u8]) {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    buf.reserve(b.len() * 2);
    for x in b {
        buf.push(HEX[(x >> 4) as usize] as char);
        buf.push(HEX[(x & 15) as usize] as char);
    }
}

/// The shortest text that reads back as the same number, always with a point or an exponent.
pub fn real(n: f64) -> String {
    format!("{n:?}")
}

/// How a declared type makes SQLite treat what is written to a column.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Affinity {
    /// No declared type, or ANY
    None,
    Blob,
    Text,
    /// INTEGER, REAL and NUMERIC: text that looks like a number becomes one.
    Numeric,
}

/// SQLite's own rules: <https://www.sqlite.org/datatype3.html#determination_of_column_affinity>
pub fn affinity(declared: &str) -> Affinity {
    let t = declared.to_ascii_uppercase();
    let has = |w: &[&str]| w.iter().any(|w| t.contains(w));
    if t.is_empty() || t == "ANY" {
        Affinity::None
    } else if has(&["INT"]) {
        Affinity::Numeric
    } else if has(&["CHAR", "CLOB", "TEXT"]) {
        Affinity::Text
    } else if has(&["BLOB"]) {
        Affinity::Blob
    } else {
        Affinity::Numeric
    }
}

/// The hex digits of `0xAB` or `x'AB'`.
fn hex(v: &str) -> Option<&str> {
    let v = v.trim();
    let h = v.strip_prefix("0x").or_else(|| v.strip_prefix("0X")).or_else(|| v.strip_prefix(['x', 'X'])?.strip_prefix('\'')?.strip_suffix('\''))?;
    (h.len().is_multiple_of(2) && h.bytes().all(|b| b.is_ascii_hexdigit())).then_some(h)
}

fn infinite(v: &str) -> bool {
    matches!(v, "inf" | "-inf")
}

/// What typed text becomes in a cell that held `old`, in a column declared as `declared`.
/// A value keeps its type as long as the text allows it.
pub fn entered(v: &str, old: Stored, declared: &str) -> std::result::Result<Stored, String> {
    let number = |v: &str| {
        if v.parse::<i64>().is_ok() {
            Stored::Integer
        } else if is_number(v) {
            Stored::Real
        } else {
            Stored::Text
        }
    };
    Ok(match old {
        Stored::Blob | Stored::Cut if hex(v).is_none() => {
            return Err("This cell holds binary data. Write it as 0x followed by pairs of hex digits, or use a console to store something else".into());
        }
        Stored::Blob | Stored::Cut => Stored::Blob,
        Stored::Text => Stored::Text,
        Stored::Integer => number(v),
        Stored::Real if is_number(v) || infinite(v) => Stored::Real,
        Stored::Real => Stored::Text,
        Stored::Null | Stored::Any => match affinity(declared) {
            Affinity::Text => Stored::Text,
            Affinity::Blob if hex(v).is_some() => Stored::Blob,
            Affinity::Blob => Stored::Text,
            Affinity::Numeric => number(v),
            // Only what reads back the same, so that 007 stays text.
            Affinity::None => match number(v) {
                Stored::Integer if v.parse::<i64>().is_ok_and(|n| n.to_string() == v) => Stored::Integer,
                Stored::Real if v.parse::<f64>().is_ok_and(|n| real(n) == v) => Stored::Real,
                _ => Stored::Text,
            },
        },
    })
}

/// A literal that gives back this value with this type.
pub fn literal(v: &str, kind: Stored) -> String {
    match kind {
        Stored::Null => "NULL".into(),
        Stored::Integer if is_number(v) => v.into(),
        Stored::Real if infinite(v) => if v.starts_with('-') { "-9e999" } else { "9e999" }.into(),
        // Without a point it would be an integer.
        Stored::Real if is_number(v) => if v.contains(['.', 'e', 'E']) { v.into() } else { format!("{v}.0") },
        Stored::Blob => hex(v).map_or_else(|| quote_str(v, Dialect::Sqlite), |h| format!("x'{h}'")),
        _ => quote_str(v, Dialect::Sqlite),
    }
}

impl Lite {
    pub async fn connect(c: &ConnConfig) -> Result<Lite> {
        let place = Place { path: c.file.trim().into(), read_only: c.read_only };
        let (jobs, work) = mpsc::channel::<Job>();
        let (tx, rx) = oneshot::channel();
        let p = place.clone();
        let counted = Counted::new();
        let run = move || {
            let _counted = counted;
            let conn = match p.open() {
                Ok(c) => c,
                Err(e) => return drop(tx.send(Err(e))),
            };
            let stuck = !p.read_only && conn.is_readonly("main").unwrap_or(false);
            let warning = (!p.read_only).then(|| p.obstacle()).flatten().or_else(|| stuck.then(|| format!("{} can only be read", p.path.display())));
            if tx.send(Ok((Arc::new(conn.get_interrupt_handle()), file_id(&p.path), warning))).is_err() {
                return;
            }
            let mut db = Db { conn, place: p };
            for job in work {
                job(&mut db);
            }
            // A new statement clears the interrupt below, which would otherwise keep SQLite from
            // moving the write-ahead log into the database as it closes.
            let _ = db.exec("SELECT 1");
        };
        let thread = std::thread::Builder::new().name("sqlite".into()).spawn(run).map_err(|e| Error::msg(format!("Cannot start a thread: {e}")))?;
        let (stop, file, warning) = rx.await.map_err(|_| Error::msg("SQLite stopped unexpectedly"))??;
        Ok(Lite { jobs, stop, thread, place, file, txn: Txn::Idle, warning })
    }

    /// The file may have been deleted or replaced. SQLite would go on with the old one unnoticed,
    /// and everything written to it would be lost.
    pub fn is_closed(&self) -> bool {
        self.thread.is_finished() || file_id(&self.place.path) != self.file
    }

    pub fn canceller(&self) -> Arc<InterruptHandle> {
        self.stop.clone()
    }

    pub async fn call<T: Send + 'static>(&mut self, f: impl FnOnce(&mut Db) -> Result<T> + Send + 'static) -> Result<T> {
        let (tx, rx) = oneshot::channel();
        let job = Box::new(move |db: &mut Db| {
            let r = f(db);
            let _ = tx.send((r, !db.conn.is_autocommit()));
        });
        let was = self.txn;
        let _ = self.jobs.send(job);
        let (r, open) = rx.await.map_err(|_| Error::msg("SQLite stopped unexpectedly. Run again to reopen the database"))?;
        self.txn = if open { Txn::Open } else { Txn::Idle };
        // Some errors, and stopping a write, end the whole transaction.
        let lost = was == Txn::Open && !open;
        const LOST: &str = "The open transaction was rolled back";
        r.map_err(|e| match e {
            Error::Cancelled if lost => Error::msg(format!("Cancelled. {LOST}")),
            Error::Db(mut e) if lost => {
                e.hint = [e.hint.as_str(), LOST].into_iter().filter(|h| !h.is_empty()).collect::<Vec<_>>().join(". ");
                Error::Db(e)
            }
            e => e,
        })
    }

    pub async fn execute(&mut self, sql: &str, limit: usize) -> Result<Vec<Output>> {
        let sql = sql.to_string();
        self.call(move |db| db.execute(&sql, limit).map(|o| vec![o])).await
    }

    pub async fn stream(&mut self, sql: &str, sink: &mut (dyn RowSink + Send)) -> Result<u64> {
        let (tx, mut rx) = tokio::sync::mpsc::channel::<ResultSet>(2);
        let sql = sql.to_string();
        let read = self.call(move |db| db.stream(&sql, tx));
        let write = async move {
            let mut total = None;
            while let Some(b) = rx.recv().await {
                if total.is_none() {
                    sink.columns(&b.columns)?;
                }
                let n = b.columns.len();
                for r in 0..b.rows() {
                    let cells: Vec<Option<&str>> = (0..n).map(|c| b.get(r, c)).collect();
                    sink.row(&cells, &b.stored[r * n..(r + 1) * n])?;
                }
                *total.get_or_insert(0) += b.rows() as u64;
            }
            Ok(total.unwrap_or(0))
        };
        let (read, written) = tokio::join!(read, write);
        let n = written.map_err(|e: std::io::Error| Error::msg(format!("Writing the file failed: {e}")))?;
        read.map(|()| n)
    }
}

impl Drop for Lite {
    fn drop(&mut self) {
        // The thread ends by itself once nobody can send it work. Do not let it finish a long query.
        self.stop.interrupt();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typed_text_keeps_the_type() {
        use Stored::*;
        let lit = |v: &str, old, decl: &str| literal(v, entered(v, old, decl).unwrap());
        for (v, old, decl, want) in [
            ("5", Text, "", "'5'"),
            ("007", Text, "INTEGER", "'007'"),
            ("5", Integer, "", "5"),
            ("-9223372036854775808", Integer, "", "-9223372036854775808"),
            ("2", Real, "", "2.0"),
            ("1e3", Real, "", "1e3"),
            ("-inf", Real, "", "-9e999"),
            ("inf", Text, "", "'inf'"),
            ("it's", Integer, "INTEGER", "'it''s'"),
            ("0xdeAD", Blob, "TEXT", "x'deAD'"),
            ("x''", Blob, "", "x''"),
            // New values go by the declared type.
            ("5", Null, "varchar(9)", "'5'"),
            ("5", Any, "bigint", "5"),
            ("1.50", Null, "DECIMAL(9,2)", "1.50"),
            ("2024-01-01", Null, "DATETIME", "'2024-01-01'"),
            ("0xFF", Null, "BLOB", "x'FF'"),
            ("0xFF", Null, "TEXT", "'0xFF'"),
            ("0xF", Null, "BLOB", "'0xF'"),
            ("12", Null, "", "12"),
            ("1.5", Null, "ANY", "1.5"),
            ("012", Null, "", "'012'"),
            ("1.50", Null, "", "'1.50'"),
            ("nan", Null, "REAL", "'nan'"),
        ] {
            assert_eq!(lit(v, old, decl), want, "{v} over {old:?} in {decl}");
        }
        assert!(entered("hello", Blob, "BLOB").is_err() && entered("0xABC", Cut, "").is_err());
    }

    #[test]
    fn affinities() {
        use Affinity::*;
        for (t, a) in [("INTEGER", Numeric), ("CHARINT", Numeric), ("VARCHAR(20)", Text), ("blob", Blob), ("", None), ("DOUBLE", Numeric), ("DATE", Numeric), ("FLOATING POINT", Numeric)] {
            assert_eq!(affinity(t), a, "{t}");
        }
    }

    /// In a snap, files from elsewhere arrive alone, without the folder SQLite needs.
    #[test]
    fn files_from_the_desktop() {
        let at = |p: &str| Place { path: p.into(), read_only: false };
        assert!(at("/run/user/1000/doc/ab12/shop.db").portal() && at("/run/flatpak/doc/ab/x").portal());
        assert!(!at("/home/me/doc/shop.db").portal() && !at("/run/user/1000/shop.db").portal());
        assert!(at("/run/user/1000/doc/ab12/shop.db").obstacle().unwrap().contains("can only be read"));
    }

    /// Numbers must survive being written as text, or exports and edits would change them.
    #[test]
    fn reals_read_back_the_same() {
        let db = Connection::open_in_memory().unwrap();
        let mut seed = 0x9E37_79B9_7F4A_7C15u64;
        let mut all = vec![0.1, 1.0, -0.0, 1e16, 1e-7, 5e-324, f64::MAX, f64::MIN_POSITIVE, 123456.789, 1.0 / 3.0];
        for i in 0..60_000 {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            let any = f64::from_bits(seed);
            all.push(if i % 2 == 0 && any.is_finite() { any } else { (seed % 1_000_000_007) as f64 / 10f64.powi((seed >> 40) as i32 % 9) });
        }
        let mut bad = vec![];
        for part in all.chunks(400) {
            let q = format!("VALUES {}", part.iter().map(|n| format!("({})", literal(&real(*n), Stored::Real))).collect::<Vec<_>>().join(","));
            let mut st = db.prepare(&q).unwrap();
            let back: Vec<f64> = st.query_map([], |r| r.get(0)).unwrap().map(|r| r.unwrap()).collect();
            bad.extend(part.iter().zip(back).filter(|(a, b)| **a != *b).map(|(a, b)| (*a, b)));
        }
        assert!(bad.is_empty(), "{} of {} differ, such as {:?}", bad.len(), all.len(), &bad[..bad.len().min(5)]);
    }
}
