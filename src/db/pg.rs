use super::*;
use crate::config::TlsMode;
use futures_util::{StreamExt, future::poll_fn};
use rustls::{
    DigitallySignedStruct, SignatureScheme,
    client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    pki_types::{CertificateDer, ServerName, UnixTime, pem::PemObject},
};
use tokio_postgres::{
    AsyncMessage, CancelToken, Client, SimpleQueryMessage,
    config::SslMode,
    error::{ErrorPosition, SqlState},
    types::Type,
};
use tokio_postgres_rustls::MakeRustlsConnect;

pub struct Pg {
    client: Client,
    tls: MakeRustlsConnect,
    notices: Arc<Mutex<Vec<String>>>,
    pub txn: Txn,
}

#[derive(Clone)]
pub struct PgCancel {
    token: CancelToken,
    tls: MakeRustlsConnect,
}

impl PgCancel {
    pub async fn cancel(&self) {
        let _ = self.token.cancel_query(self.tls.clone()).await;
    }
}

#[derive(Debug)]
struct AcceptAny(Arc<rustls::crypto::CryptoProvider>);

impl ServerCertVerifier for AcceptAny {
    fn verify_server_cert(&self, _: &CertificateDer<'_>, _: &[CertificateDer<'_>], _: &ServerName<'_>, _: &[u8], _: UnixTime) -> std::result::Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }
    fn verify_tls12_signature(&self, m: &[u8], c: &CertificateDer<'_>, d: &DigitallySignedStruct) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(m, c, d, &self.0.signature_verification_algorithms)
    }
    fn verify_tls13_signature(&self, m: &[u8], c: &CertificateDer<'_>, d: &DigitallySignedStruct) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(m, c, d, &self.0.signature_verification_algorithms)
    }
    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

fn tls_config(mode: TlsMode, ca_path: &str) -> Result<rustls::ClientConfig> {
    #[allow(deprecated)] // smaller than aws-lc, and TLS here needs no post-quantum exchange
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let b = rustls::ClientConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .map_err(|e| Error::msg(format!("TLS: {e}")))?;
    if mode != TlsMode::Verify {
        return Ok(b.dangerous().with_custom_certificate_verifier(Arc::new(AcceptAny(provider))).with_no_client_auth());
    }
    let mut roots = rustls::RootCertStore::empty();
    if ca_path.trim().is_empty() {
        roots.add_parsable_certificates(rustls_native_certs::load_native_certs().certs);
    } else {
        let certs = CertificateDer::pem_file_iter(ca_path.trim())
            .and_then(|i| i.collect::<std::result::Result<Vec<_>, _>>())
            .map_err(|e| Error::msg(format!("Cannot read CA certificate {ca_path}: {e}")))?;
        roots.add_parsable_certificates(certs);
    }
    Ok(b.with_root_certificates(roots).with_no_client_auth())
}

/// Convert a server error. `sent` is the full text sent, `prefix` how much of it we prepended.
fn conv(e: tokio_postgres::Error, sent: &str, prefix: usize) -> Error {
    let Some(d) = e.as_db_error() else {
        // The driver's own message hides the cause ("error connecting to server").
        let mut m = e.to_string();
        let mut src = std::error::Error::source(&e);
        while let Some(s) = src {
            let t = s.to_string();
            if !m.contains(&t) {
                m = format!("{m}: {t}");
            }
            src = s.source();
        }
        return Error::msg(m);
    };
    let position = match d.position() {
        // 1-based character offset
        Some(ErrorPosition::Original(p)) => sent
            .char_indices()
            .nth((*p as usize).saturating_sub(1))
            .map(|(i, _)| i)
            .or(Some(sent.len()))
            .and_then(|i| i.checked_sub(prefix)),
        _ => None,
    };
    Error::Db(DbError {
        message: d.message().to_string(),
        code: d.code().code().to_string(),
        detail: d.detail().unwrap_or_default().to_string(),
        hint: d.hint().unwrap_or_default().to_string(),
        position,
    })
}

fn is_numeric(t: &Type) -> bool {
    [Type::INT2, Type::INT4, Type::INT8, Type::FLOAT4, Type::FLOAT8, Type::NUMERIC, Type::OID, Type::MONEY].contains(t)
}

const CURSOR: &str = "burrow_cur";

impl Pg {
    pub async fn connect(c: &ConnConfig, s: &Secrets, database: &str, tunnel_port: Option<u16>) -> Result<Pg> {
        let mut cfg = tokio_postgres::Config::new();
        let host = c.host.trim();
        cfg.user(c.user.trim())
            .dbname(if database.is_empty() { "postgres" } else { database })
            .application_name("burrow")
            .connect_timeout(CONNECT_TIMEOUT)
            .keepalives(true)
            .keepalives_idle(Duration::from_secs(60));
        if !s.db_password.is_empty() {
            cfg.password(&s.db_password);
        }
        match tunnel_port {
            // Dial the tunnel but keep the real name for certificate verification.
            Some(p) => {
                cfg.host(if host.starts_with('/') { "localhost" } else { host })
                    .hostaddr(std::net::Ipv4Addr::LOCALHOST.into())
                    .port(p);
            }
            None => {
                cfg.host(host).port(c.port);
            }
        }
        cfg.ssl_mode(match c.tls {
            TlsMode::Disable => SslMode::Disable,
            TlsMode::Prefer => SslMode::Prefer,
            TlsMode::Require | TlsMode::Verify => SslMode::Require,
        });
        if c.read_only {
            cfg.options("-c default_transaction_read_only=on");
        }
        let tls = MakeRustlsConnect::new(tls_config(c.tls, &c.ca_path)?);
        let (client, mut connection) = cfg.connect(tls.clone()).await.map_err(|e| conv(e, "", 0))?;
        let notices = Arc::new(Mutex::new(Vec::new()));
        let sink = notices.clone();
        tokio::spawn(async move {
            while let Some(Ok(m)) = poll_fn(|cx| connection.poll_message(cx)).await {
                if let AsyncMessage::Notice(n) = m {
                    let mut v = sink.lock().unwrap();
                    if v.len() < 1000 {
                        v.push(format!("{}: {}", n.severity(), n.message()));
                    }
                }
            }
        });
        Ok(Pg { client, tls, notices, txn: Txn::Idle })
    }

    pub fn is_closed(&self) -> bool {
        self.client.is_closed()
    }
    pub fn canceller(&self) -> PgCancel {
        PgCancel { token: self.client.cancel_token(), tls: self.tls.clone() }
    }
    pub fn take_notices(&mut self) -> Vec<String> {
        std::mem::take(&mut self.notices.lock().unwrap())
    }

    pub async fn execute(&mut self, sql: &str, limit: usize) -> Result<Vec<Output>> {
        let d = Dialect::Postgres;
        let first = sql::first_word(sql, d);
        if first == "copy" && (sql::has_word(sql, d, "stdin") || sql::has_word(sql, d, "stdout")) {
            return Err(Error::msg("COPY with STDIN or STDOUT needs psql. Use the Export button to save results to a file"));
        }
        let class = sql::classify(sql, d);
        let r = if class == sql::Class::Select && self.txn != Txn::Failed {
            self.select(sql, limit).await.map(|r| vec![Output::Rows(r)])
        } else {
            self.plain(sql, limit).await
        };
        if class == sql::Class::Transaction || self.txn != Txn::Idle {
            self.probe().await;
        }
        r
    }

    /// Find out whether the server considers a transaction open.
    async fn probe(&mut self) {
        self.txn = match self.client.batch_execute("SAVEPOINT burrow_probe").await {
            Ok(()) => {
                let _ = self.client.batch_execute("RELEASE SAVEPOINT burrow_probe").await;
                Txn::Open
            }
            Err(e) if e.code() == Some(&SqlState::IN_FAILED_SQL_TRANSACTION) => Txn::Failed,
            Err(_) => Txn::Idle,
        };
    }

    async fn describe(&self, sql: &str) -> Result<Vec<Column>> {
        let st = self.client.prepare(sql).await.map_err(|e| conv(e, sql, 0))?;
        Ok(st
            .columns()
            .iter()
            .map(|c| Column {
                name: c.name().to_string(),
                type_name: c.type_().name().to_string(),
                numeric: is_numeric(c.type_()),
                binary: *c.type_() == Type::BYTEA,
                origin: c.table_oid().zip(c.column_id()).filter(|o| o.0 != 0).map(|(table, column)| Origin::Pg { table, column }),
            })
            .collect())
    }

    /// Open a cursor for a read query and run `FETCH fetch` in the same round trip.
    fn open_cursor(&self, sql: &str, fetch: &str) -> (String, usize) {
        let begin = if self.txn == Txn::Idle { "BEGIN; " } else { "" };
        let prefix = format!("{begin}DECLARE {CURSOR} NO SCROLL CURSOR FOR ");
        (format!("{prefix}{sql}\n; FETCH {fetch} FROM {CURSOR}"), prefix.len())
    }

    async fn close_cursor(&self) -> Result<()> {
        let end = if self.txn == Txn::Idle { "COMMIT".to_string() } else { format!("CLOSE {CURSOR}") };
        self.client.batch_execute(&end).await.map_err(|e| conv(e, "", 0))
    }

    async fn abandon_cursor(&self) {
        if self.txn == Txn::Idle {
            let _ = self.client.batch_execute("ROLLBACK").await;
        }
    }

    /// Reads go through a cursor so a huge table costs only the rows we show.
    async fn select(&mut self, sql: &str, limit: usize) -> Result<ResultSet> {
        let columns = self.describe(sql).await?;
        if columns.is_empty() {
            self.plain(sql, limit).await?;
            return Ok(ResultSet::default());
        }
        let fetch = if limit >= i32::MAX as usize { "ALL".into() } else { format!("FORWARD {}", limit + 1) };
        let (text, prefix) = self.open_cursor(sql, &fetch);
        let mut rs = ResultSet::new(columns);
        if let Err(e) = self.collect(&text, &mut rs, limit).await {
            self.abandon_cursor().await;
            return Err(conv(e, &text, prefix));
        }
        self.close_cursor().await?;
        rs.shrink();
        Ok(rs)
    }

    async fn collect(&self, text: &str, rs: &mut ResultSet, limit: usize) -> std::result::Result<(), tokio_postgres::Error> {
        let stream = self.client.simple_query_raw(text).await?;
        let mut stream = std::pin::pin!(stream);
        while let Some(m) = stream.next().await {
            if let SimpleQueryMessage::Row(r) = m? {
                if rs.is_full(limit) {
                    rs.truncated = true;
                } else {
                    for i in 0..rs.columns.len() {
                        rs.push(r.get(i));
                    }
                }
            }
        }
        Ok(())
    }

    /// Send the statement as is. Rows beyond `limit` are read and discarded.
    pub async fn plain(&mut self, sql: &str, limit: usize) -> Result<Vec<Output>> {
        let stream = self.client.simple_query_raw(sql).await.map_err(|e| conv(e, sql, 0))?;
        let mut stream = std::pin::pin!(stream);
        let mut out = vec![];
        let mut cur: Option<ResultSet> = None;
        while let Some(m) = stream.next().await {
            match m.map_err(|e| conv(e, sql, 0))? {
                SimpleQueryMessage::RowDescription(cols) => {
                    cur = Some(ResultSet::new(
                        cols.iter().map(|c| Column { name: c.name().to_string(), ..Default::default() }).collect(),
                    ));
                }
                SimpleQueryMessage::Row(r) => {
                    if let Some(rs) = &mut cur {
                        if rs.is_full(limit) {
                            rs.truncated = true;
                        } else {
                            for i in 0..r.len() {
                                rs.push(r.get(i));
                            }
                        }
                    }
                }
                SimpleQueryMessage::CommandComplete(n) => out.push(match cur.take() {
                    Some(mut rs) => {
                        rs.shrink();
                        Output::Rows(rs)
                    }
                    None => Output::Affected(n),
                }),
                _ => {}
            }
        }
        Ok(out)
    }

    pub async fn stream(&mut self, sql: &str, sink: &mut (dyn RowSink + Send)) -> Result<u64> {
        let io = |e: std::io::Error| Error::msg(format!("Writing the file failed: {e}"));
        if sql::classify(sql, Dialect::Postgres) != sql::Class::Select {
            return Err(Error::msg("Only SELECT queries can be exported"));
        }
        let columns = self.describe(sql).await?;
        sink.columns(&columns).map_err(io)?;
        let (text, prefix) = self.open_cursor(sql, "FORWARD 2000");
        let next = format!("FETCH FORWARD 2000 FROM {CURSOR}");
        let mut total = 0;
        let mut q = text.clone();
        loop {
            let batch = async {
                let s = self.client.simple_query_raw(&q).await.map_err(|e| conv(e, &q, prefix))?;
                let mut s = std::pin::pin!(s);
                let mut n = 0u64;
                while let Some(m) = s.next().await {
                    if let SimpleQueryMessage::Row(r) = m.map_err(|e| conv(e, &q, prefix))? {
                        let cells: Vec<_> = (0..columns.len()).map(|i| r.get(i)).collect();
                        sink.row(&cells, &[]).map_err(io)?;
                        n += 1;
                    }
                }
                Ok(n)
            };
            match batch.await {
                Ok(0) => break,
                Ok(n) => total += n,
                Err(e) => {
                    self.abandon_cursor().await;
                    return Err(e);
                }
            }
            q.clone_from(&next);
        }
        self.close_cursor().await?;
        Ok(total)
    }
}
