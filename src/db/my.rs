use super::*;
use crate::config::TlsMode;
use mysql_async::{
    Opts, OptsBuilder, SslOpts, Value,
    consts::{ColumnType, StatusFlags},
    prelude::Queryable,
};

pub struct My {
    conn: mysql_async::Conn,
    opts: Opts,
    limited: Option<usize>,
}

#[derive(Clone)]
pub struct MyCancel {
    opts: Opts,
    id: u32,
}

impl MyCancel {
    /// MySQL cancels from a second connection.
    pub async fn cancel(&self) {
        if let Ok(mut c) = mysql_async::Conn::new(self.opts.clone()).await {
            let _ = c.query_drop(format!("KILL QUERY {}", self.id)).await;
            let _ = c.disconnect().await;
        }
    }
}

fn conv(e: mysql_async::Error) -> Error {
    match e {
        mysql_async::Error::Server(s) => {
            Error::Db(DbError { message: s.message, code: s.code.to_string(), ..Default::default() })
        }
        mysql_async::Error::Io(e) => {
            let m = e.to_string();
            let lost = ["close_notify", "reset by peer", "Broken pipe", "early eof", "unexpected end"].iter().any(|x| m.contains(x));
            Error::msg(if lost { "The server closed the connection. Run again to reconnect".into() } else { format!("Connection error: {m}") })
        }
        mysql_async::Error::Driver(mysql_async::DriverError::ConnectionClosed) => {
            Error::msg("The server closed the connection. Run again to reconnect")
        }
        e => Error::msg(e.to_string()),
    }
}

fn columns(cols: &[mysql_async::Column]) -> Vec<Column> {
    use ColumnType::*;
    cols.iter()
        .map(|c| {
            let t = c.column_type();
            // Character set 63 is "binary"
            let bin = c.character_set() == 63;
            let blobby = matches!(
                t,
                MYSQL_TYPE_STRING | MYSQL_TYPE_VAR_STRING | MYSQL_TYPE_VARCHAR | MYSQL_TYPE_BLOB | MYSQL_TYPE_TINY_BLOB
                    | MYSQL_TYPE_MEDIUM_BLOB | MYSQL_TYPE_LONG_BLOB
            );
            let name = match t {
                MYSQL_TYPE_TINY => "tinyint",
                MYSQL_TYPE_SHORT => "smallint",
                MYSQL_TYPE_INT24 => "mediumint",
                MYSQL_TYPE_LONG => "int",
                MYSQL_TYPE_LONGLONG => "bigint",
                MYSQL_TYPE_FLOAT => "float",
                MYSQL_TYPE_DOUBLE => "double",
                MYSQL_TYPE_DECIMAL | MYSQL_TYPE_NEWDECIMAL => "decimal",
                MYSQL_TYPE_YEAR => "year",
                MYSQL_TYPE_BIT => "bit",
                MYSQL_TYPE_DATE | MYSQL_TYPE_NEWDATE => "date",
                MYSQL_TYPE_DATETIME | MYSQL_TYPE_DATETIME2 => "datetime",
                MYSQL_TYPE_TIMESTAMP | MYSQL_TYPE_TIMESTAMP2 => "timestamp",
                MYSQL_TYPE_TIME | MYSQL_TYPE_TIME2 => "time",
                MYSQL_TYPE_JSON => "json",
                MYSQL_TYPE_ENUM => "enum",
                MYSQL_TYPE_SET => "set",
                MYSQL_TYPE_GEOMETRY => "geometry",
                MYSQL_TYPE_STRING if bin => "binary",
                MYSQL_TYPE_STRING => "char",
                MYSQL_TYPE_VARCHAR | MYSQL_TYPE_VAR_STRING if bin => "varbinary",
                MYSQL_TYPE_VARCHAR | MYSQL_TYPE_VAR_STRING => "varchar",
                _ if blobby && bin => "blob",
                _ if blobby => "text",
                _ => "",
            };
            Column {
                name: c.name_str().into_owned(),
                type_name: name.into(),
                numeric: matches!(
                    t,
                    MYSQL_TYPE_TINY | MYSQL_TYPE_SHORT | MYSQL_TYPE_INT24 | MYSQL_TYPE_LONG | MYSQL_TYPE_LONGLONG
                        | MYSQL_TYPE_FLOAT | MYSQL_TYPE_DOUBLE | MYSQL_TYPE_DECIMAL | MYSQL_TYPE_NEWDECIMAL
                        | MYSQL_TYPE_YEAR | MYSQL_TYPE_BIT
                ),
                // Real binary columns only: some functions label plain text as binary.
                binary: t == MYSQL_TYPE_GEOMETRY || (bin && blobby && !c.org_table_ref().is_empty()),
                origin: (!c.org_table_ref().is_empty() && !c.org_name_ref().is_empty()).then(|| Origin::My {
                    schema: c.schema_str().into_owned(),
                    table: c.org_table_str().into_owned(),
                    column: c.org_name_str().into_owned(),
                }),
            }
        })
        .collect()
}

/// Text form of a value, reusing `buf`. Returns false for NULL.
fn render(v: &Value, col: &Column, buf: &mut String) -> bool {
    use std::fmt::Write;
    buf.clear();
    match v {
        Value::NULL => return false,
        Value::Bytes(b) if col.type_name == "bit" => {
            let n = b.iter().fold(0u64, |a, &x| (a << 8) | x as u64);
            let _ = write!(buf, "{n}");
        }
        Value::Bytes(b) => match std::str::from_utf8(b) {
            Ok(s) if !col.binary => buf.push_str(s),
            _ => {
                buf.push_str("0x");
                for x in b {
                    let _ = write!(buf, "{x:02X}");
                }
            }
        },
        other => {
            let s = other.as_sql(true);
            buf.push_str(s.trim_matches('\''));
        }
    }
    true
}

impl My {
    pub async fn connect(c: &ConnConfig, s: &Secrets, database: &str, tunnel_port: Option<u16>, found_rows: bool) -> Result<My> {
        let host = c.host.trim();
        // The lexer and quoting rely on backslash escapes being on.
        let mut setup = vec!["SET SESSION sql_mode = REPLACE(@@SESSION.sql_mode, 'NO_BACKSLASH_ESCAPES', '')".to_string()];
        if c.read_only {
            setup.push("SET SESSION TRANSACTION READ ONLY".into());
        }
        let mut b = OptsBuilder::default()
            .user(Some(c.user.trim()))
            .pass((!s.db_password.is_empty()).then(|| s.db_password.clone()))
            .db_name((!database.is_empty()).then(|| database.to_string()))
            // Never let the driver swap our address for the server's local socket path:
            // through a tunnel that could reach a different server on this machine.
            .prefer_socket(false)
            .tcp_keepalive(Some(Duration::from_secs(60)))
            .client_found_rows(found_rows)
            .init(setup);
        b = match tunnel_port {
            Some(p) => b.ip_or_hostname("127.0.0.1").tcp_port(p),
            None if host.starts_with('/') => b.socket(Some(host)),
            None => b.ip_or_hostname(host).tcp_port(c.port),
        };
        let ssl = (c.tls != TlsMode::Disable && !(host.starts_with('/') && tunnel_port.is_none())).then(|| {
            let mut o = SslOpts::default();
            if c.tls != TlsMode::Verify {
                return o.with_danger_accept_invalid_certs(true).with_danger_skip_domain_validation(true);
            }
            if tunnel_port.is_some() {
                o = o.with_danger_tls_hostname_override(Some(host.to_string()));
            }
            if c.ca_path.trim().is_empty() {
                o
            } else {
                o.with_root_certs(vec![PathBuf::from(c.ca_path.trim()).into()])
            }
        });
        let opts: Opts = b.clone().ssl_opts(ssl.clone()).into();
        let (conn, opts) = match mysql_async::Conn::new(opts.clone()).await {
            Ok(conn) => (conn, opts),
            Err(mysql_async::Error::Driver(mysql_async::DriverError::NoClientSslFlagFromServer)) if c.tls == TlsMode::Prefer => {
                let opts: Opts = b.ssl_opts(None).into();
                (mysql_async::Conn::new(opts.clone()).await.map_err(conv)?, opts)
            }
            Err(e) => return Err(conv(e)),
        };
        Ok(My { conn, opts, limited: None })
    }

    pub fn is_closed(&self) -> bool {
        self.conn.is_disconnected()
    }
    pub fn canceller(&self) -> MyCancel {
        MyCancel { opts: self.opts.clone(), id: self.conn.id() }
    }
    /// Rows the last UPDATE found, whether or not their values changed.
    pub fn matched(&self) -> Option<u64> {
        self.conn.info().strip_prefix("Rows matched: ")?.split(' ').next()?.parse().ok()
    }
    pub fn txn(&self) -> Txn {
        match self.conn.last_ok_packet() {
            Some(p) if p.status_flags().contains(StatusFlags::SERVER_STATUS_IN_TRANS) => Txn::Open,
            _ => Txn::Idle,
        }
    }

    /// Let the server stop a plain SELECT early; must be off for everything else.
    async fn set_limit(&mut self, limit: Option<usize>) -> Result<()> {
        if self.limited != limit {
            let v = limit.map_or("DEFAULT".to_string(), |l| l.to_string());
            self.conn.query_drop(format!("SET SESSION sql_select_limit = {v}")).await.map_err(conv)?;
            self.limited = limit;
        }
        Ok(())
    }

    pub async fn execute(&mut self, sql: &str, limit: usize) -> Result<Vec<Output>> {
        let select = sql::classify(sql, Dialect::MySql) == sql::Class::Select;
        self.set_limit((select && limit < u32::MAX as usize).then(|| limit + 1)).await?;
        let killer = self.canceller();
        let mut killed = false;
        let mut out = vec![];
        let mut res = self.conn.query_iter(sql).await.map_err(conv)?;
        let mut buf = String::new();
        loop {
            let cols = res.columns().filter(|c| !c.is_empty());
            let Some(cols) = cols else {
                out.push(Output::Affected(res.affected_rows()));
                // Step over the empty result.
                if res.next().await.map_err(conv)?.is_none() && res.is_empty() {
                    break;
                }
                continue;
            };
            let mut rs = ResultSet::new(columns(&cols));
            loop {
                match res.next().await {
                    Ok(Some(row)) => {
                        if rs.is_full(limit) {
                            rs.truncated = true;
                            // An explicit LIMIT overrides sql_select_limit: stop the server
                            // instead of reading millions of rows. Harmless to a pure read.
                            if select && !killed {
                                killed = true;
                                killer.cancel().await;
                            }
                            continue;
                        }
                        for (i, c) in rs.columns.clone().iter().enumerate() {
                            let some = render(row.as_ref(i).unwrap_or(&Value::NULL), c, &mut buf);
                            rs.push(some.then_some(buf.as_str()));
                        }
                    }
                    Ok(None) => break,
                    // 1317: query execution was interrupted, by us
                    Err(mysql_async::Error::Server(e)) if killed && e.code == 1317 => break,
                    Err(e) => return Err(conv(e)),
                }
            }
            rs.shrink();
            out.push(Output::Rows(rs));
            if res.is_empty() {
                break;
            }
        }
        drop(res);
        // CALL ends with an OK packet that carries no information.
        if out.len() > 1 && matches!(out.last(), Some(Output::Affected(_))) && out.iter().any(|o| matches!(o, Output::Rows(_))) {
            out.pop();
        }
        Ok(out)
    }

    pub async fn stream(&mut self, sql: &str, sink: &mut (dyn RowSink + Send)) -> Result<u64> {
        let io = |e: std::io::Error| Error::msg(format!("Writing the file failed: {e}"));
        if sql::classify(sql, Dialect::MySql) != sql::Class::Select {
            return Err(Error::msg("Only SELECT queries can be exported"));
        }
        self.set_limit(None).await?;
        let mut res = self.conn.query_iter(sql).await.map_err(conv)?;
        let cols = columns(res.columns_ref());
        sink.columns(&cols).map_err(io)?;
        let mut bufs = vec![String::new(); cols.len()];
        let mut nulls = vec![false; cols.len()];
        let mut n = 0;
        while let Some(row) = res.next().await.map_err(conv)? {
            for (i, c) in cols.iter().enumerate() {
                nulls[i] = !render(row.as_ref(i).unwrap_or(&Value::NULL), c, &mut bufs[i]);
            }
            let cells: Vec<Option<&str>> = bufs.iter().zip(&nulls).map(|(b, null)| (!null).then_some(b.as_str())).collect();
            sink.row(&cells, &[]).map_err(io)?;
            n += 1;
        }
        Ok(n)
    }
}

use std::path::PathBuf;
