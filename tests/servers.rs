//! Integration tests against real servers. See tests/servers.sh.

use burrow::{
    config::*,
    db::{meta::*, *},
    export::{self, Format},
    sql::Dialect,
    ssh::{self, Tunnels},
};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

fn cfg(d: Dialect, port: u16) -> ConnConfig {
    ConnConfig {
        id: format!("{d:?}{port}{:?}", std::thread::current().id()),
        dialect: d,
        host: "127.0.0.1".into(),
        port,
        user: if d == Dialect::Postgres { "postgres" } else { "root" }.into(),
        ..Default::default()
    }
}
fn pg() -> ConnConfig {
    cfg(Dialect::Postgres, 55432)
}
fn my() -> ConnConfig {
    cfg(Dialect::MySql, 53306)
}
fn maria() -> ConnConfig {
    cfg(Dialect::MySql, 53307)
}
fn secrets(c: &ConnConfig, ssh: &str) -> Secrets {
    let p = if c.dialect == Dialect::Postgres { "pgpass" } else { "mypass" };
    Secrets { db_password: p.into(), ssh_secret: ssh.into() }
}
fn session(c: ConnConfig, db: &str) -> Arc<Session> {
    let s = secrets(&c, "");
    Session::new(Arc::new(c), s, db, false, Default::default())
}
/// A fresh database for one test.
async fn scratch(c: ConnConfig, name: &str) -> Arc<Session> {
    let admin = session(c.clone(), "");
    for q in [format!("DROP DATABASE IF EXISTS {name}"), format!("CREATE DATABASE {name}")] {
        admin.run(&q, 1).await.pop().unwrap().result.unwrap();
    }
    session(c, name)
}
async fn ok(s: &Session, sql: &str) -> Vec<Output> {
    let mut out = vec![];
    for o in s.run(sql, 500).await {
        out.extend(o.result.unwrap_or_else(|e| panic!("{e}\n{}", o.sql)));
    }
    out
}
async fn err(s: &Session, sql: &str) -> DbError {
    match s.run(sql, 500).await.pop().unwrap().result {
        Err(Error::Db(e)) => e,
        r => panic!("expected an error: {r:?}"),
    }
}
fn rows(o: &Output) -> &ResultSet {
    match o {
        Output::Rows(r) => r,
        o => panic!("expected rows: {o:?}"),
    }
}
fn cells(r: &ResultSet, row: usize) -> Vec<Option<&str>> {
    (0..r.columns.len()).map(|c| r.get(row, c)).collect()
}

#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn pg_types_and_limits() {
    let s = scratch(pg(), "t_types").await;
    let o = ok(&s, "create type mood as enum ('ok','sad'); \
        select 1::int, 12345678901234567890.123::numeric, null::text, ''::text, 'é😀'::text, true, '{1,2}'::int[], \
        '{\"a\": 1}'::jsonb, '\\xdeadbeef'::bytea, '2024-02-03 04:05:06.789'::timestamp, 'sad'::mood, \
        '1 day 2 hours'::interval, int4range(1,5), row(1,'x'), '10.0.0.1'::inet, 'NaN'::float8, '00000000-0000-0000-0000-000000000001'::uuid").await;
    let r = rows(&o[1]);
    assert_eq!(cells(r, 0), ["1", "12345678901234567890.123", "\0", "", "é😀", "t", "{1,2}", "{\"a\": 1}", "\\xdeadbeef",
        "2024-02-03 04:05:06.789", "sad", "1 day 02:00:00", "[1,5)", "(1,x)", "10.0.0.1", "NaN",
        "00000000-0000-0000-0000-000000000001"].map(|v| (v != "\0").then_some(v)));
    assert!(r.columns[0].numeric && r.columns[10].type_name == "mood");

    // A huge result returns promptly and is cut at the limit.
    let o = ok(&s, "select * from generate_series(1, 2000000) g -- trailing comment").await;
    assert!(rows(&o[0]).truncated && rows(&o[0]).rows() == 500);
    // Evaluated lazily, so only the rows we fetch are ever produced.
    let t = Instant::now();
    let o = ok(&s, "select generate_series(1, 2000000000)").await;
    assert!(rows(&o[0]).truncated && t.elapsed() < Duration::from_secs(2), "{:?}", t.elapsed());
    let o = ok(&s, "select 1 limit 500; (select 1) union (select 2) order by 1; table pg_am; values (1),(2); show server_version; select from pg_am").await;
    assert_eq!(rows(&o[1]).rows(), 2);
    assert!(!rows(&o[0]).truncated && rows(&o[3]).rows() == 2 && rows(&o[4]).rows() == 1);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn pg_writes_errors_transactions() {
    let s = scratch(pg(), "t_txn").await;
    let o = ok(&s, "create table t(id int primary key, v text); insert into t select g, 'x' from generate_series(1,1000) g; \
        insert into t values (2000,'r') returning id; update t set v='y' where id<=10; \
        with d as (delete from t where id=2000 returning *) select * from d; select count(*) from t").await;
    assert!(matches!(o[1], Output::Affected(1000)) && matches!(o[3], Output::Affected(10)));
    assert_eq!(rows(&o[2]).text(0, 0), "2000");
    assert_eq!(rows(&o[5]).text(0, 0), "1000");
    // RETURNING more rows than the limit must still commit everything.
    let o = s.run("insert into t select g, 'z' from generate_series(5001,7000) g returning id", 100).await;
    assert!(matches!(&o[0].result, Ok(v) if rows(&v[0]).truncated));
    assert_eq!(rows(&ok(&s, "select count(*) from t").await[0]).text(0, 0), "3000");

    // Error positions point into the statement, after multi-byte text too.
    let q = "select 'é', nope from t";
    assert_eq!(err(&s, q).await.position, Some(q.find("nope").unwrap()));
    let e = err(&s, "select 1/0 from t").await;
    assert_eq!(e.code, "22012");
    assert_eq!(s.txn(), Txn::Idle);
    let out = s.run("select 1; selec 2; select 3", 10).await;
    assert_eq!((out.len(), out[1].offset), (2, 10));

    ok(&s, "begin; update t set v='tx' where id=1; select * from t").await;
    assert_eq!(s.txn(), Txn::Open);
    err(&s, "select nope").await;
    assert_eq!(s.txn(), Txn::Failed);
    ok(&s, "rollback").await;
    assert_eq!(s.txn(), Txn::Idle);
    assert_eq!(rows(&ok(&s, "select v from t where id=1").await[0]).text(0, 0), "y");
    ok(&s, "vacuum t; create index concurrently i on t(v); create table t2 as select * from t; select * into t3 from t; explain select * from t").await;
    let o = s.run("do $$ begin raise notice 'hello; %', 5; end $$", 1).await;
    assert_eq!(o[0].notices, ["NOTICE: hello; 5"]);
    assert!(err(&s, "copy t from stdin").await.message.contains("psql"));
    ok(&s, "select 1").await;
}

async fn cancels(s: Arc<Session>, slow: &'static str) {
    ok(&s, "select 1").await;
    let s2 = s.clone();
    let t = Instant::now();
    let h = tokio::spawn(async move { s2.run(slow, 10).await.pop().unwrap().result });
    tokio::time::sleep(Duration::from_millis(400)).await;
    s.cancel().await;
    let r = h.await.unwrap();
    assert!(t.elapsed() < Duration::from_secs(4), "{:?}", t.elapsed());
    println!("{r:?}");
    assert_eq!(rows(&ok(&s, "select 7").await[0]).text(0, 0), "7", "usable after cancel");
}
#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn cancel_pg() {
    cancels(session(pg(), ""), "select pg_sleep(20)").await;
}
#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn cancel_my() {
    cancels(session(my(), ""), "select benchmark(100000000000, md5('a'))").await;
}

async fn mysql_suite(c: ConnConfig, name: &str) {
    let s = scratch(c, name).await;
    let o = ok(&s, "create table t(id bigint unsigned auto_increment primary key, v varchar(50), b varbinary(8), f bit(9), \
          d decimal(20,4), dt datetime(3), e enum('a','b'), j json, bl blob, tx text, y date) character set utf8mb4; \
        insert into t values (18446744073709551614,'é😀',x'00ff',b'100000001',1234.5,'2024-02-03 04:05:06.789','b','{\"a\":1}','abc','txt','2024-01-01'), \
          (1,null,null,null,null,null,null,null,null,'',null); \
        select * from t order by id desc; update t set v='q' where id=1").await;
    assert!(matches!(o[1], Output::Affected(2)));
    let r = rows(&o[2]);
    assert_eq!(cells(r, 0).into_iter().map(|c| c.unwrap().replace(": ", ":")).collect::<Vec<_>>(),
        ["18446744073709551614", "é😀", "0x00FF", "257", "1234.5000", "2024-02-03 04:05:06.789", "b", "{\"a\":1}", "0x616263", "txt", "2024-01-01"]);
    assert_eq!(cells(r, 1)[1], None);
    assert_eq!(cells(r, 1)[9], Some(""));

    ok(&s, "create table big(a int); insert into big with recursive n as (select 1 a union all select a+1 from n where a<1000) select a from n").await;
    let o = s.run("select * from big; select x.a from big x, big y, big z limit 900000000; select count(*) from big; insert into big select * from big; select count(*) from big", 100).await;
    let n: Vec<_> = o.iter().map(|o| rows_or_none(&o.result)).collect();
    assert_eq!(n, [Some((100, true)), Some((100, true)), Some((1, false)), None, Some((1, false))]);
    let Ok(v) = &o[4].result else { panic!() };
    assert_eq!(rows(&v[0]).text(0, 0), "2000", "limits must not affect INSERT ... SELECT");

    let o = ok(&s, "DELIMITER //\ncreate procedure p() begin select 1 a; select 2 b, 3 c; update t set v='z' where id=1; end//\nDELIMITER ;\ncall p(); select 5").await;
    assert_eq!(o.len(), 4, "{o:?}");
    assert_eq!((rows(&o[1]).text(0, 0), rows(&o[2]).text(0, 1), rows(&o[3]).text(0, 0)), ("1", "3", "5"));

    ok(&s, "begin; update t set v='tx' where id=1").await;
    assert_eq!(s.txn(), Txn::Open);
    ok(&s, "rollback").await;
    assert_eq!(s.txn(), Txn::Idle);
    assert_eq!(err(&s, "select * from missing").await.code, "1146");
    ok(&s, "show tables; explain select * from t; describe t; use mysql; select 1").await;

    // Values survive a trip through an edit, including quotes and backslashes.
    let s = Session::new(s.config.clone(), secrets(&s.config, ""), name, true, Default::default());
    let info = table(&s, name, "t").await.unwrap();
    assert_eq!(info.key, ["id"]);
    let rs = s.query("select * from t order by id").await.unwrap();
    let nasty = "a'\\'; drop table t; -- \"%_\n\t";
    let up = |set: Vec<(&str, Option<&str>)>| Change::Update { row: 0, set: set.into_iter().map(|(a, b)| (a.into(), b.map(Into::into))).collect() };
    let sql = change_sql("`t`", &rs.columns, &rs, &info.key, &up(vec![("v", Some(nasty)), ("b", Some("0xDEAD")), ("f", Some("5")), ("d", None)]), Dialect::MySql).unwrap();
    // Twice: the second changes nothing but still matches its row.
    s.apply(&[sql.clone(), sql]).await.unwrap();
    let rs = s.query("select v, hex(b), f+0, d from t order by id").await.unwrap();
    assert_eq!(cells(&rs, 0), [Some(nasty), Some("DEAD"), Some("5"), None]);

    let all = schemas(&s, name).await.unwrap();
    assert!(all[0].objects.iter().any(|o| o.name == "p" && o.kind == Kind::Routine));
    for o in &all[0].objects {
        assert!(ddl(&s, name, o).await.unwrap().to_uppercase().contains("CREATE"), "{o:?}");
    }
    assert!(databases(&s).await.unwrap().contains(&name.to_string()));
}
fn rows_or_none(r: &Result<Vec<Output>>) -> Option<(usize, bool)> {
    match &r.as_ref().unwrap()[0] {
        Output::Rows(r) => Some((r.rows(), r.truncated)),
        _ => None,
    }
}
#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn mysql_all() {
    mysql_suite(my(), "t_my").await;
}
#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn mariadb_all() {
    mysql_suite(maria(), "t_maria").await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn pg_catalog_edits_ddl() {
    let s = scratch(pg(), "t_meta").await;
    ok(&s, "create schema \"We ird\"; create sequence sq; \
        create table \"We ird\".\"Par\"\"ent\"(a int, b text, primary key(a,b)); \
        create table c(id serial primary key, a int, b text default 'it''s', g int generated always as (a*2) stored, u uuid not null unique, \
          foreign key (a,b) references \"We ird\".\"Par\"\"ent\"(a,b)); comment on table c is 'hi; there'; comment on column c.b is 'note'; \
        create index on c(lower(b)); create view v as select * from c; create materialized view mv as select 1 x; \
        create function f(x int) returns int language sql as 'select 1'; create procedure pr() language sql as 'select 1'; \
        create table nokey(x int); create table p(d date, n int) partition by range(d); create table p1 partition of p for values from ('2024-01-01') to ('2025-01-01'); \
        create table bin(k bytea primary key, n numeric)").await;
    let all = schemas(&s, "").await.unwrap();
    let public = all.iter().find(|x| x.name == "public").unwrap();
    for (n, k) in [("c", Kind::Table), ("v", Kind::View), ("mv", Kind::MatView), ("f", Kind::Routine), ("pr", Kind::Routine), ("sq", Kind::Sequence), ("p", Kind::Table)] {
        assert!(public.objects.iter().any(|o| o.name == n && o.kind == k), "{n}");
    }
    let t = table(&s, "public", "c").await.unwrap();
    assert_eq!(t.key, ["id"]);
    assert!(t.columns[3].generated && t.columns[2].comment == "note" && t.columns[2].default.contains("it''s"));
    assert_eq!(t.foreign_keys[0].ref_table, "Par\"ent");
    assert_eq!(t.foreign_keys[0].ref_columns, ["a", "b"]);
    assert_eq!(table(&s, "We ird", "Par\"ent").await.unwrap().key, ["a", "b"]);
    assert!(table(&s, "public", "nokey").await.unwrap().key.is_empty());

    // The DDL we show must recreate the objects elsewhere.
    let s2 = scratch(pg(), "t_meta2").await;
    ok(&s2, "create schema \"We ird\"").await;
    for (sch, n) in [("We ird", "Par\"ent"), ("public", "sq"), ("public", "c_id_seq"), ("public", "c"), ("public", "v"), ("public", "mv"), ("public", "f"), ("public", "p"), ("public", "p1")] {
        let o = all.iter().find(|x| x.name == sch).unwrap().objects.iter().find(|o| o.name == n).unwrap();
        ok(&s2, &ddl(&s, sch, o).await.unwrap()).await;
    }

    ok(&s, "insert into \"We ird\".\"Par\"\"ent\" values (1,'q''\\'),(2,'z')").await;
    let info = table(&s, "We ird", "Par\"ent").await.unwrap();
    let full = "\"We ird\".\"Par\"\"ent\"";
    let rs = s.query(&format!("select * from {full} order by a")).await.unwrap();
    let mk = |c: Change| change_sql(full, &rs.columns, &rs, &info.key, &c, Dialect::Postgres).unwrap();
    let good = [
        mk(Change::Update { row: 0, set: vec![("b".into(), Some("n'\\w".into()))] }),
        mk(Change::Delete { row: 1 }),
        mk(Change::Insert(vec![("a".into(), Some("3".into())), ("b".into(), Some("".into()))])),
    ];
    s.apply(&good).await.unwrap();
    // Stale rows: everything rolls back.
    let e = s.apply(&[mk(Change::Insert(vec![("a".into(), Some("9".into())), ("b".into(), Some("x".into()))])), good[0].clone()]).await;
    assert!(e.unwrap_err().to_string().contains("matched 0 rows"));
    let rs = s.query(&format!("select * from {full} order by a")).await.unwrap();
    assert_eq!((rs.rows(), rs.text(0, 1), rs.text(1, 0)), (2, "n'\\w", "3"));
    s.apply(&[change_sql("bin", &rs.columns, &rs, &[], &Change::Insert(vec![("k".into(), Some("\\x00ff".into()))]), Dialect::Postgres).unwrap()]).await.unwrap();
    assert!(change_sql("nokey", &rs.columns, &rs, &[], &Change::Delete { row: 0 }, Dialect::Postgres).is_err());

    // Export streams more rows than one batch.
    let f = std::env::temp_dir().join(format!("rgtest-{}.csv", std::process::id()));
    let n = export::to_file(&s, "select g, 'a,b' x from generate_series(1,4500) g", &f, Format::Csv, String::new()).await.unwrap();
    let text = std::fs::read_to_string(&f).unwrap();
    std::fs::remove_file(&f).unwrap();
    assert_eq!((n, text.lines().count(), text.lines().last()), (4500, 4501, Some("4500,\"a,b\"")));
}

fn ssh_cfg(mut c: ConnConfig, auth: SshAuth, key: &str) -> ConnConfig {
    c.host = if c.dialect == Dialect::Postgres { "rgtest-pg" } else { "rgtest-my" }.into();
    c.port = if c.dialect == Dialect::Postgres { 5432 } else { 3306 };
    c.ssh = SshConfig {
        enabled: true,
        host: "127.0.0.1".into(),
        port: 52222,
        user: "tunnel".into(),
        auth,
        key_path: format!("{}/{key}", std::env::var("RG_KEYS").unwrap()),
    };
    c
}
fn via(c: ConnConfig, secret: &str, t: &Arc<Tunnels>) -> Arc<Session> {
    let s = secrets(&c, secret);
    Session::new(Arc::new(c), s, "", false, t.clone())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn ssh_tunnel() {
    let hosts = std::env::var("BURROW_KNOWN_HOSTS").expect("run through tests/servers.sh");
    let _ = std::fs::remove_file(&hosts);
    let t: Arc<Tunnels> = Default::default();
    let key = ssh_cfg(pg(), SshAuth::Key, "id_plain");
    // First contact: refused until the user trusts the key.
    match via(key.clone(), "", &t).ping().await {
        Err(Error::UnknownHostKey(p)) => {
            assert!(p.fingerprint.starts_with("SHA256:"));
            ssh::trust(&p).unwrap();
        }
        r => panic!("{r:?}"),
    }
    let s = via(key.clone(), "", &t);
    assert!(s.ping().await.unwrap().contains("PostgreSQL 16"));
    dump_over_ssh(&t).await;
    assert!(via(ssh_cfg(my(), SshAuth::Password, ""), "tunnelpass", &t).ping().await.unwrap().starts_with("8.4"));
    assert!(via(ssh_cfg(pg(), SshAuth::Key, "id_enc"), "keypass", &Default::default()).ping().await.is_ok());
    assert!(via(ssh_cfg(pg(), SshAuth::Key, "id_rsa"), "", &Default::default()).ping().await.is_ok());
    let e = |c: ConnConfig, p: &'static str| async move { via(c, p, &Default::default()).ping().await.unwrap_err().to_string() };
    assert!(e(ssh_cfg(pg(), SshAuth::Key, "id_enc"), "").await.contains("passphrase"));
    assert!(e(ssh_cfg(pg(), SshAuth::Key, "id_enc"), "bad").await.contains("passphrase"));
    assert!(e(ssh_cfg(pg(), SshAuth::Password, ""), "bad").await.contains("wrong password"));
    let mut c = key.clone();
    c.host = "no-such-host".into();
    let m = e(c, "").await;
    assert!(m.contains("could not reach no-such-host"), "{m}");

    // Large transfer and cancel through the tunnel, many sessions at once.
    let r = s.query("select repeat('x', 1000) from generate_series(1, 20000)").await.unwrap();
    assert_eq!(r.rows(), 20000);
    cancels(s.clone(), "select pg_sleep(20)").await;
    let many = (0..8).map(|_| { let s = via(key.clone(), "", &t); tokio::spawn(async move { s.ping().await.is_ok() }) });
    for h in many.collect::<Vec<_>>() {
        assert!(h.await.unwrap());
    }

    // A changed host key is a hard failure.
    let text = std::fs::read_to_string(&hosts).unwrap();
    let other = std::fs::read_to_string(format!("{}/id_plain.pub", std::env::var("RG_KEYS").unwrap())).unwrap();
    std::fs::write(&hosts, format!("[127.0.0.1]:52222 {other}")).unwrap();
    let m = e(key, "").await;
    std::fs::write(&hosts, text).unwrap();
    assert!(m.contains("CHANGED"), "{m}");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn connection_modes_and_recovery() {
    for tls in [TlsMode::Disable, TlsMode::Prefer, TlsMode::Require] {
        for c in [pg(), my()] {
            let d = c.dialect;
            let s = session(ConnConfig { tls, ..c }, "");
            let q = if d == Dialect::Postgres { "select ssl from pg_stat_ssl where pid = pg_backend_pid()" } else { "show status like 'Ssl_cipher'" };
            let r = s.query(q).await.unwrap_or_else(|e| panic!("{d:?} {tls:?} {e}"));
            let on = if d == Dialect::Postgres { r.text(0, 0) == "t" } else { !r.text(0, 1).is_empty() };
            assert_eq!(on, tls != TlsMode::Disable, "{d:?} {tls:?}");
        }
    }
    // Self-signed certificates must not pass verification.
    for c in [pg(), my()] {
        assert!(session(ConnConfig { tls: TlsMode::Verify, ..c }, "").ping().await.is_err());
    }
    for c in [pg(), my()] {
        let ro = session(ConnConfig { read_only: true, ..c.clone() }, if c.dialect == Dialect::MySql { "mysql" } else { "" });
        let e = err(&ro, "create table zz(a int)").await;
        assert!(e.message.to_lowercase().contains("read") , "{e:?}");
        let mut bad = secrets(&c, "");
        bad.db_password = "wrong".into();
        let e = Session::new(Arc::new(c.clone()), bad, "", false, Default::default()).ping().await.unwrap_err();
        println!("{e}");
        let e = session(ConnConfig { port: 1, ..c.clone() }, "").ping().await.unwrap_err().to_string();
        assert!(e.to_lowercase().contains("refused"), "{e}");

        // Killed by an administrator: one clear error, then it reconnects.
        let s = session(c.clone(), "");
        let (id, kill) = if c.dialect == Dialect::Postgres { ("select pg_backend_pid()", "select pg_terminate_backend(ID)") } else { ("select connection_id()", "kill ID") };
        let id = s.query(id).await.unwrap().text(0, 0).to_string();
        ok(&session(c.clone(), ""), &kill.replace("ID", &id)).await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        let first = s.ping().await;
        println!("after kill: {first:?}");
        assert!(s.ping().await.is_ok());
    }
}

/// Editing the rows of a query, the same way on every server.
async fn edits_results(s: Arc<Session>) {
    let d = s.dialect();
    ok(&s, "create table person(id int primary key, name varchar(50), city varchar(50), boss int); \
        create table pet(id int primary key, name varchar(50)); create table nokey(a int); create view pv as select * from person; \
        insert into person values (1,'Ann','Oslo',2),(2,'Bob','Rome',null),(3,'Cy','Oslo',1); insert into pet values (1,'Rex'); insert into nokey values (1)").await;
    let get = async |q: &str| {
        let o = ok(&s, q).await;
        let rs = rows(&o[0]).clone();
        let src = source(&s, q, &rs.columns).await;
        (rs, src)
    };
    let set = |rs: &ResultSet, src: &Source, row: usize, name: &str, v: Option<&str>| {
        change_sql(&src.table, &src.columns, rs, &src.key, &Change::Update { row, set: vec![(name.into(), v.map(Into::into))] }, d).unwrap()
    };
    let name = async |id: i32| ok(&s, &format!("select name from person where id={id}")).await.iter().map(|o| rows(o).text(0, 0).to_string()).next().unwrap();

    // Aliases that lie about the column are seen through; expressions and repeats are locked.
    let (rs, src) = get("select name as city, id as nr, city as name, upper(name) as id, name from person where id in (select id from person where id < 3) order by id desc").await;
    let src = src.unwrap();
    assert_eq!(src.columns.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(), ["name", "id", "city", "", "name"]);
    assert_eq!(src.locked, [false, false, false, true, true]);
    let up = set(&rs, &src, 0, "name", Some("Bo'b\\"));
    s.apply(&[up.clone(), up]).await.unwrap(); // the second changes nothing but still matches
    assert_eq!((name(1).await.as_str(), name(2).await.as_str()), ("Ann", "Bo'b\\"));

    // Results that cannot be traced to one row of one table are refused.
    for (q, why) in [
        ("select name, city from person", "key column id"),
        ("select * from nokey", "no primary key"),
        ("select a.id, b.name from person a join person b on b.id = a.boss", "one table"),
        ("select a.id, b.name from person a, person b", "one table"),
        ("select id, name from person union all select id, name from pet", "one table"),
        ("select * from (select a.id, b.name from person a join person b on b.id = a.boss) x", "one table"),
        ("select 1 as id from person", "no column"),
        ("select * from pv", ""),
    ] {
        let e = get(q).await.1.expect_err(q);
        assert!(e.contains(why), "{q}: {e}");
    }
    let (_, src) = get("select id, (select p.name from person p where p.id = person.boss) as name from person").await;
    assert_eq!(src.unwrap().locked, [false, true], "a scalar subquery reads another row");

    // In an open transaction the edit joins it: nothing is committed behind the user's back.
    let q = "select * from person where id = 3";
    ok(&s, "begin; update person set city='Lima' where id=1").await;
    let (rs, src) = get(q).await;
    let src = src.unwrap();
    assert_eq!(s.txn(), Txn::Open, "still open after a SELECT");
    let up = set(&rs, &src, 0, "name", Some("tx"));
    s.apply(&[up.clone()]).await.unwrap();
    assert_eq!((s.txn(), name(3).await.as_str()), (Txn::Open, "tx"));
    // A failing edit undoes only itself.
    let bad = set(&rs, &src, 0, "id", Some("1"));
    assert!(s.apply(&[set(&rs, &src, 0, "name", Some("half")), bad]).await.is_err());
    assert_eq!((s.txn(), name(3).await.as_str()), (Txn::Open, "tx"));
    ok(&s, "rollback").await;
    assert_eq!(name(3).await, "Cy");
    assert_eq!(rows(&ok(&s, "select city from person where id=1").await[0]).text(0, 0), "Oslo");

    // Someone else deleted the row meanwhile.
    ok(&s, "delete from person where id=3").await;
    assert!(s.apply(&[up]).await.unwrap_err().to_string().contains("matched 0 rows"));
    assert_eq!(s.txn(), Txn::Idle);
}
#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn edits_results_pg() {
    let s = scratch(pg(), "t_edit").await;
    edits_results(s.clone()).await;
    ok(&s, "create table g(id int generated always as identity primary key, a int, b int generated always as (a*2) stored); insert into g(a) values (1)").await;
    let r = ok(&s, "select ctid, * from g").await;
    let src = source(&s, "select ctid, * from g", &rows(&r[0]).columns).await.unwrap();
    assert_eq!(src.locked, [true, true, false, true]);
    ok(&s, "begin").await;
    err(&s, "select nope").await;
    assert!(s.apply(&["update g set a=5".into()]).await.unwrap_err().to_string().contains("Roll it back"));
}
#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn edits_results_mysql() {
    edits_results(scratch(my(), "t_edit").await).await;
}
#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn edits_results_mariadb() {
    edits_results(scratch(maria(), "t_edit").await).await;
}

/// Formatted SQL must give exactly what the original gives.
async fn same_when_formatted(s: Arc<Session>, d: Dialect, queries: &[&str]) {
    for q in queries {
        let f = burrow::format::format(q, d, 0..0);
        assert_ne!(&f, q);
        let get = |o: Vec<Output>| -> Vec<Vec<Option<String>>> {
            let r = rows(o.last().unwrap());
            (0..r.rows()).map(|i| cells(r, i).into_iter().map(|c| c.map(String::from)).collect()).collect()
        };
        let (a, b) = (get(ok(&s, q).await), get(ok(&s, &f).await));
        assert!(!a.is_empty(), "{q}");
        assert_eq!(a, b, "{f}");
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn formatting_pg() {
    let s = scratch(pg(), "t_format").await;
    ok(&s, &burrow::format::format("create table t(id int primary key,name text not null default 'x',tags int[],j jsonb,constraint c check(id>-1 and name<>''));insert into t(id,name,tags,j) values(1,'a','{1,2,3}','{\"k\":\"v\"}'),(2,'b',array[4,5],null);create view v as select id,name from t where id>0;create index i on t(name,id)", Dialect::Postgres, 0..0)).await;
    same_when_formatted(
        s,
        Dialect::Postgres,
        &[
            "select id,name,tags[1:2],tags[1],-id,id-1,id- -1,1e-1,.5,j->>'k',j@>'{\"k\":\"v\"}',id::text||'x' from t order by 1",
            "with a as (select id,count(*) over(partition by name order by id rows between 1 preceding and current row) n from t),b(x) as (values(1),(2)) select a.*,b.x from a left join b on b.x=a.id and a.n between 0 and 5 where exists(select 1 from v where v.id=a.id) order by a.id limit 5 offset 0",
            "(select 1 a) union all (select 2) order by a desc",
            "select case when id=1 then 'one' when id=2 then 'two' else 'a very long text so that this expression gets broken up' end,string_agg(name,',' order by name) filter(where id>0) from t group by id having count(*)>0 order by 1",
            "select U&'\\0041',E'a\\'b','it''s',$$ x  y $$,x'ff','a'\n'b',date '2020-01-01'-1,interval '1 day'*2 -- end\n",
            "select a is distinct from 1,extract(year from date '2020-01-01'),substring('abc' from 2 for 1),a in(1,2,3),not a=2 from generate_series(1,3) as g(a) where a!=3 and(a=1 or a=2) order by a fetch first 2 rows only",
            "insert into t(id,name) values(1,'z') on conflict(id) do update set name=excluded.name||t.name where t.id=1 returning id,name=name",
        ],
    )
    .await;
}

async fn formatting_mysql_suite(c: ConnConfig) {
    let s = scratch(c, "t_format").await;
    ok(&s, &burrow::format::format("create table T(id int primary key auto_increment,name varchar(20) not null default 'x',kind enum('a','b'),key k(name));insert into T(name,kind) values('a','a'),('b','b');create view v as select id,name from T where id>0", Dialect::MySql, 0..0)).await;
    same_when_formatted(
        s,
        Dialect::MySql,
        &[
            "select id,name,-id,id--1,1e-1,.5,count(*),max( id ),\"q\",'a' 'b',x'41',_utf8mb4'z' from T group by id order by id",
            "select t.`id`,(select count(*) from v where v.id<=t.id) n from T t left join v using(id) where t.id<=>1 or t.name like '%b' && t.id in(1,2,3) order by t.id desc limit 0,5",
            "select @a:=5,@@global.max_connections>0,case kind when 'a' then left(name,1) else if(id>1,replace(name,'b','c'),null) end from T # x\n",
            "insert into T(id,name) values(1,'z') on duplicate key update name=concat('a','');select/*! straight_join*/ name from T where name regexp '^a' and id between 1 and 5",
            "with recursive n as (select 1 i union all select i+1 from n where i<5) select i,i div 2,i%2,i^1,i<<2,!i from n order by i",
        ],
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn formatting_mysql() {
    formatting_mysql_suite(my()).await;
}
#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn formatting_mariadb() {
    formatting_mysql_suite(maria()).await;
}

fn temp(name: &str) -> std::path::PathBuf {
    std::env::temp_dir().join(format!("burrow-test-{}-{name}", std::process::id()))
}
fn all(kind: dump::Kind) -> dump::Options {
    dump::Options { kind, parts: dump::Parts::All, owners: false }
}
/// A dump without the lines that differ from run to run.
fn stable(path: &std::path::Path) -> Vec<String> {
    let t = String::from_utf8_lossy(&std::fs::read(path).unwrap()).into_owned();
    t.lines().filter(|l| !["\\restrict", "\\unrestrict", "-- Dump completed", "-- Host:", "-- MySQL dump", "-- MariaDB dump", "-- Dumping events for", "-- Dumping routines for"].iter().any(|p| l.starts_with(p))).map(String::from).collect()
}

/// Export, import into an empty database, export again: nothing may differ.
async fn round_trip(from: ConnConfig, a: &str, b: &str, kinds: &[dump::Kind], tunnels: Option<(&str, Arc<Tunnels>)>) {
    let open = |db: &str| match &tunnels {
        Some((secret, t)) => Session::new(Arc::new(from.clone()), secrets(&from, secret), db, false, t.clone()),
        None => session(from.clone(), db),
    };
    let p = dump::Progress::default();
    let a_file = |end: &str| temp(&format!("{}{}{b}.{end}", from.host, from.port));
    let want = a_file("want.sql");
    let n = open(a).dump(&want, all(dump::Kind::Sql), &p).await.unwrap();
    assert_eq!(n, std::fs::metadata(&want).unwrap().len());
    for &k in kinds {
        let (file, again) = (a_file(k.ext()), a_file("again.sql"));
        open(a).dump(&file, all(k), &p).await.unwrap();
        let admin = open("");
        ok(&admin, &format!("DROP DATABASE IF EXISTS {b}")).await;
        ok(&admin, &format!("CREATE DATABASE {b}")).await;
        open(b).restore(&file, &p).await.unwrap_or_else(|e| panic!("{k:?}: {e}"));
        open(b).dump(&again, all(dump::Kind::Sql), &p).await.unwrap();
        let (x, y) = (stable(&want), stable(&again));
        assert!(x.len() > 60, "{x:?}");
        let differ = x.iter().zip(&y).find(|(x, y)| x != y);
        assert!(differ.is_none() && x.len() == y.len(), "{k:?}: {differ:#?} {} {}", x.len(), y.len());
        for f in [file, again] {
            std::fs::remove_file(f).unwrap();
        }
    }
    std::fs::remove_file(want).unwrap();
}

const PG_SAMPLE: &str = r#"
create type mood as enum ('happy', 'triste é');
create table parent (id int generated always as identity primary key, name text not null default 'x;y', m mood, created timestamptz default now());
create table child (id bigserial primary key, parent_id int references parent on delete cascade, data bytea, j jsonb, tags text[], price numeric(12,4), check (price > -1));
create index child_j on child using gin (j);
create function bump() returns trigger as $f$ begin new.name := new.name || '!'; return new; end; $f$ language plpgsql;
create trigger t before insert on parent for each row execute function bump();
create view v as select p.name, count(*) n from parent p left join child c on c.parent_id = p.id group by p.name;
create materialized view mv as select 1 as one;
comment on table parent is 'it''s a "comment" with \ and é';
insert into parent(name, m) values ('tab	and
newline \ back''slash', 'triste é'), (E'\\.', null), ('😀', 'happy');
insert into child(parent_id, data, j, tags, price) values (1, '\x00ff5c', '{"a": "é\"\\"}', '{a,"b,c",null}', 1.5), (null, null, null, '{}', null);
insert into child(parent_id, price) select 2, g from generate_series(1, 5000) g;
create schema "Odd Schema";
create table "Odd Schema"."Weird ""name""" ("Select" int, "é" text);
"#;

#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn dump_pg() {
    let s = scratch(pg(), "t_dump").await;
    ok(&s, PG_SAMPLE).await;
    round_trip(pg(), "t_dump", "t_dump2", &[dump::Kind::Sql, dump::Kind::Dump], None).await;

    // Structure or data alone
    let p = dump::Progress::default();
    let f = temp("pg_parts.sql");
    let mut o = all(dump::Kind::Sql);
    o.parts = dump::Parts::Structure;
    s.dump(&f, o, &p).await.unwrap();
    let t = std::fs::read_to_string(&f).unwrap();
    assert!(t.contains("CREATE TABLE public.parent") && !t.contains("COPY ") && !t.contains("OWNER TO"));
    o.parts = dump::Parts::Data;
    o.owners = true;
    s.dump(&f, o, &p).await.unwrap();
    let t = std::fs::read_to_string(&f).unwrap();
    assert!(!t.contains("CREATE TABLE") && t.contains("COPY public.parent"));

    // Importing over existing objects fails and changes nothing.
    s.dump(&f, all(dump::Kind::Dump), &p).await.unwrap();
    let e = s.restore(&f, &p).await.unwrap_err().to_string();
    assert!(e.contains("already exists") && e.contains("empty database"), "{e}");

    // A script that fails half way leaves nothing behind.
    std::fs::write(&f, "create table halfway(a int);\ninsert into halfway values (1);\nselect nope;\n").unwrap();
    let e = s.restore(&f, &p).await.unwrap_err().to_string();
    assert!(e.starts_with("Line 3: ERROR") && e.contains("nope"), "{e}");
    assert_eq!(rows(&ok(&s, "select to_regclass('halfway') is null").await[0]).text(0, 0), "t");

    // So does an archive that is cut short.
    s.dump(&f, all(dump::Kind::Dump), &p).await.unwrap();
    let whole = std::fs::read(&f).unwrap();
    std::fs::write(&f, &whole[..whole.len() / 2]).unwrap();
    let empty = scratch(pg(), "t_dump3").await;
    empty.restore(&f, &p).await.unwrap_err();
    assert_eq!(rows(&ok(&empty, "select count(*) from pg_class where relname in ('parent', 'child')").await[0]).text(0, 0), "0");

    // A read-only connection exports but refuses to import.
    let mut c = pg();
    c.read_only = true;
    let ro = session(c, "t_dump");
    ro.dump(&f, all(dump::Kind::Sql), &p).await.unwrap();
    assert!(ro.restore(&f, &p).await.unwrap_err().to_string().contains("read-only"));

    // A failed export leaves the old file alone.
    std::fs::write(&f, "old").unwrap();
    session(pg(), "no_such_db").dump(&f, all(dump::Kind::Sql), &p).await.unwrap_err();
    let mut c = pg();
    c.tls = TlsMode::Verify;
    session(c, "t_dump").dump(&f, all(dump::Kind::Sql), &p).await.unwrap_err();
    assert_eq!(std::fs::read(&f).unwrap(), b"old");
    assert!(s.dump(std::path::Path::new("/no/such/dir/x.sql"), all(dump::Kind::Sql), &p).await.unwrap_err().to_string().contains("Cannot write"));
    std::fs::remove_file(&f).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn dump_stops() {
    let s = scratch(pg(), "t_dump_stop").await;
    let f = temp("stop.sql");
    let p = Arc::new(dump::Progress::default());
    let after = |p: Arc<dump::Progress>| {
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(1500)).await;
            p.stop();
        })
    };
    std::fs::write(&f, "create table stopped(a int);\nselect pg_sleep(30);\n").unwrap();
    let t = Instant::now();
    after(p.clone());
    assert!(matches!(s.restore(&f, &p).await, Err(Error::Cancelled)));
    assert!(t.elapsed() < Duration::from_secs(5));
    assert_eq!(rows(&ok(&s, "select to_regclass('stopped') is null").await[0]).text(0, 0), "t");
    // Nothing goes on running on the server.
    let left = "select count(*) from pg_stat_activity where datname = 't_dump_stop' and application_name = 'burrow-dump'";
    assert_eq!(rows(&ok(&s, left).await[0]).text(0, 0), "0");

    // An export waiting for a lock
    ok(&s, "create table busy(a int); begin; lock table busy").await;
    let other = session(pg(), "t_dump_stop");
    let t = Instant::now();
    after(p.clone());
    assert!(matches!(other.dump(&f, all(dump::Kind::Dump), &p).await, Err(Error::Cancelled)));
    assert!(t.elapsed() < Duration::from_secs(5));
    assert_eq!(rows(&ok(&s, left).await[0]).text(0, 0), "0");
    let mut part = f.clone().into_os_string();
    part.push(".part");
    assert!(!std::path::Path::new(&part).exists());
    std::fs::remove_file(&f).unwrap();
}

const MY_SAMPLE: &str = r#"
create table parent (id int auto_increment primary key, name varchar(200) not null default 'x;y', kind enum('a','b é'), b varbinary(20), bl longblob, d datetime(3), bits bit(5), j json) comment 'it''s é';
create table child (id bigint unsigned auto_increment primary key, parent_id int, price decimal(12,4), constraint fk foreign key (parent_id) references parent(id) on delete cascade);
create table `Odd ``name` (`select` int, `é` text);
insert into parent(name, kind, b, bl, d, bits, j) values ('tab	and
newline \\ back''slash', 'b é', x'00ff5c27', x'0001', '2020-01-02 03:04:05.678', b'10101', '{"a": "é"}'), ('😀', null, '', null, null, null, null);
insert into child(parent_id, price) values (1, 1.5), (null, null);
create view v as select p.name, count(*) n from parent p left join child c on c.parent_id = p.id group by p.name;
DELIMITER //
create procedure proc(in a int) begin declare x int; set x = a; select x; end//
create function f(a int) returns int deterministic begin return a + 1; end//
create trigger t before insert on parent for each row begin set new.name = concat(new.name, '!'); end//
create event ev on schedule every 1 day do begin delete from child where id < 0; end//
DELIMITER ;
"#;

async fn dump_mysql_suite(c: ConnConfig) {
    let s = scratch(c.clone(), "t_dump").await;
    ok(&s, "set global log_bin_trust_function_creators = 1").await;
    ok(&s, MY_SAMPLE).await;
    round_trip(c.clone(), "t_dump", "t_dump2", &[dump::Kind::Sql, dump::Kind::Dump], None).await;

    let p = dump::Progress::default();
    let f = temp(&format!("my{}.sql", c.port));
    let mut o = all(dump::Kind::Sql);
    o.parts = dump::Parts::Data;
    s.dump(&f, o, &p).await.unwrap();
    let t = std::fs::read_to_string(&f).unwrap();
    assert!(!t.contains("CREATE") && t.contains("INSERT INTO `parent`"));
    // Importing again replaces the tables.
    s.dump(&f, all(dump::Kind::Sql), &p).await.unwrap();
    ok(&s, "delete from parent").await;
    s.restore(&f, &p).await.unwrap();
    assert_eq!(rows(&ok(&s, "select count(*) from parent").await[0]).text(0, 0), "2");

    std::fs::write(&f, "select 1;\nselect nope;\n").unwrap();
    let e = s.restore(&f, &p).await.unwrap_err().to_string();
    assert!(e.contains("nope") && e.contains("line 2"), "{e}");
    std::fs::write(&f, "PGDMP xxx").unwrap();
    assert!(s.restore(&f, &p).await.unwrap_err().to_string().contains("PostgreSQL dump"));
    // Scripts must not be able to start programs.
    let mark = temp(&format!("mark{}", c.port));
    std::fs::write(&f, format!("select 1;\n\\! touch {}\n", mark.display())).unwrap();
    let _ = s.restore(&f, &p).await;
    assert!(!mark.exists());
    std::fs::remove_file(&f).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn dump_mysql() {
    dump_mysql_suite(my()).await;
    for tls in [TlsMode::Disable, TlsMode::Require] {
        let mut c = my();
        c.tls = tls;
        let f = temp("tls.sql");
        session(c, "t_dump").dump(&f, all(dump::Kind::Sql), &Default::default()).await.unwrap();
        std::fs::remove_file(&f).unwrap();
    }
}
#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn dump_mariadb() {
    dump_mysql_suite(maria()).await;
}

/// Part of `ssh_tunnel`, which owns the known_hosts file.
async fn dump_over_ssh(t: &Arc<Tunnels>) {
    let small = "create table t(a int); insert into t values (1); create table t2(a int); create table t3(a int); create table t4(a int)";
    for (c, sample) in [(pg(), PG_SAMPLE), (my(), small)] {
        let s = scratch(c.clone(), "t_dump_ssh").await;
        ok(&s, sample).await;
        round_trip(ssh_cfg(c, SshAuth::Key, "id_plain"), "t_dump_ssh", "t_dump_ssh2", &[dump::Kind::Dump], Some(("", t.clone()))).await;
    }
}

#[tokio::test]
#[ignore]
async fn tells_mariadb_from_mysql() {
    for (c, want) in [(pg(), false), (my(), false), (maria(), true)] {
        let s = session(c, "");
        assert_eq!(is_mariadb(&s).await.unwrap(), want);
    }
}
