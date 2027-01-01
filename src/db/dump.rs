//! Whole databases to and from files, using the servers' own tools (pg_dump, mysqldump, ...).
//!
//! The tools connect through the same SSH tunnel as everything else. Passwords are handed over
//! in the environment, never on the command line where other users could see them.
//! SQLite needs no tools: see `script`.

use super::*;
use crate::config::TlsMode;
use std::{
    io,
    path::Path,
    process::{ExitStatus, Stdio},
    sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed},
};
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWriteExt, BufReader},
    process::{Child, Command},
};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    /// A script of SQL statements.
    Sql,
    /// PostgreSQL's compressed format for pg_restore. The others have none: their dumps are SQL.
    Dump,
}

impl Kind {
    pub fn ext(self) -> &'static str {
        if self == Kind::Sql { "sql" } else { "dump" }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Parts {
    All,
    Structure,
    Data,
}

#[derive(Clone, Copy, Debug)]
pub struct Options {
    pub kind: Kind,
    pub parts: Parts,
    /// PostgreSQL: include who owns what and who may use it.
    pub owners: bool,
}

/// Shared with the window while a job runs.
#[derive(Default)]
pub struct Progress {
    /// Bytes written, or read when importing.
    pub done: Arc<AtomicU64>,
    pub total: AtomicU64,
    stop: Notify,
    /// The same for SQLite's thread, and what interrupts a statement running there
    stopped: Arc<AtomicBool>,
    lite: Mutex<Option<Arc<rusqlite::InterruptHandle>>>,
    /// The process that talks to the server.
    pid: Mutex<Option<u32>>,
}

impl Progress {
    pub fn stop(&self) {
        // Like Ctrl+C: the tools then cancel what the server is doing. Killing them outright
        // would leave it running there.
        if let Some(pid) = *self.pid.lock().unwrap() {
            unsafe { libc::kill(pid as i32, libc::SIGINT) };
        }
        self.stopped.store(true, Relaxed);
        if let Some(h) = &*self.lite.lock().unwrap() {
            h.interrupt();
        }
        self.stop.notify_one();
    }

    fn watch(&self) -> script::Watch {
        script::Watch { done: self.done.clone(), stopped: self.stopped.clone() }
    }

    /// Run `work` until it ends or the user stops it.
    async fn stoppable<T>(&self, work: impl Future<Output = Result<T>>) -> Result<T> {
        let mut work = std::pin::pin!(work);
        let r = tokio::select! {
            r = &mut work => r,
            () = self.stop.notified() => match tokio::time::timeout(Duration::from_secs(2), work).await {
                Ok(Ok(done)) => return Ok(done), // finished just before
                _ => return Err(Error::Cancelled),
            }
        };
        // The interrupted tool may be noticed first.
        let stopped = tokio::time::timeout(Duration::ZERO, self.stop.notified()).await.is_ok();
        if stopped && r.is_err() { Err(Error::Cancelled) } else { r }
    }
}

/// Removes a half-written file, also when the job is dropped because the program quits.
struct Partial(std::ffi::OsString);

impl Drop for Partial {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0); // already renamed when all went well
    }
}

/// First bytes of a file, to tell what it is whatever its name says.
#[derive(Debug, PartialEq)]
enum Content {
    PgArchive,
    SqliteFile,
    Script,
    Unusable(&'static str),
}

fn content(head: &[u8]) -> Content {
    match head {
        [] => Content::Unusable("The file is empty"),
        _ if head.starts_with(b"PGDMP") => Content::PgArchive,
        _ if head.starts_with(b"SQLite format 3\0") => Content::SqliteFile,
        _ if head.get(257..262) == Some(b"ustar") => Content::PgArchive,
        [0x1f, 0x8b, ..] | [b'P', b'K', 3, 4, ..] | [0x28, 0xb5, 0x2f, 0xfd, ..] | [0xfd, b'7', b'z', ..] | [b'B', b'Z', b'h', ..] => {
            Content::Unusable("The file is compressed. Unpack it first")
        }
        _ if head.starts_with(&[0xff, 0xfe]) || head.starts_with(&[0xfe, 0xff]) => Content::Unusable("The file is in UTF-16. Save it as UTF-8 first"),
        _ if head.contains(&0) => Content::Unusable("This is not a SQL script or a database dump"),
        _ => Content::Script,
    }
}

fn find(names: &[&'static str]) -> Option<&'static str> {
    let path = std::env::var_os("PATH")?;
    names.iter().copied().find(|n| std::env::split_paths(&path).any(|d| d.join(n).is_file()))
}

fn tool(d: Dialect, names: &[&'static str]) -> Result<Command> {
    let Some(name) = find(names) else {
        let package = if d == Dialect::Postgres { "postgresql-client" } else { "mysql-client" };
        return Err(Error::msg(format!("{} is not installed on this computer. Install it with: sudo apt install {package}", names[0])));
    };
    let mut c = Command::new(name);
    // Messages in English, and nothing left running when a job is stopped or the program quits.
    c.env("LC_MESSAGES", "C").env_remove("LC_ALL").stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped()).kill_on_drop(true);
    Ok(c)
}

/// Read what a tool has to say, keeping only the end when there is a lot.
async fn read_errors(mut from: impl AsyncRead + Unpin) -> String {
    let mut all = Vec::new();
    let mut buf = [0; 8192];
    while let Ok(n @ 1..) = from.read(&mut buf).await {
        all.extend_from_slice(&buf[..n]);
        if all.len() > 1 << 16 {
            all.drain(..all.len() - (1 << 15));
        }
    }
    String::from_utf8_lossy(&all).into_owned()
}

/// The useful part of a tool's messages.
fn explain(stderr: &str, d: Dialect, server: u32) -> String {
    let mut lines: Vec<String> = stderr
        .lines()
        .map(str::trim_end)
        .filter(|l| !l.is_empty() && !l.to_ascii_lowercase().contains("[warning]") && !l.contains("WARNING:") && !l.contains("NOTICE:"))
        .map(|l| {
            // psql:<stdin>:12: ERROR: ...
            match l.strip_prefix("psql:<stdin>:").and_then(|r| r.split_once(": ")) {
                Some((n, rest)) => format!("Line {n}: {rest}"),
                None => l.to_string(),
            }
        })
        .collect();
    if let Some(i) = lines.iter().position(|l| l.to_ascii_lowercase().contains("error")) {
        lines.drain(..i);
    }
    lines.truncate(8);
    let mut m: String = lines.join("\n").chars().take(1200).collect();
    if m.contains("server version mismatch") {
        m += &format!("\nThe tools on this computer are older than the server. Install postgresql-client-{}", server / 10000);
    } else if d == Dialect::Postgres && m.contains("already exists") {
        m += "\nImport into an empty database, or drop the existing objects first";
    }
    m
}

fn check(name: &str, status: ExitStatus, stderr: &str, d: Dialect, server: u32) -> Result<()> {
    if status.success() {
        return Ok(());
    }
    let m = explain(stderr, d, server);
    Err(Error::msg(if m.is_empty() { format!("{name} failed ({status})") } else { m }))
}

/// Copy a script into a tool. `skip` drops a setting that PostgreSQL before 17 does not know but
/// newer versions of pg_dump always write.
async fn feed(from: impl AsyncRead + Unpin, child: &mut Child, skip: bool, p: &Progress) -> io::Result<()> {
    let Some(to) = child.stdin.as_mut() else { return Ok(()) };
    let mut from = BufReader::with_capacity(1 << 16, from);
    let mut line = Vec::new();
    // It stands among the first settings, before any data.
    for _ in 0..if skip { 60 } else { 0 } {
        line.clear();
        // A script without line breaks must not end up in memory as one line.
        let n = (&mut from).take(1 << 16).read_until(b'\n', &mut line).await?;
        if n == 0 {
            break;
        }
        p.done.fetch_add(n as u64, Relaxed);
        let found = line.trim_ascii_end() == b"SET transaction_timeout = 0;";
        to.write_all(if found { b"\n" } else { &line }).await?;
        if found || [&b"COPY "[..], b"CREATE ", b"INSERT "].iter().any(|w| line.starts_with(w)) {
            break;
        }
    }
    loop {
        let buf = from.fill_buf().await?;
        let n = buf.len();
        if n == 0 {
            return to.flush().await;
        }
        to.write_all(buf).await?;
        from.consume(n);
        p.done.fetch_add(n as u64, Relaxed);
    }
}

impl Session {
    /// Check that we can get in, which also gives better messages than the tools do.
    /// Returns 160004 for PostgreSQL 16.4, and 0 for MySQL.
    async fn server(&self) -> Result<u32> {
        Ok(match self.dialect() {
            Dialect::Postgres => self.query("select current_setting('server_version_num')").await?.text(0, 0).parse().unwrap_or(0),
            Dialect::MySql | Dialect::Sqlite => self.ping().await.map(|_| 0)?,
        })
    }

    /// The SSH tunnel, if there is one. It stays up for as long as this is held.
    async fn tunnel(&self) -> Result<Option<Arc<Tunnel>>> {
        let c = &self.config;
        Ok(if c.ssh.enabled { Some(self.tunnels.get(c, &self.secrets).await?) } else { None })
    }

    fn pg_tool(&self, name: &'static str, tunnel: Option<u16>) -> Result<Command> {
        let c = &self.config;
        let mut t = tool(Dialect::Postgres, &[name])?;
        for v in ["PGSERVICE", "PGSERVICEFILE", "PGHOSTADDR", "PGOPTIONS", "PGPASSWORD", "PGSSLROOTCERT", "PGREQUIRESSL", "PGCLIENTENCODING", "PGCHANNELBINDING", "PGREQUIREAUTH", "PGTARGETSESSIONATTRS"] {
            t.env_remove(v);
        }
        let host = c.host.trim();
        match tunnel {
            // Dial the tunnel but keep the real name for certificate verification.
            Some(_) => t.env("PGHOST", if host.starts_with('/') { "localhost" } else { host }).env("PGHOSTADDR", "127.0.0.1"),
            None => t.env("PGHOST", host),
        };
        t.env("PGPORT", tunnel.unwrap_or(c.port).to_string())
            .env("PGUSER", c.user.trim())
            .env("PGDATABASE", if self.database.is_empty() { "postgres" } else { &self.database })
            .env("PGAPPNAME", "burrow-dump")
            .env("PGCONNECT_TIMEOUT", "15")
            .env("PGGSSENCMODE", "disable")
            .env(
                "PGSSLMODE",
                match c.tls {
                    TlsMode::Disable => "disable",
                    TlsMode::Prefer => "prefer",
                    TlsMode::Require => "require",
                    TlsMode::Verify => "verify-full",
                },
            )
            .arg("--no-password");
        if c.tls == TlsMode::Verify {
            t.env("PGSSLROOTCERT", if c.ca_path.trim().is_empty() { "system" } else { c.ca_path.trim() });
        }
        if !self.secrets.db_password.is_empty() {
            t.env("PGPASSWORD", &self.secrets.db_password);
        }
        Ok(t)
    }

    async fn my_tool(&self, names: &[&'static str], tunnel: Option<u16>) -> Result<Command> {
        let c = &self.config;
        let mut t = tool(Dialect::MySql, names)?;
        // MariaDB's versions of these tools go by the same names but take other options.
        let version = tool(Dialect::MySql, names)?.arg("--version").stdout(Stdio::piped()).output().await.map_err(|e| Error::msg(e.to_string()))?;
        let maria = String::from_utf8_lossy(&version.stdout).contains("MariaDB");
        t.arg("--no-defaults").arg("--default-character-set=utf8mb4").arg(format!("--user={}", c.user.trim()));
        let host = c.host.trim();
        let socket = tunnel.is_none() && host.starts_with('/');
        if socket {
            t.arg(format!("--socket={host}"));
        } else {
            t.arg("--protocol=TCP");
            t.arg(format!("--host={}", if tunnel.is_some() { "127.0.0.1" } else { host }));
            t.arg(format!("--port={}", tunnel.unwrap_or(c.port)));
        }
        let ca = if c.ca_path.trim().is_empty() { "/etc/ssl/certs/ca-certificates.crt" } else { c.ca_path.trim() };
        match (c.tls, maria) {
            _ if socket => {}
            (TlsMode::Verify, _) if tunnel.is_some() => {
                return Err(Error::msg("The MySQL tools cannot check a server's certificate name through an SSH tunnel. Set TLS to Require for this connection to export or import"));
            }
            (TlsMode::Disable, true) => drop(t.arg("--skip-ssl")),
            (TlsMode::Disable, false) => drop(t.arg("--ssl-mode=DISABLED")),
            (TlsMode::Prefer, true) => drop(t.arg("--loose-skip-ssl-verify-server-cert")),
            (TlsMode::Prefer, false) => drop(t.arg("--ssl-mode=PREFERRED")),
            (TlsMode::Require, true) => {
                return Err(Error::msg("MariaDB's tools cannot insist on TLS without checking the certificate. Install mysql-client, or set TLS to Verify or Prefer"));
            }
            (TlsMode::Require, false) => drop(t.arg("--ssl-mode=REQUIRED")),
            (TlsMode::Verify, true) => drop(t.arg("--ssl-verify-server-cert").arg(format!("--ssl-ca={ca}"))),
            (TlsMode::Verify, false) => drop(t.arg("--ssl-mode=VERIFY_IDENTITY").arg(format!("--ssl-ca={ca}"))),
        }
        if !maria {
            t.arg("--get-server-public-key");
        }
        t.env_remove("MYSQL_PWD").env_remove("MYSQL_HOST").env_remove("MYSQL_TCP_PORT").env_remove("MYSQL_UNIX_PORT");
        if !self.secrets.db_password.is_empty() {
            t.env("MYSQL_PWD", &self.secrets.db_password);
        }
        Ok(t)
    }

    /// Write the whole database to `path`. The file appears only once it is complete.
    pub async fn dump(&self, path: &Path, o: Options, p: &Progress) -> Result<u64> {
        let mut tmp = path.as_os_str().to_owned();
        tmp.push(".part");
        if self.dialect() == Dialect::Sqlite {
            return p.stoppable(self.dump_lite(path, tmp, o.parts, p)).await;
        }
        let work = async {
            let server = self.server().await?;
            let hold = self.tunnel().await?;
            let tunnel = hold.as_ref().map(|t| t.local_port);
            let mut t = match self.dialect() {
                Dialect::Postgres => {
                    let mut t = self.pg_tool("pg_dump", tunnel)?;
                    t.arg(if o.kind == Kind::Sql { "--format=plain" } else { "--format=custom" });
                    match o.parts {
                        Parts::All => {}
                        Parts::Structure => drop(t.arg("--schema-only")),
                        Parts::Data => drop(t.arg("--data-only")),
                    }
                    if !o.owners {
                        t.args(["--no-owner", "--no-privileges"]);
                    }
                    t
                }
                Dialect::MySql => {
                    let mut t = self.my_tool(&["mysqldump", "mariadb-dump"], tunnel).await?;
                    // A consistent copy without locking anyone out. `loose` options are skipped by
                    // versions that do not have them.
                    // MariaDB and MySQL 5.7 have no column statistics to ask for.
                    t.args(["--single-transaction", "--quick", "--hex-blob", "--no-tablespaces", "--loose-set-gtid-purged=OFF", "--loose-column-statistics=0"]);
                    match o.parts {
                        Parts::All => drop(t.args(["--routines", "--events", "--triggers"])),
                        Parts::Structure => drop(t.args(["--routines", "--events", "--triggers", "--no-data"])),
                        Parts::Data => drop(t.args(["--no-create-info", "--skip-triggers"])),
                    }
                    t.arg("--").arg(&self.database);
                    t
                }
                Dialect::Sqlite => unreachable!("needs no tool"),
            };
            let cannot = |e: io::Error| Error::msg(format!("Cannot write {}: {e}", path.display()));
            let file = std::fs::File::create(&tmp).map_err(cannot)?;
            let _partial = Partial(tmp.clone());
            let size = file.try_clone().map_err(cannot)?;
            let mut child = t.stdout(file).spawn().map_err(|e| Error::msg(e.to_string()))?;
            *p.pid.lock().unwrap() = child.id();
            let errors = child.stderr.take().unwrap();
            let done = async { tokio::join!(child.wait(), read_errors(errors)) };
            let watch = async {
                loop {
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    p.done.store(size.metadata().map_or(0, |m| m.len()), Relaxed);
                }
            };
            let (status, stderr) = tokio::select! { r = done => r, () = watch => unreachable!() };
            *p.pid.lock().unwrap() = None;
            check("The export", status.map_err(|e| Error::msg(e.to_string()))?, &stderr, self.dialect(), server)?;
            size.sync_all().map_err(cannot)?;
            std::fs::rename(&tmp, path).map_err(cannot)?;
            Ok(size.metadata().map_or(0, |m| m.len()))
        };
        p.stoppable(work).await
    }

    async fn dump_lite(&self, path: &Path, tmp: std::ffi::OsString, parts: Parts, p: &Progress) -> Result<u64> {
        self.not_itself(path)?;
        let cannot = |e: io::Error| Error::msg(format!("Cannot write {}: {e}", path.display()));
        // Before the file is created, so that nothing is left behind when this fails
        self.ping().await?;
        let file = std::fs::File::create(&tmp).map_err(cannot)?;
        let _partial = Partial(tmp.clone());
        let out = file.try_clone().map_err(cannot)?;
        let watch = p.watch();
        self.on_lite(p, move |db| script::export(db, out, parts, &watch)).await?;
        file.sync_all().map_err(cannot)?;
        std::fs::rename(&tmp, path).map_err(cannot)?;
        Ok(file.metadata().map_or(0, |m| m.len()))
    }

    async fn on_lite(&self, p: &Progress, job: impl FnOnce(&mut lite::Db) -> Result<()> + Send + 'static) -> Result<()> {
        self.with(async |c: &mut Conn| {
            let Conn::Lite(l) = c else { unreachable!("only for SQLite") };
            *p.lite.lock().unwrap() = Some(l.canceller());
            let r = l.call(job).await;
            *p.lite.lock().unwrap() = None;
            r
        })
        .await
    }

    /// Run a SQL script or restore a dump into this database.
    pub async fn restore(&self, path: &Path, p: &Progress) -> Result<()> {
        if self.config.read_only {
            return Err(Error::msg("This connection is read-only"));
        }
        p.stoppable(self.restore_all(path, p)).await
    }

    async fn restore_all(&self, path: &Path, p: &Progress) -> Result<()> {
        let d = self.dialect();
        let cannot = |e: io::Error| Error::msg(format!("Cannot read {}: {e}", path.display()));
        let failed = |e: io::Error| Error::msg(e.to_string());
        self.not_itself(path)?;
        let mut file = tokio::fs::File::open(path).await.map_err(cannot)?;
        let mut head = Vec::new();
        (&mut file).take(512).read_to_end(&mut head).await.map_err(cannot)?;
        let archive = match (content(&head), d) {
            (Content::Unusable(why), _) => return Err(Error::msg(why)),
            (Content::SqliteFile, _) => return Err(Error::msg("This is a SQLite database, not a script. Open it with + Connection, and export it as .sql to import it elsewhere")),
            (Content::PgArchive, Dialect::MySql) => return Err(Error::msg("This is a PostgreSQL dump. It cannot be imported into MySQL")),
            (Content::PgArchive, Dialect::Sqlite) => return Err(Error::msg("This is a PostgreSQL dump. It cannot be imported into SQLite")),
            (Content::PgArchive, _) => true,
            (Content::Script, _) => false,
        };
        if d == Dialect::Sqlite {
            p.total.store(file.metadata().await.map_err(cannot)?.len(), Relaxed);
            let (path, watch) = (path.to_path_buf(), p.watch());
            return self.on_lite(p, move |db| script::import(db, &path, &watch)).await;
        }
        let server = self.server().await?;
        let hold = self.tunnel().await?;
        let tunnel = hold.as_ref().map(|t| t.local_port);
        let mut to = match d {
            Dialect::Postgres => {
                let mut t = self.pg_tool("psql", tunnel)?;
                // All or nothing, unless the script manages transactions itself.
                t.args(["--no-psqlrc", "--quiet", "--single-transaction", "--set=ON_ERROR_STOP=1", "--file=-"]).env("PGCLIENTENCODING", "UTF8");
                t
            }
            Dialect::MySql => {
                let mut t = self.my_tool(&["mysql", "mariadb"], tunnel).await?;
                // Binary mode also keeps `\!` in a script from starting programs.
                t.args(["--binary-mode", "--batch"]).arg(format!("--database={}", self.database));
                t
            }
            Dialect::Sqlite => unreachable!("handled above"),
        };
        // Everything is piped through here: an archive becomes a script on the way.
        let mut source = None;
        if archive {
            let mut t = tool(d, &["pg_restore"])?;
            t.args(["--no-owner", "--no-privileges", "--file=-"]).arg("--").arg(std::path::absolute(path).map_err(cannot)?).stdout(Stdio::piped());
            source = Some(t.spawn().map_err(failed)?);
        } else {
            p.total.store(file.metadata().await.map_err(cannot)?.len(), Relaxed);
        }
        let mut child = to.stdin(Stdio::piped()).spawn().map_err(failed)?;
        *p.pid.lock().unwrap() = child.id();
        let errors = tokio::spawn(read_errors(child.stderr.take().unwrap()));
        let skip = d == Dialect::Postgres && server < 170000;
        let fed = match &mut source {
            None => {
                drop(file);
                let file = tokio::fs::File::open(path).await.map_err(cannot)?;
                feed(file, &mut child, skip, p).await
            }
            Some(s) => {
                let (out, err) = (s.stdout.take().unwrap(), s.stderr.take().unwrap());
                let (fed, said) = tokio::join!(feed(out, &mut child, skip, p), read_errors(err));
                // A script that breaks off must not be committed: psql is stopped here, before it
                // sees the end of its input.
                if fed.is_ok() {
                    let status = s.wait().await.map_err(failed)?;
                    if let Err(e) = check("pg_restore", status, &said, d, server) {
                        let _ = child.kill().await;
                        return Err(e);
                    }
                }
                fed
            }
        };
        // If the tool gave up early, its own message says why.
        if let Err(e) = &fed
            && e.kind() != io::ErrorKind::BrokenPipe
        {
            let e = cannot(io::Error::new(e.kind(), e.to_string()));
            let _ = child.kill().await;
            return Err(e);
        }
        drop(child.stdin.take());
        let status = child.wait().await.map_err(failed)?;
        *p.pid.lock().unwrap() = None;
        check("The import", status, &errors.await.unwrap_or_default(), d, server)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognises_files() {
        assert_eq!(content(b"PGDMP\x01\x0f"), Content::PgArchive);
        assert_eq!(content(b"SQLite format 3\0\x10\0"), Content::SqliteFile);
        assert_eq!(content("-- é\nselect 1;".as_bytes()), Content::Script);
        for bad in [&b""[..], b"\x1f\x8b\x08", b"PK\x03\x04", b"ab\0c", b"\xff\xfes\0"] {
            assert!(matches!(content(bad), Content::Unusable(_)), "{bad:?}");
        }
    }

    #[test]
    fn explains_errors() {
        let pg = |s| explain(s, Dialect::Postgres, 170002);
        assert_eq!(pg("psql:<stdin>:9: NOTICE:  x\npsql:<stdin>:12: ERROR:  syntax error at \"x\"\nLINE 1: x\n"), "Line 12: ERROR:  syntax error at \"x\"\nLINE 1: x");
        assert!(pg("pg_dump: error: aborting because of server version mismatch").ends_with("postgresql-client-17"));
        assert_eq!(explain("mysqldump: [Warning] x\nERROR 1064 (42000) at line 1: y", Dialect::MySql, 0), "ERROR 1064 (42000) at line 1: y");
        assert_eq!(pg(""), "");
    }
}
