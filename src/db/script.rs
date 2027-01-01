//! Whole SQLite databases to and from SQL scripts, in the format of the sqlite3 program but
//! without needing it. Runs on the connection's own thread.

use super::{dump::Parts, lite::*, *};
use crate::sql::{Splitter, quote_ident, quote_str};
use rusqlite::types::ValueRef;
use std::{
    collections::HashSet,
    fs::File,
    io::{self, BufWriter, Read, Write},
    path::Path,
    sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed},
};

/// Shared with the window while the thread works.
#[derive(Clone, Default)]
pub struct Watch {
    pub done: Arc<AtomicU64>,
    pub stopped: Arc<AtomicBool>,
}

impl Watch {
    fn check(&self) -> Result<()> {
        if self.stopped.load(Relaxed) { Err(Error::Cancelled) } else { Ok(()) }
    }
}

struct Count<W>(W, Arc<AtomicU64>);

impl<W: Write> Write for Count<W> {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        let n = self.0.write(b)?;
        self.1.fetch_add(n as u64, Relaxed);
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

fn disk(e: io::Error) -> Error {
    Error::msg(format!("Writing the file failed: {e}"))
}

fn lit(v: ValueRef, buf: &mut String) {
    match v {
        ValueRef::Null => buf.push_str("NULL"),
        ValueRef::Integer(n) => buf.push_str(&n.to_string()),
        ValueRef::Real(n) => buf.push_str(&literal(&real(n), Stored::Real)),
        ValueRef::Text(t) => match std::str::from_utf8(t) {
            Ok(t) => buf.push_str(&quote_str(t, Dialect::Sqlite)),
            Err(_) => {
                buf.push_str("CAST(x'");
                push_hex(buf, t);
                buf.push_str("' AS TEXT)");
            }
        },
        ValueRef::Blob(b) => {
            buf.push_str("x'");
            push_hex(buf, b);
            buf.push('\'');
        }
    }
}

/// A definition as it stands in the schema, terminated.
fn end(sql: &str) -> String {
    // It may end in a comment that would swallow the semicolon.
    let last = sql.lines().next_back().unwrap_or("");
    format!("{sql}{};\n", if last.contains("--") { "\n" } else { "" })
}

/// Write the database to `file`. Everything is read in one transaction, so it fits together even
/// while other programs go on writing.
pub fn export(db: &mut Db, file: File, parts: Parts, w: &Watch) -> Result<()> {
    db.exec("BEGIN")?;
    let mut out = Count(BufWriter::with_capacity(1 << 16, file), w.done.clone());
    let r = export_all(db, &mut out, parts, w).and_then(|()| out.flush().map_err(disk));
    let _ = db.exec("ROLLBACK");
    r
}

fn export_all(db: &Db, out: &mut impl Write, parts: Parts, w: &Watch) -> Result<()> {
    let list = |sql: &str| -> Result<Vec<[String; 3]>> {
        let mut st = db.prepare(sql)?;
        let rows = st.query_map([], |r| Ok([r.get(0)?, r.get(1)?, r.get(2)?])).map_err(|e| db.error(e))?;
        rows.collect::<rusqlite::Result<_>>().map_err(|e| db.error(e))
    };
    let all = |kind: &str| -> Result<HashSet<String>> {
        Ok(list(&format!("SELECT name, '', '' FROM pragma_table_list WHERE schema = 'main' AND type = '{kind}'"))?.into_iter().map(|[n, ..]| n).collect())
    };
    let (virt, shadow) = (all("virtual")?, all("shadow")?);
    let tables = list("SELECT name, sql, '' FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite\\_%' ESCAPE '\\' ORDER BY rowid")?;
    write!(out, "PRAGMA foreign_keys=OFF;\nBEGIN TRANSACTION;\n").map_err(disk)?;
    let mut schema_open = false;
    for [name, sql, _] in &tables {
        w.check()?;
        let table = quote_ident(name, Dialect::Sqlite);
        if virt.contains(name) {
            match parts {
                // Its contents are in the ordinary tables behind it. Creating it in the normal way
                // would create those too, so it is entered into the schema by hand, as sqlite3 does.
                Parts::All => {
                    if !std::mem::replace(&mut schema_open, true) {
                        out.write_all(b"PRAGMA writable_schema=ON;\n").map_err(disk)?;
                    }
                    let (n, s) = (quote_str(name, Dialect::Sqlite), quote_str(sql, Dialect::Sqlite));
                    writeln!(out, "INSERT INTO sqlite_master(type,name,tbl_name,rootpage,sql) VALUES('table',{n},{n},0,{s});").map_err(disk)?;
                }
                Parts::Structure => out.write_all(end(sql).as_bytes()).map_err(disk)?,
                Parts::Data => writeln!(out, "-- {} is a virtual table. Its contents are only exported together with the structure.", name.replace('\n', " ")).map_err(disk)?,
            }
            continue;
        }
        if shadow.contains(name) && parts != Parts::All {
            continue;
        }
        if parts != Parts::Data {
            out.write_all(end(sql).as_bytes()).map_err(disk)?;
        }
        if parts == Parts::Structure {
            continue;
        }
        let cols = list(&format!("SELECT name, hidden, '' FROM pragma_table_xinfo({}, 'main')", quote_str(name, Dialect::Sqlite)).replace("hidden,", "CAST(hidden AS TEXT),"))?;
        let computed = cols.iter().any(|c| c[1] != "0");
        let names: Vec<String> = cols.iter().filter(|c| c[1] == "0").map(|c| quote_ident(&c[0], Dialect::Sqlite)).collect();
        let names = names.join(",");
        // Names are needed when the table already exists, perhaps with its columns in another order.
        let into = if computed || parts == Parts::Data { format!("INSERT INTO {table} ({names}) VALUES(") } else { format!("INSERT INTO {table} VALUES(") };
        let mut st = db.prepare(&format!("SELECT {names} FROM main.{table}"))?;
        let n = st.column_count();
        let mut rows = st.raw_query();
        let mut line = String::new();
        while let Some(row) = rows.next().map_err(|e| db.error(e))? {
            w.check()?;
            line.clear();
            line.push_str(&into);
            for i in 0..n {
                if i > 0 {
                    line.push(',');
                }
                lit(row.get_ref(i).map_err(|e| db.error(e))?, &mut line);
            }
            line.push_str(");\n");
            out.write_all(line.as_bytes()).map_err(disk)?;
        }
    }
    let has = |t: &str| -> Result<bool> { Ok(!list(&format!("SELECT name, '', '' FROM sqlite_master WHERE name = '{t}'"))?.is_empty()) };
    if parts != Parts::Structure && has("sqlite_sequence")? {
        // The last numbers given out, which can be higher than any in the tables.
        for [name, seq, _] in list("SELECT name, CAST(seq AS TEXT), '' FROM sqlite_sequence WHERE seq IS NOT NULL AND name IS NOT NULL")? {
            let n = quote_str(&name, Dialect::Sqlite);
            write!(out, "DELETE FROM sqlite_sequence WHERE name={n};\nINSERT INTO sqlite_sequence(name,seq) VALUES({n},{seq});\n").map_err(disk)?;
        }
    }
    if parts != Parts::Data {
        // After the rows: indexes are built faster at once, and triggers must not fire.
        for [sql, ..] in list("SELECT sql, '', '' FROM sqlite_master WHERE type <> 'table' AND sql IS NOT NULL ORDER BY type = 'trigger', type = 'view', rowid")? {
            out.write_all(end(&sql).as_bytes()).map_err(disk)?;
        }
        for p in ["user_version", "application_id"] {
            let n: i64 = db.conn.query_row(&format!("PRAGMA {p}"), [], |r| r.get(0)).map_err(|e| db.error(e))?;
            if n != 0 {
                writeln!(out, "PRAGMA {p}={n};").map_err(disk)?;
            }
        }
    }
    if schema_open {
        out.write_all(b"PRAGMA writable_schema=OFF;\n").map_err(disk)?;
    }
    out.write_all(b"COMMIT;\n").map_err(disk)
}

struct Import<'a> {
    db: &'a Db,
    /// Our own transaction, around everything
    started: bool,
    /// The script opened one and has not closed it yet
    inside: bool,
}

/// Run a script. Either all of it takes effect or nothing.
pub fn import(db: &mut Db, path: &Path, w: &Watch) -> Result<()> {
    // For this connection only, which is closed after the import.
    db.exec("PRAGMA cache_size=-16384")?;
    let mut job = Import { db, started: false, inside: false };
    let r = job.all(path, w).and_then(|()| if job.started { db.exec("COMMIT").map_err(refers) } else { Ok(()) });
    if r.is_err() && !db.conn.is_autocommit() {
        let _ = db.exec("ROLLBACK");
    }
    r
}

/// Foreign keys are only checked at the end, where the message does not say which one.
fn refers(e: Error) -> Error {
    match e {
        Error::Db(mut e) if e.code == "787" => {
            e.hint = "Some rows refer to rows that do not exist. To import them anyway, put PRAGMA foreign_keys=OFF; on the first line of the script".into();
            Error::Db(e)
        }
        e => e,
    }
}

impl Import<'_> {
    fn all(&mut self, path: &Path, w: &Watch) -> Result<()> {
        let cannot = |e: io::Error| Error::msg(format!("Cannot read {}: {e}", path.display()));
        let mut file = File::open(path).map_err(cannot)?;
        let mut chunk = vec![0; 1 << 16];
        let mut ends = Splitter::default();
        // The statement being collected, and the line it starts on
        let mut text: Vec<u8> = vec![];
        let (mut line, mut first) = (1, true);
        loop {
            let n = file.read(&mut chunk).map_err(cannot)?;
            if n == 0 {
                break;
            }
            let mut from = 0;
            if std::mem::take(&mut first) && chunk[..n].starts_with(b"\xEF\xBB\xBF") {
                from = 3; // a byte order mark
            }
            let begin = from;
            for (i, b) in chunk[..n].iter().enumerate().skip(begin) {
                if ends.push(*b) {
                    text.extend_from_slice(&chunk[from..=i]);
                    w.check()?;
                    self.run(&text, line)?;
                    line += text.iter().filter(|b| **b == b'\n').count();
                    text.clear();
                    from = i + 1;
                }
            }
            text.extend_from_slice(&chunk[from..n]);
            w.done.fetch_add(n as u64, Relaxed);
        }
        if !ends.is_between() {
            self.run(&text, line)?;
        }
        if self.inside {
            return Err(Error::msg("The file is incomplete: it starts a transaction but ends before the COMMIT. Nothing was imported"));
        }
        Ok(())
    }

    fn run(&mut self, text: &[u8], line: usize) -> Result<()> {
        // Errors count lines from the start of the file.
        let at = |e: Error, pos: usize| match e {
            Error::Db(mut e) => {
                let n = line + text[..pos.min(text.len())].iter().filter(|b| **b == b'\n').count();
                e.message = format!("Line {n}: {}", e.message);
                e.position = None;
                Error::Db(e)
            }
            e => e,
        };
        let whole = std::str::from_utf8(text).map_err(|e| at(Error::msg("This is not valid UTF-8. Save the file as UTF-8 first"), e.valid_up_to()))?;
        let start = text.len() - skip_blank(whole).len();
        let sql = &whole[start..];
        let words: Vec<String> = sql.split(|c: char| !c.is_ascii_alphanumeric() && c != '_').filter(|w| !w.is_empty()).take(3).map(str::to_ascii_lowercase).collect();
        let word = |i: usize| words.get(i).map_or("", String::as_str);
        let fail = |e: Error| {
            let pos = if let Error::Db(d) = &e { d.position.unwrap_or(0) } else { 0 };
            at(e, start + pos)
        };
        match word(0) {
            // The whole file is one transaction already, and VACUUM only tidies up.
            "begin" => self.inside = true,
            "commit" | "end" => self.inside = false,
            "vacuum" => {}
            "rollback" if !words.iter().any(|w| w == "to") => {
                return Err(fail(Error::msg("The script takes back its own changes here, so nothing was imported")));
            }
            // These do nothing, or are refused, inside a transaction.
            "pragma" if !self.started && ["foreign_keys", "page_size", "encoding", "auto_vacuum", "journal_mode", "synchronous", "locking_mode", "temp_store", "cache_size"].contains(&word(1)) => {
                self.db.exec(sql).map_err(fail)?;
            }
            _ => {
                if !std::mem::replace(&mut self.started, true) {
                    self.db.exec("BEGIN IMMEDIATE")?;
                    // Tables may be filled in any order.
                    self.db.exec("PRAGMA defer_foreign_keys=ON")?;
                }
                self.db.exec(sql).map_err(fail)?;
            }
        }
        Ok(())
    }
}

/// Cut off leading whitespace, comments and semicolons.
fn skip_blank(mut s: &str) -> &str {
    loop {
        s = s.trim_start_matches(|c: char| c.is_ascii_whitespace() || c == ';');
        s = if s.starts_with("--") {
            s.find('\n').map_or("", |i| &s[i..])
        } else if let Some(rest) = s.strip_prefix("/*") {
            rest.find("*/").map_or("", |i| &rest[i + 2..])
        } else {
            return s;
        };
    }
}
