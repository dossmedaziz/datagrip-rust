//! SQLite, with temporary files. Needs no server.

use burrow::{
    config::*,
    db::{
        dump::{self, Parts, Progress},
        lite,
        meta::*,
        *,
    },
    export::{self, Format},
    sql::Dialect,
};
use rusqlite::Connection;
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

const D: Dialect = Dialect::Sqlite;

/// A folder that is removed at the end.
struct Dir(PathBuf);
impl Dir {
    fn new(name: &str) -> Self {
        let d = std::env::temp_dir().join(format!("burrow-test-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        Self(d)
    }
    /// A database made by SQLite itself, not by Burrow.
    fn db(&self, name: &str, sql: &str) -> PathBuf {
        let p = self.0.join(name);
        Connection::open(&p).unwrap().execute_batch(sql).unwrap();
        p
    }
    fn file(&self, name: &str, text: impl AsRef<[u8]>) -> PathBuf {
        let p = self.0.join(name);
        fs::write(&p, text).unwrap();
        p
    }
}
impl Drop for Dir {
    fn drop(&mut self) {
        let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o755));
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn open_as(p: &Path, read_only: bool) -> Arc<Session> {
    let c = ConnConfig { id: "x".into(), dialect: D, file: p.display().to_string(), read_only, ..Default::default() };
    Session::new(Arc::new(c), Secrets::default(), "", false, Default::default())
}
fn open(p: &Path) -> Arc<Session> {
    open_as(p, false)
}
async fn ok(s: &Session, sql: &str) -> Vec<Output> {
    let mut out = vec![];
    for o in s.run(sql, 500).await {
        out.extend(o.result.unwrap_or_else(|e| panic!("{e}\n{}", o.sql)));
    }
    out
}
async fn fails(s: &Session, sql: &str) -> Error {
    s.run(sql, 500).await.pop().unwrap().result.expect_err(sql)
}
async fn rows(s: &Session, sql: &str) -> ResultSet {
    match ok(s, sql).await.pop() {
        Some(Output::Rows(r)) => r,
        r => panic!("expected rows: {r:?}"),
    }
}
/// All cells, with their types.
fn cells(r: &ResultSet) -> Vec<String> {
    let n = r.columns.len();
    (0..r.rows() * n).map(|i| format!("{}:{:?}", r.get(i / n, i % n).unwrap_or("NULL"), r.stored(i / n, i % n))).collect()
}
/// The same through SQLite alone, to check what is really in the file.
fn raw(p: &Path, sql: &str) -> Vec<String> {
    let c = Connection::open(p).unwrap();
    let mut st = c.prepare(sql).unwrap();
    let r = st.query_map([], |r| r.get::<_, Option<String>>(0)).unwrap();
    r.map(|r| r.unwrap().unwrap_or("NULL".into())).collect()
}

#[tokio::test]
async fn opening() {
    let d = Dir::new("opening");
    let bad = async |p: &Path, want: &str| {
        let e = open(p).ping().await.expect_err(want).to_string();
        assert!(e.contains(want), "{e}");
    };
    let missing = d.0.join("mistyped.db");
    bad(&missing, "There is no file").await;
    assert!(!missing.exists(), "a mistyped path must not create a file");
    bad(Path::new(""), "Choose a database file").await;
    bad(&d.0, "is a folder").await;
    bad(&d.file("a.txt", "just some text, long enough to be looked at ".repeat(40)), "is not a SQLite database").await;
    let secret = d.db("secret.db", "create table t(a)");
    fs::set_permissions(&secret, fs::Permissions::from_mode(0)).unwrap();
    bad(&secret, "permission to read").await;

    // Any ending, and an empty file, which is an empty database
    let odd = d.db("no ending é", "create table t(a)");
    assert!(open(&odd).ping().await.unwrap().starts_with("SQLite 3."));
    let empty = d.file("empty.db", "");
    let s = open(&empty);
    assert_eq!(databases(&s).await.unwrap(), ["main"]);
    ok(&s, "create table t(a); insert into t values(1)").await;
    assert_eq!(raw(&empty, "select cast(a as text) from t"), ["1"]);
}

#[tokio::test]
async fn read_only() {
    let d = Dir::new("read_only");
    let p = d.db("a.db", "create table t(a); insert into t values(1)");
    let s = open_as(&p, true);
    assert_eq!(s.warning().await, None);
    for q in ["insert into t values(2)", "update t set a=2", "delete from t", "drop table t", "create table u(a)", "pragma user_version=5", "vacuum"] {
        let e = fails(&s, q).await.to_string();
        assert!(e.contains("read-only"), "{q}: {e}");
    }
    // Not even by asking nicely
    ok(&s, "pragma query_only=off").await;
    assert!(fails(&s, "insert into t values(2)").await.to_string().contains("read-only"));
    assert!(s.apply(&["insert into t values(2)".into()]).await.is_err());
    assert_eq!(rows(&s, "select count(*) from t").await.text(0, 0), "1");

    // No permission to change the file, or only its folder
    fs::set_permissions(&p, fs::Permissions::from_mode(0o444)).unwrap();
    let s = open(&p);
    assert!(s.warning().await.unwrap().contains("permission to change"));
    assert!(s.ping().await.unwrap().contains("permission to change"));
    assert!(fails(&s, "insert into t values(2)").await.to_string().contains("permission to change"));
    fs::set_permissions(&p, fs::Permissions::from_mode(0o644)).unwrap();
    fs::set_permissions(&d.0, fs::Permissions::from_mode(0o555)).unwrap();
    let s = open(&p);
    assert!(s.warning().await.unwrap().contains("second file"));
    assert!(fails(&s, "insert into t values(2)").await.to_string().contains("second file"));
    assert_eq!(rows(&s, "select * from t").await.text(0, 0), "1");
}

#[tokio::test]
async fn running() {
    let d = Dir::new("running");
    let p = d.db("a.db", "create table t(id integer primary key, v)");
    let s = open(&p);
    let n = |o: &Output| if let Output::Affected(n) = o { *n } else { panic!("{o:?}") };
    let out = ok(&s, "insert into t(v) values(1),(2.0),('3'),(x'00ff'),(null); create table u(a); update t set v=v where id<3;;-- end").await;
    assert_eq!(out.iter().map(n).collect::<Vec<_>>(), [5, 0, 2]);
    let r = rows(&s, "select v, typeof(v) t from t").await;
    assert_eq!(cells(&r).into_iter().step_by(2).collect::<Vec<_>>(), ["1:Integer", "2.0:Real", "3:Text", "0x00FF:Blob", "NULL:Null"]);
    assert!(!r.columns[0].numeric && rows(&s, "select 1 a, 'x' b").await.columns[0].numeric);
    assert_eq!(rows(&s, "select * from t where 0").await.columns.len(), 2);

    // Rows from a write, which must run to its end although only a few are shown
    let fill = "with recursive c(x) as (select 1 union all select x+1 from c where x<2000) insert into u select x from c returning a";
    let out = s.run(fill, 10).await.pop().unwrap().result.unwrap();
    assert!(matches!(&out[0], Output::Rows(r) if r.rows() == 10 && r.truncated));
    assert_eq!(rows(&s, "select count(*) from u").await.text(0, 0), "2000");
    let out = s.run("select * from u", 100).await;
    let Output::Rows(r) = &out[0].result.as_ref().unwrap()[0] else { panic!() };
    assert!(r.rows() == 100 && r.truncated);

    // Errors point to their place in the statement
    let Error::Db(e) = fails(&s, "select id,\n  nope from t").await else { panic!() };
    assert!(e.message.contains("no such column: nope") && e.position == Some(13) && e.code.is_empty(), "{e:?}");
    let Error::Db(e) = fails(&s, "insert into t(id) values(1)").await else { panic!() };
    assert!(e.message.contains("UNIQUE constraint failed: t.id") && e.code == "1555", "{e:?}");
    assert!(fails(&s, "select :name").await.to_string().contains(":name"));
    // Stops at the first error
    assert_eq!(s.run("select 1; selec 2; select 3", 5).await.len(), 2);

    // A huge value is not shown
    let r = rows(&s, "select zeroblob(20000000), zeroblob(3)").await;
    assert_eq!((r.stored(0, 0), r.text(0, 1)), (Stored::Cut, "0x000000"));
    // The functions people expect
    assert_eq!(rows(&s, "select sqrt(16), '{\"a\":5}'->>'a', strftime('%Y','2024-05-06')").await.text(0, 0), "4.0");
}

#[tokio::test]
async fn transactions_and_cancel() {
    let d = Dir::new("txn");
    let p = d.db("a.db", "create table t(a primary key on conflict rollback)");
    let s = open(&p);
    ok(&s, "begin; insert into t values(1)").await;
    assert_eq!(s.txn(), Txn::Open);
    // Another tab sees neither the row, nor can it write meanwhile.
    let other = open(&p);
    assert_eq!(rows(&other, "select count(*) from t").await.text(0, 0), "0");
    let t0 = Instant::now();
    let e = fails(&other, "insert into t values(9)").await.to_string();
    assert!(e.contains("is locked") && t0.elapsed() > Duration::from_secs(4), "{e}");
    // Edits join the open transaction
    s.apply(&["insert into t values(2)".into()]).await.unwrap();
    assert_eq!(s.txn(), Txn::Open);
    // An error that ends the transaction is reported as such
    let e = fails(&s, "insert into t values(1)").await;
    assert!(matches!(&e, Error::Db(e) if e.hint.contains("rolled back")), "{e:?}");
    assert_eq!(s.txn(), Txn::Idle);
    assert_eq!(rows(&s, "select count(*) from t").await.text(0, 0), "0");

    let long = "with recursive c(x) as (select 1 union all select x+1 from c) select count(*) from c";
    for q in [long.to_string(), format!("insert into t {}", long.replace("count(*)", "x"))] {
        let t0 = Instant::now();
        let (r, ()) = tokio::join!(s.run(&q, 5), async {
            tokio::time::sleep(Duration::from_millis(300)).await;
            s.cancel().await;
        });
        assert!(matches!(r[0].result, Err(Error::Cancelled)), "{:?}", r[0].result);
        assert!(t0.elapsed() < Duration::from_secs(3));
        assert_eq!(rows(&s, "select count(*) from t").await.text(0, 0), "0");
    }
    // Dropping a running query stops it too.
    drop(tokio::time::timeout(Duration::from_millis(200), s.run(long, 5)).await);
    drop((s, other));
    let t0 = Instant::now();
    lite::wait_closed(Duration::from_secs(20));
    assert!(t0.elapsed() < Duration::from_secs(15));
}

/// Writing to a file that was deleted or replaced would silently lose everything.
#[tokio::test]
async fn replaced_file() {
    let d = Dir::new("replaced");
    let p = d.db("a.db", "create table t(a); insert into t values('old')");
    let new = d.db("b.db", "create table t(a); insert into t values('new')");
    let s = open(&p);
    assert_eq!(rows(&s, "select a from t").await.text(0, 0), "old");
    fs::rename(&new, &p).unwrap();
    assert_eq!(rows(&s, "select a from t").await.text(0, 0), "new");
    ok(&s, "begin; insert into t values('lost')").await;
    fs::remove_file(&p).unwrap();
    assert!(fails(&s, "commit").await.to_string().contains("replaced or removed"));
    assert!(fails(&s, "select 1").await.to_string().contains("There is no file"));
    assert!(!p.exists());
}

const SAMPLE: &str = r#"
create table authors(id integer primary key autoincrement, name text not null unique collate nocase, born int default 1900) strict;
create table books(isbn text primary key, title varchar(80) not null, author integer references authors on delete cascade, price decimal(6,2) check(price>0),
  gross real generated always as (price*1.2) stored, cover blob) without rowid;
create table tags(book text, tag text, weight, primary key(book, tag), foreign key(book) references books(isbn));
create table log(at datetime default current_timestamp, what);
create table "odd ""name"""("select" int, rowid text);
create index books_author on books(author, title desc);
create unique index one_log on log(what) where what is not null;
create index expr on books(lower(title));
create view cheap as select title, price from books where price < 10;
create trigger no_empty before insert on books when new.title = '' begin select raise(abort, 'title is empty'); end;
create virtual table notes using fts5(body);
insert into authors(id,name) values(5,'Ann'),(9,'Bob');
insert into books(isbn,title,author,price,cover) values('1','One',5,8.5,x'00ff10'),('2','It''s; two',9,20,null);
insert into tags values('1','red',1),('1','blue',2.0),('2',null,'x'),('2',null,x'01');
insert into log(what) values('a'),(null),(null);
insert into "odd ""name"""values(1,'x'),(1,'x');
insert into notes values('hello world'),('second note');
pragma user_version=7;
"#;

#[tokio::test]
async fn catalog() {
    let d = Dir::new("catalog");
    let s = open(&d.db("a.db", SAMPLE));
    let all = schemas(&s, "main").await.unwrap();
    assert_eq!((all.len(), all[0].name.as_str(), all[0].system), (1, "main", false));
    let named = |k: Kind| all[0].objects.iter().filter(|o| o.kind == k).map(|o| o.name.as_str()).collect::<Vec<_>>();
    assert_eq!(named(Kind::Table), ["authors", "books", "log", "notes", "odd \"name\"", "tags"]);
    assert_eq!((named(Kind::View), named(Kind::Trigger)), (vec!["cheap"], vec!["no_empty"]));
    assert_eq!(all[0].objects.iter().find(|o| o.kind == Kind::Trigger).unwrap().info, "books");

    let t = async |n: &str| table(&s, "main", n).await.unwrap();
    let a = t("authors").await;
    assert_eq!((a.key.as_slice(), a.rowid.as_deref()), (&["id".to_string()][..], None));
    assert_eq!(a.columns.iter().map(|c| (c.type_name.as_str(), c.nullable, c.default.as_str())).collect::<Vec<_>>(), [("INTEGER", false, ""), ("TEXT", false, ""), ("INT", true, "1900")]);
    assert_eq!(a.indexes.iter().map(|i| (i.unique, i.primary, i.definition.as_str())).collect::<Vec<_>>(), [(true, false, "UNIQUE (name)")]);

    let b = t("books").await;
    assert_eq!(b.key, ["isbn"]);
    assert_eq!(b.columns.iter().filter(|c| c.generated).map(|c| c.name.as_str()).collect::<Vec<_>>(), ["gross"]);
    assert!(!b.columns[0].nullable);
    // `references authors` means its primary key
    let f = &b.foreign_keys[0];
    assert_eq!((f.columns.as_slice(), f.ref_schema.as_str(), f.ref_table.as_str(), f.ref_columns.as_slice()), (&["author".to_string()][..], "main", "authors", &["id".to_string()][..]));
    assert!(b.indexes.iter().any(|i| i.name == "books_author" && i.columns == ["author", "title"] && i.definition.contains("desc")));
    assert!(b.indexes.iter().any(|i| i.name == "expr" && i.columns.is_empty()));

    let g = t("tags").await;
    assert_eq!(g.key, ["book", "tag"]);
    assert!(g.columns[0].nullable, "SQLite allows NULL in such a key");
    let l = t("log").await;
    assert_eq!((l.key.as_slice(), l.rowid.as_deref()), (&["rowid".to_string()][..], Some("rowid")));
    assert_eq!(t("odd \"name\"").await.rowid.as_deref(), Some("_rowid_"));
    for view_only in ["cheap", "notes"] {
        let v = t(view_only).await;
        assert!(v.key.is_empty() && !v.columns.is_empty(), "{view_only}");
    }

    let def = async |n: &str| ddl(&s, "main", all[0].objects.iter().find(|o| o.name == n).unwrap()).await.unwrap();
    let books = def("books").await.to_lowercase();
    for part in ["create table books(", "generated always", "create index books_author", "create trigger no_empty"] {
        assert!(books.contains(part), "{books}");
    }
    assert!(!books.contains("sqlite_autoindex"));
    assert!(def("no_empty").await.to_lowercase().starts_with("create trigger") && def("cheap").await.to_lowercase().starts_with("create view"));
}

/// What the table tab does: read rows, change cells, save.
async fn edit(s: &Session, name: &str, changes: &[Change]) -> Result<()> {
    let info = table(s, "main", name).await.unwrap();
    let t = burrow::sql::qualified("main", name, D);
    let what = info.rowid.as_ref().map_or("*".into(), |r| format!("{r} AS {r}, *"));
    let rs = rows(s, &format!("select {what} from {t}")).await;
    let stmts: Result<Vec<String>> = changes.iter().map(|c| change_sql(&t, &rs.columns, &rs, &info.key, c, D)).collect();
    s.apply(&stmts?).await
}
fn set(row: usize, set: &[(&str, Option<&str>)]) -> Change {
    Change::Update { row, set: set.iter().map(|(n, v)| (n.to_string(), v.map(String::from))).collect() }
}
fn insert(set: &[(&str, Option<&str>)]) -> Change {
    Change::Insert(set.iter().map(|(n, v)| (n.to_string(), v.map(String::from))).collect())
}

#[tokio::test]
async fn editing() {
    let d = Dir::new("editing");
    let p = d.db("a.db", SAMPLE);
    let s = open(&p);
    // Each value keeps its own type in a column without one.
    edit(&s, "tags", &[set(0, &[("weight", Some("5"))]), set(1, &[("weight", Some("3"))])]).await.unwrap();
    assert_eq!(raw(&p, "select typeof(weight)||quote(weight) from tags order by rowid"), ["integer5", "real3.0", "text'x'", "blobX'01'"]);
    // Two rows with the same NULL key cannot be told apart, so nothing may happen to either.
    let e = edit(&s, "tags", &[set(0, &[("weight", Some("6"))]), set(2, &[("weight", Some("y"))])]).await.unwrap_err().to_string();
    assert!(e.contains("matched 2 rows"), "{e}");
    assert_eq!(raw(&p, "select quote(weight) from tags order by rowid"), ["5", "3.0", "'x'", "X'01'"]);
    // Without rowid, composite keys, blobs, NULL
    edit(&s, "books", &[set(0, &[("cover", Some("0xABCD")), ("price", Some("9")), ("isbn", Some("1a"))]), insert(&[("isbn", Some("007")), ("title", Some("Bond"))]), Change::Delete { row: 1 }]).await.unwrap_err(); // tags refer to these books
    ok(&s, "pragma foreign_keys=off").await;
    edit(&s, "books", &[set(0, &[("cover", Some("0xABCD")), ("price", Some("9")), ("isbn", Some("1a"))]), insert(&[("isbn", Some("007")), ("title", Some("Bond"))]), Change::Delete { row: 1 }]).await.unwrap();
    assert_eq!(raw(&p, "select isbn||quote(cover)||typeof(price) from books order by isbn"), ["007NULLnull", "1aX'ABCD'integer"]);
    assert!(edit(&s, "books", &[set(0, &[("cover", None)]), insert(&[("isbn", Some("3")), ("title", Some(""))])]).await.unwrap_err().to_string().contains("title is empty"));
    // No key at all: by row number, also when a column has taken that name
    edit(&s, "log", &[set(1, &[("what", Some("b"))]), Change::Delete { row: 2 }, Change::Insert(vec![])]).await.unwrap();
    assert_eq!(raw(&p, "select quote(what) from log"), ["'a'", "'b'", "NULL"]);
    edit(&s, "odd \"name\"", &[set(1, &[("select", Some("2"))])]).await.unwrap();
    assert_eq!(raw(&p, "select \"select\"||rowid from \"odd \"\"name\"\"\""), ["1x", "2x"]);
    // Every odd text survives
    for v in ["it's", "a\nb", "a\0b", "é😀", "", "\\", "NULL", "0x12"] {
        edit(&s, "log", &[set(0, &[("what", Some(v))])]).await.unwrap();
        let r = rows(&s, "select what from log where rowid=1").await;
        assert_eq!((r.text(0, 0), r.stored(0, 0)), (v, Stored::Text));
    }
}

#[tokio::test]
async fn editable_results() {
    let d = Dir::new("results");
    let s = open(&d.db("a.db", SAMPLE));
    let find = async |q: &str| {
        let r = rows(&s, q).await;
        source(&s, q, &r.columns).await
    };
    let src = find("select title t, isbn, price*2, gross, title from books where price>1").await.unwrap();
    assert_eq!((src.table.as_str(), src.key.as_slice()), ("\"main\".\"books\"", &["isbn".to_string()][..]));
    assert_eq!(src.locked, [false, false, true, true, true]);
    assert_eq!(src.columns[0].name, "title");
    let src = find("select rowid, what from [log]").await.unwrap();
    assert_eq!((src.key, src.locked), (vec!["rowid".to_string()], vec![true, false]));
    for (q, why) in [
        ("select what from log", "add the key column rowid"),
        ("select title from books", "add the key column isbn"),
        ("select * from cheap", "view"),
        ("select * from notes", "no primary key"),
        ("select count(*) from books", "no column"),
        ("select * from books, log", "only a simple query"),
        ("select rowid, * from \"odd \"\"name\"\"\"", "no primary key"),
    ] {
        let e = find(q).await.expect_err(q);
        assert!(e.contains(why), "{q}: {e}");
    }
    ok(&s, "create temp table tt(id integer primary key); insert into tt values(1)").await;
    assert!(find("select * from tt").await.unwrap_err().contains("only tables in the database file"));
}

#[tokio::test]
async fn row_export() {
    let d = Dir::new("rows");
    let s = open(&d.db("a.db", "create table t(a, b text); insert into t values(1,'x'),(2.5,'7'),('3',null),(x'AB','it''s'),(9e999,'')"));
    let save = async |f: Format, name: &str| {
        let p = d.0.join(name);
        assert_eq!(export::to_file(&s, "select * from t", &p, f, "t".into()).await.unwrap(), 5);
        fs::read_to_string(p).unwrap()
    };
    let csv = save(Format::Csv, "a.csv").await;
    assert!(csv.replace("\r\n", "\n").starts_with("a,b\n1,x\n2.5,7\n3,\n0xAB,it's\n"), "{csv}");
    let json: Vec<serde_json::Value> = serde_json::from_str(&save(Format::Json, "a.json").await).unwrap();
    assert!(json[0]["a"].is_number() && json[1]["a"] == 2.5 && json[1]["b"] == "7" && json[2]["a"] == "3" && json[2]["b"].is_null());
    let sql = save(Format::Sql, "a.sql").await;
    let back = d.db("b.db", &format!("create table t(a, b text);{sql}"));
    assert_eq!(raw(&back, "select quote(a)||coalesce(quote(b),'') from t"), raw(&d.0.join("a.db"), "select quote(a)||coalesce(quote(b),'') from t"));
    // More than one batch, and never onto the database itself
    let many = "with recursive c(x) as (select 1 union all select x+1 from c where x<12345) select x from c";
    assert_eq!(export::to_file(&s, many, &d.0.join("m.csv"), Format::Csv, "t".into()).await.unwrap(), 12345);
    assert!(export::to_file(&s, "select 1", &d.0.join("a.db"), Format::Csv, "t".into()).await.unwrap_err().to_string().contains("itself"));
    assert!(export::to_file(&s, "delete from t", &d.0.join("x.csv"), Format::Csv, "t".into()).await.is_err());
    assert_eq!(rows(&s, "select count(*) from t").await.text(0, 0), "5");
}

fn all(parts: Parts) -> dump::Options {
    dump::Options { kind: dump::Kind::Sql, parts, owners: false }
}

/// Everything in a database, to compare two.
fn contents(p: &Path) -> Vec<String> {
    let mut out = raw(p, "select type||name||coalesce(sql,'') from sqlite_master order by 1");
    for t in raw(p, "select name from pragma_table_list where schema='main' and type<>'view' order by name") {
        let cols = raw(p, &format!("select group_concat('quote(\"'||replace(name,'\"','\"\"')||'\")', '||') from pragma_table_info('{t}')"));
        // Where a table begins in the file may differ.
        if t != "sqlite_schema" {
            let mut r = raw(p, &format!("select {} from \"{}\"", cols[0], t.replace('"', "\"\"")));
            r.sort();
            out.extend(r);
        }
    }
    out.extend(raw(p, "select cast(user_version as text) from pragma_user_version"));
    out
}

#[tokio::test]
async fn whole_database() {
    let d = Dir::new("whole");
    let p = d.db("a.db", SAMPLE);
    {
        let c = Connection::open(&p).unwrap();
        c.execute_batch("delete from authors where id=9; insert into log(what) values(cast(x'ff41' as text)), ('a'||char(0)||'b'), (1e300), (-0.1)").ok();
        c.execute_batch("create table big(a, b); with recursive c(x) as (select 1 union all select x+1 from c where x<20000) insert into big select x, 'row '||x||char(10)||';' from c").unwrap();
    }
    let s = open(&p);
    let sql = d.0.join("out.sql");
    let prog = Progress::default();
    let n = s.dump(&sql, all(Parts::All), &prog).await.unwrap();
    assert_eq!(n, fs::metadata(&sql).unwrap().len());
    assert!(!d.0.join("out.sql.part").exists() && s.txn() == Txn::Idle);

    // Through Burrow, and through SQLite as its own program would
    let b = d.file("b.db", "");
    open(&b).restore(&sql, &Progress::default()).await.unwrap();
    assert_eq!(contents(&b), contents(&p));
    let c = d.0.join("c.db");
    let conn = Connection::open(&c).unwrap();
    conn.set_db_config(rusqlite::config::DbConfig::SQLITE_DBCONFIG_DEFENSIVE, false).unwrap();
    conn.execute_batch(&fs::read_to_string(&sql).unwrap()).unwrap();
    drop(conn);
    assert_eq!(contents(&c), contents(&p));
    for f in [&b, &c] {
        assert_eq!(raw(f, "pragma integrity_check"), ["ok"]);
        assert_eq!(raw(f, "select body from notes where notes match 'hello'"), ["hello world"]);
    }

    // The structure first, then the rows
    let (st, da, two) = (d.0.join("s.sql"), d.0.join("d.sql"), d.file("two.db", ""));
    s.dump(&st, all(Parts::Structure), &prog).await.unwrap();
    s.dump(&da, all(Parts::Data), &prog).await.unwrap();
    let t = open(&two);
    t.restore(&st, &Progress::default()).await.unwrap();
    assert_eq!(rows(&t, "select count(*) from books").await.text(0, 0), "0");
    t.restore(&da, &Progress::default()).await.unwrap();
    for q in ["select count(*)||max(a) from big", "select group_concat(isbn||quote(cover)||gross) from books", "select seq from sqlite_sequence"] {
        assert_eq!(rows(&t, q).await.text(0, 0), rows(&s, q).await.text(0, 0));
    }

    // Never over the database itself, also not by another name
    let link = d.0.join("link.sql");
    std::os::unix::fs::symlink(&p, &link).unwrap();
    for f in [&p, &link] {
        assert!(s.dump(f, all(Parts::All), &prog).await.unwrap_err().to_string().contains("itself"));
        assert!(s.restore(f, &prog).await.unwrap_err().to_string().contains("itself"));
    }
    assert_eq!(raw(&p, "pragma integrity_check"), ["ok"]);
}

#[tokio::test]
async fn importing() {
    let d = Dir::new("importing");
    let p = d.db("a.db", "create table t(a integer primary key, b); insert into t values(1,'kept')");
    let s = open(&p);
    let run = async |text: &[u8]| s.restore(&d.file("i.sql", text), &Progress::default()).await.map_err(|e| e.to_string());
    let same = async || assert_eq!(rows(&s, "select group_concat(a||b) from t").await.text(0, 0), "1kept");

    for (text, want) in [
        ("insert into t values(2,'x');\n\n/* a\nb */ insert into nope\nvalues(1);", "Line 4: no such table: nope"),
        ("begin;\ninsert into t values(2,'x');\n", "incomplete"),
        ("begin;\ninsert into t values(2,'x');\nrollback;", "takes back"),
        ("insert into t values(2,'x');\ninsert into t values(1,'y')", "Line 2: UNIQUE"),
        ("insert into t values(2,'x');\nselect 'open", "Line 2"),
        ("insert into t values(2,'x');\nselect ?", "Line 2"),
        ("create table c(a references t); insert into c values(99);", "FOREIGN KEY"),
    ] {
        let e = run(text.as_bytes()).await.expect_err(text);
        assert!(e.contains(want), "{text}: {e}");
        same().await;
    }
    assert!(run(b"insert into t values(2,'\xff');").await.unwrap_err().contains("UTF-8"));
    assert!(run(b"PGDMP\x01\x0e").await.unwrap_err().contains("PostgreSQL dump"));
    assert!(run(&fs::read(&p).unwrap()).await.unwrap_err().contains("SQLite database, not a script"));
    same().await;

    // A byte order mark, comments, a trigger, tables filled before those they refer to
    run("\u{feff}-- by hand\nPRAGMA foreign_keys=ON;\nBEGIN;\ncreate table c(a references t);\ninsert into c values(2);\n\
         create trigger g after insert on t begin update t set b=new.b||';' where a=new.a; end;\ninsert into t values(2,'x');\nCOMMIT;\nselect 1 -- done"
        .as_bytes())
    .await
    .unwrap();
    assert_eq!(rows(&s, "select group_concat(a||b) from t").await.text(0, 0), "1kept,2x;");
    // Nothing to do is not an error
    run(b"-- only a comment\n").await.unwrap();
    assert!(run(b"").await.unwrap_err().contains("empty"));
    assert!(open_as(&p, true).restore(&d.file("i.sql", "delete from t"), &Progress::default()).await.unwrap_err().to_string().contains("read-only"));

    // Stopping in the middle changes nothing
    let big = format!("insert into t values{};\n", (10..2000).map(|i| format!("({i},'x')")).collect::<Vec<_>>().join(","));
    let long = d.file("long.sql", format!("delete from t;{big}insert into t with recursive c(x) as (select 5000 union all select x+1 from c) select x, x from c;"));
    let prog = Arc::new(Progress::default());
    let (r, ()) = tokio::join!(s.restore(&long, &prog), async {
        tokio::time::sleep(Duration::from_millis(400)).await;
        prog.stop();
    });
    assert!(matches!(r, Err(Error::Cancelled)), "{r:?}");
    assert_eq!(rows(&s, "select count(*) from t").await.text(0, 0), "2");
}

/// Other programs may use the file at the same time, and nothing is left next to it afterwards.
#[tokio::test]
async fn wal() {
    let d = Dir::new("wal");
    let p = d.db("a.db", "pragma journal_mode=wal; create table t(a); insert into t values(1)");
    let writer = Connection::open(&p).unwrap();
    writer.execute_batch("begin; insert into t values(2)").unwrap();
    let s = open(&p);
    assert_eq!(rows(&s, "select count(*) from t").await.text(0, 0), "1");
    writer.execute_batch("commit").unwrap();
    assert_eq!(rows(&s, "select count(*) from t").await.text(0, 0), "2");
    drop((writer, s));
    for _ in 0..100 {
        if !d.0.join("a.db-wal").exists() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("a.db-wal was left behind");
}

/// Connections saved by 0.1.0 know nothing of SQLite.
#[test]
fn old_connections_load() {
    let old = r#"[{"id":"a","name":"n","dialect":"Postgres","host":"h","port":5433,"user":"u","database":"d","read_only":true},{"id":"b","dialect":"MySql"}]"#;
    let c: Vec<ConnConfig> = serde_json::from_str(old).unwrap();
    assert!(c[0].port == 5433 && c[0].read_only && c[0].file.is_empty() && c[1].dialect == Dialect::MySql);
    let c = ConnConfig { dialect: D, file: "/a/shop.db".into(), ..Default::default() };
    let again: ConnConfig = serde_json::from_str(&serde_json::to_string(&c).unwrap()).unwrap();
    assert_eq!((again.file.as_str(), again.title().as_str(), again.default_db()), ("/a/shop.db", "shop.db", "main"));
}
