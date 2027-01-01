//! Reading the catalog: databases, schemas, tables, columns, keys and DDL.

use super::{Column, Error, Origin, Result, ResultSet, Session, Stored, lite};
use crate::export;
use crate::sql::{self, Dialect, quote_ident, quote_str};

#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum Kind {
    Table,
    View,
    MatView,
    Foreign,
    Sequence,
    Routine,
    /// SQLite only. The others show triggers in the definition of their table.
    Trigger,
}

#[derive(Clone, Debug)]
pub struct Object {
    pub name: String,
    pub kind: Kind,
    /// Planner estimate; negative when unknown.
    pub rows: i64,
    pub bytes: i64,
    /// Routines: argument list. Triggers: their table. Tables: comment.
    pub info: String,
    /// PostgreSQL routines only.
    pub oid: String,
}

#[derive(Clone, Debug)]
pub struct Schema {
    pub name: String,
    pub system: bool,
    pub objects: Vec<Object>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ColumnInfo {
    pub name: String,
    pub type_name: String,
    pub nullable: bool,
    pub default: String,
    /// Computed by the server, so never written.
    pub generated: bool,
    pub comment: String,
}

#[derive(Clone, Debug)]
pub struct Index {
    pub name: String,
    pub unique: bool,
    pub primary: bool,
    pub columns: Vec<String>,
    pub definition: String,
}

#[derive(Clone, Debug)]
pub struct ForeignKey {
    pub name: String,
    pub columns: Vec<String>,
    pub ref_schema: String,
    pub ref_table: String,
    pub ref_columns: Vec<String>,
}

#[derive(Clone, Debug, Default)]
pub struct TableInfo {
    pub columns: Vec<ColumnInfo>,
    pub indexes: Vec<Index>,
    pub foreign_keys: Vec<ForeignKey>,
    /// Columns that identify one row: the primary key or a unique index without NULLs.
    pub key: Vec<String>,
    /// SQLite: the name under which every row's hidden number can be read, when that is the key.
    pub rowid: Option<String>,
}

fn list(s: &str) -> Vec<String> {
    s.split('\u{1f}').filter(|s| !s.is_empty()).map(String::from).collect()
}

/// MariaDB speaks MySQL's protocol; only its version tells them apart.
pub async fn is_mariadb(s: &Session) -> Result<bool> {
    Ok(s.dialect() == Dialect::MySql && s.query("select version()").await?.text(0, 0).to_lowercase().contains("mariadb"))
}

pub async fn databases(s: &Session) -> Result<Vec<String>> {
    let r = s
        .query(match s.dialect() {
            Dialect::Postgres => {
                "select datname from pg_database where datallowconn and not datistemplate \
                 and has_database_privilege(datname, 'CONNECT') order by datname"
            }
            Dialect::MySql => {
                "select schema_name from information_schema.schemata order by \
                 schema_name in ('information_schema','mysql','performance_schema','sys'), schema_name"
            }
            Dialect::Sqlite => "select 'main' from (select count(*) from sqlite_master)",
        })
        .await?;
    Ok((0..r.rows()).map(|i| r.text(i, 0).to_string()).collect())
}

/// Schemas with their objects. For MySQL and SQLite this is the database itself as a single schema.
pub async fn schemas(s: &Session, database: &str) -> Result<Vec<Schema>> {
    let (names, objs, routines) = match s.dialect() {
        Dialect::Postgres => (
            s.query(
                "select nspname, nspname in ('pg_catalog','information_schema') from pg_namespace \
                 where nspname !~ '^pg_(toast|temp)' order by 2, nspname <> 'public', 1",
            )
            .await?,
            s.query(
                "select n.nspname, c.relname, c.relkind::text, c.reltuples::bigint, \
                   case when c.relkind in ('r','m') then pg_table_size(c.oid) else 0 end, \
                   coalesce(obj_description(c.oid, 'pg_class'), ''), '' \
                 from pg_class c join pg_namespace n on n.oid = c.relnamespace \
                 where c.relkind in ('r','p','v','m','f','S') and n.nspname !~ '^pg_(toast|temp)' \
                 order by 1, 2",
            )
            .await?,
            s.query(
                "select n.nspname, p.proname, 'F', -1, 0, pg_get_function_identity_arguments(p.oid), p.oid \
                 from pg_proc p join pg_namespace n on n.oid = p.pronamespace \
                 where n.nspname not in ('pg_catalog','information_schema') and p.prokind in ('f','p') \
                   and not exists (select 1 from pg_depend d where d.classid = 'pg_proc'::regclass \
                                   and d.objid = p.oid and d.deptype = 'e') \
                 order by 1, 2",
            )
            .await?,
        ),
        Dialect::MySql => {
            let db = quote_str(database, Dialect::MySql);
            (
                s.query(&format!("select {db}, 0")).await?,
                s.query(&format!(
                    "select table_schema, table_name, table_type, coalesce(table_rows, -1), \
                       coalesce(data_length + index_length, 0), \
                       case when table_type = 'VIEW' then '' else coalesce(table_comment, '') end, '' \
                     from information_schema.tables where table_schema = {db} order by table_name"
                ))
                .await?,
                s.query(&format!(
                    "select routine_schema, routine_name, 'F', -1, 0, routine_type, '' \
                     from information_schema.routines where routine_schema = {db} order by routine_name"
                ))
                .await?,
            )
        }
        // Shadow tables hold the insides of virtual tables, such as full-text indexes.
        Dialect::Sqlite => (
            s.query("select 'main', 0").await?,
            s.query(
                "select 'main', name, case type when 'view' then 'v' else 'r' end, -1, 0, '', '' from pragma_table_list \
                 where schema = 'main' and type <> 'shadow' and name not like 'sqlite\\_%' escape '\\' order by name collate nocase",
            )
            .await?,
            s.query("select 'main', name, 'T', -1, 0, tbl_name, '' from sqlite_master where type = 'trigger' order by name collate nocase").await?,
        ),
    };
    let mut out: Vec<Schema> = (0..names.rows())
        .map(|i| Schema { name: names.text(i, 0).into(), system: names.text(i, 1) == "t", objects: vec![] })
        .collect();
    let mut add = |r: &ResultSet| {
        for i in 0..r.rows() {
            let Some(sch) = out.iter_mut().find(|x| x.name.eq_ignore_ascii_case(r.text(i, 0))) else { continue };
            sch.objects.push(Object {
                name: r.text(i, 1).into(),
                kind: match r.text(i, 2) {
                    "v" | "VIEW" | "SYSTEM VIEW" => Kind::View,
                    "m" => Kind::MatView,
                    "f" => Kind::Foreign,
                    "S" | "SEQUENCE" => Kind::Sequence,
                    "F" => Kind::Routine,
                    "T" => Kind::Trigger,
                    _ => Kind::Table,
                },
                rows: r.text(i, 3).parse().unwrap_or(-1),
                bytes: r.text(i, 4).parse().unwrap_or(0),
                info: r.text(i, 5).into(),
                oid: r.text(i, 6).into(),
            });
        }
    };
    add(&objs);
    add(&routines);
    Ok(out)
}

pub async fn table(s: &Session, schema: &str, name: &str) -> Result<TableInfo> {
    let d = s.dialect();
    let mut kind = ResultSet::default();
    let mut t = TableInfo::default();
    let (cols, idx, fks) = match d {
        Dialect::Postgres => {
            let oid = quote_str(&sql::qualified(schema, name, d), d) + "::regclass";
            (
                s.query(&format!(
                    "select a.attname, format_type(a.atttypid, a.atttypmod), not a.attnotnull, \
                       coalesce(pg_get_expr(ad.adbin, ad.adrelid), case when a.attidentity <> '' then 'identity' else '' end), \
                       a.attgenerated <> '' or a.attidentity = 'a', coalesce(col_description(a.attrelid, a.attnum), '') \
                     from pg_attribute a left join pg_attrdef ad on ad.adrelid = a.attrelid and ad.adnum = a.attnum \
                     where a.attrelid = {oid} and a.attnum > 0 and not a.attisdropped order by a.attnum"
                ))
                .await?,
                // Partial and expression indexes cannot identify rows, so they get no columns.
                s.query(&format!(
                    "select c.relname, i.indisunique, i.indisprimary, \
                       case when i.indpred is null and i.indexprs is null and i.indisvalid then \
                         (select string_agg(a.attname, E'\\x1f' order by k.ord) \
                          from unnest(i.indkey::int2[]) with ordinality k(num, ord) \
                          join pg_attribute a on a.attrelid = i.indrelid and a.attnum = k.num where k.ord <= i.indnkeyatts) end, \
                       pg_get_indexdef(i.indexrelid) \
                     from pg_index i join pg_class c on c.oid = i.indexrelid where i.indrelid = {oid} \
                     order by i.indisprimary desc, c.relname"
                ))
                .await?,
                s.query(&format!(
                    "select c.conname, \
                       (select string_agg(a.attname, E'\\x1f' order by k.ord) from unnest(c.conkey) with ordinality k(num, ord) \
                        join pg_attribute a on a.attrelid = c.conrelid and a.attnum = k.num), \
                       n.nspname, r.relname, \
                       (select string_agg(a.attname, E'\\x1f' order by k.ord) from unnest(c.confkey) with ordinality k(num, ord) \
                        join pg_attribute a on a.attrelid = c.confrelid and a.attnum = k.num) \
                     from pg_constraint c join pg_class r on r.oid = c.confrelid join pg_namespace n on n.oid = r.relnamespace \
                     where c.contype = 'f' and c.conrelid = {oid} order by 1"
                ))
                .await?,
            )
        }
        Dialect::MySql => {
            let w = format!("table_schema = {} and table_name = {}", quote_str(schema, d), quote_str(name, d));
            (
                s.query(&format!(
                    "select column_name, column_type, is_nullable = 'YES', \
                       coalesce(if(extra like '%auto_increment%', 'auto_increment', column_default), ''), \
                       extra like '%VIRTUAL GENERATED%' or extra like '%STORED GENERATED%' or extra like '%PERSISTENT%', column_comment \
                     from information_schema.columns where {w} order by ordinal_position"
                ))
                .await?,
                s.query(&format!(
                    "select index_name, max(non_unique) = 0, index_name = 'PRIMARY', \
                       if(sum(column_name is null or sub_part is not null) > 0, null, \
                          group_concat(column_name order by seq_in_index separator '\u{1f}')), \
                       concat(if(max(non_unique) = 0, 'UNIQUE ', ''), max(index_type), ' (', \
                          group_concat(coalesce(column_name, '<expression>') order by seq_in_index separator ', '), ')') \
                     from information_schema.statistics where {w} group by index_name order by index_name <> 'PRIMARY', index_name"
                ))
                .await?,
                s.query(&format!(
                    "select constraint_name, group_concat(column_name order by ordinal_position separator '\u{1f}'), \
                       referenced_table_schema, referenced_table_name, \
                       group_concat(referenced_column_name order by ordinal_position separator '\u{1f}') \
                     from information_schema.key_column_usage where {w} and referenced_table_name is not null \
                     group by constraint_name, referenced_table_schema, referenced_table_name order by 1"
                ))
                .await?,
            )
        }
        Dialect::Sqlite => {
            let (n, m) = (quote_str(name, d), quote_str(schema, d));
            // Is it a table whose rows have a number, and is that number a column with a name?
            kind = s
                .query(&format!(
                    "select l.type = 'table' and not l.wr, \
                       l.type = 'table' and not l.wr and not exists (select 1 from pragma_index_list({n}, {m}) where origin = 'pk') \
                     from pragma_table_list({n}) l where l.schema = {m}"
                ))
                .await?;
            // Otherwise SQLite lets a primary key be NULL.
            let firm = if kind.rows() > 0 && (kind.text(0, 1) == "1" || kind.text(0, 0) == "0") { "pk > 0" } else { "0" };
            (
                // hidden: 1 is internal to a virtual table, 2 and 3 are computed.
                s.query(&format!(
                    "select name, type, not \"notnull\" and not ({firm}), coalesce(dflt_value, ''), hidden in (2, 3), '', pk \
                     from pragma_table_xinfo({n}, {m}) where hidden <> 1 order by cid"
                ))
                .await?,
                s.query(&format!(
                    "select i.name, i.\"unique\", i.origin = 'pk', \
                       case when not i.partial and min(x.cid) >= 0 then group_concat(x.name, char(31) order by x.seqno) end, \
                       coalesce((select sql from sqlite_master where type = 'index' and name = i.name), \
                         'UNIQUE (' || group_concat(x.name, ', ' order by x.seqno) || ')') \
                     from pragma_index_list({n}, {m}) i join pragma_index_xinfo(i.name, {m}) x on x.\"key\" \
                     group by i.name order by i.origin <> 'pk', i.name"
                ))
                .await?,
                // A key that names no columns means the primary key of the other table.
                s.query(&format!(
                    "select 'fk_' || f.id, group_concat(f.\"from\", char(31) order by f.seq), {m}, \
                       coalesce((select name from pragma_table_list where schema = {m} and lower(name) = lower(f.\"table\")), f.\"table\"), \
                       coalesce(group_concat(f.\"to\", char(31) order by f.seq), \
                         (select group_concat(name, char(31) order by pk) from pragma_table_info(f.\"table\", {m}) where pk > 0)) \
                     from pragma_foreign_key_list({n}, {m}) f group by f.id, f.\"table\" order by f.id"
                ))
                .await?,
            )
        }
    };
    let yes = |v: &str| v == "t" || v == "1";
    for i in 0..cols.rows() {
        t.columns.push(ColumnInfo {
            name: cols.text(i, 0).into(),
            type_name: cols.text(i, 1).into(),
            nullable: yes(cols.text(i, 2)),
            // MariaDB reports a missing default as the word NULL
            default: Some(cols.text(i, 3)).filter(|v| *v != "NULL").unwrap_or_default().into(),
            generated: yes(cols.text(i, 4)),
            comment: cols.text(i, 5).into(),
        });
    }
    for i in 0..idx.rows() {
        t.indexes.push(Index {
            name: idx.text(i, 0).into(),
            unique: yes(idx.text(i, 1)),
            primary: yes(idx.text(i, 2)),
            columns: list(idx.text(i, 3)),
            definition: idx.text(i, 4).into(),
        });
    }
    for i in 0..fks.rows() {
        t.foreign_keys.push(ForeignKey {
            name: fks.text(i, 0).into(),
            columns: list(fks.text(i, 1)),
            ref_schema: fks.text(i, 2).into(),
            ref_table: fks.text(i, 3).into(),
            ref_columns: list(fks.text(i, 4)),
        });
    }
    let solid = |ix: &&Index| {
        ix.unique
            && !ix.columns.is_empty()
            && ix.columns.iter().all(|c| t.columns.iter().any(|x| &x.name == c && !x.nullable))
    };
    t.key = t
        .indexes
        .iter()
        .find(|i| i.primary && !i.columns.is_empty())
        .or_else(|| t.indexes.iter().find(solid))
        .map(|i| i.columns.clone())
        .unwrap_or_default();
    if kind.rows() > 0 {
        // No index belongs to a primary key that is the row number itself.
        let mut pk: Vec<(u32, &str)> = (0..cols.rows()).filter_map(|i| Some((cols.text(i, 6).parse().ok()?, cols.text(i, 0)))).filter(|p| p.0 > 0).collect();
        pk.sort();
        if !pk.is_empty() {
            t.key = pk.into_iter().map(|p| p.1.to_string()).collect();
        } else if t.key.is_empty() && kind.text(0, 0) == "1" {
            // Every row can still be told by its number, unless columns have taken all its names.
            let free = |n: &&str| !t.columns.iter().any(|c| c.name.eq_ignore_ascii_case(n));
            t.rowid = ["rowid", "_rowid_", "oid"].into_iter().find(free).map(String::from);
            t.key = t.rowid.iter().cloned().collect();
        }
    }
    Ok(t)
}

pub async fn ddl(s: &Session, schema: &str, o: &Object) -> Result<String> {
    let d = s.dialect();
    let full = sql::qualified(schema, &o.name, d);
    if d == Dialect::MySql {
        let what = match o.kind {
            Kind::View => "VIEW",
            Kind::Sequence => "SEQUENCE",
            Kind::Trigger => "TRIGGER",
            Kind::Routine if o.info.eq_ignore_ascii_case("procedure") => "PROCEDURE",
            Kind::Routine => "FUNCTION",
            _ => "TABLE",
        };
        let r = s.query(&format!("SHOW CREATE {what} {full}")).await?;
        let col = r.columns.iter().position(|c| c.name.to_lowercase().starts_with("create ")).unwrap_or(1);
        return match r.rows() {
            0 => Err(Error::msg("The server returned no definition")),
            _ => Ok(r.get(0, col).map_or("-- No permission to read this definition".into(), |t| format!("{t};\n"))),
        };
    }
    if d == Dialect::Sqlite {
        let n = quote_str(&o.name, d);
        // The object itself, then what belongs to it
        let which = match o.kind {
            Kind::Trigger => format!("type = 'trigger' and name = {n}"),
            _ => format!("(type in ('table', 'view') and name = {n}) or (type in ('index', 'trigger') and tbl_name = {n})"),
        };
        let r = s.query(&format!("select sql from sqlite_master where sql is not null and ({which}) order by type in ('index', 'trigger'), type, name")).await?;
        let all: Vec<String> = (0..r.rows()).map(|i| format!("{};\n", r.text(i, 0))).collect();
        return if all.is_empty() { Err(Error::msg(format!("{} no longer exists", o.name))) } else { Ok(all.join("\n")) };
    }
    let reg = quote_str(&full, d) + "::regclass";
    match o.kind {
        Kind::Routine => {
            let r = s.query(&format!("select pg_get_functiondef({})", o.oid)).await?;
            Ok(format!("{};\n", r.text(0, 0).trim_end()))
        }
        Kind::View | Kind::MatView => {
            let r = s.query(&format!("select pg_get_viewdef({reg}, true)")).await?;
            let k = if o.kind == Kind::View { "OR REPLACE VIEW" } else { "MATERIALIZED VIEW" };
            Ok(format!("CREATE {k} {full} AS\n{}\n", r.text(0, 0)))
        }
        Kind::Sequence => {
            let r = s
                .query(&format!("select seqtypid::regtype, seqstart, seqincrement, seqmin, seqmax, seqcache, seqcycle from pg_sequence where seqrelid = {reg}"))
                .await?;
            Ok(format!(
                "CREATE SEQUENCE {full} AS {} START {} INCREMENT {} MINVALUE {} MAXVALUE {} CACHE {}{};\n",
                r.text(0, 0), r.text(0, 1), r.text(0, 2), r.text(0, 3), r.text(0, 4), r.text(0, 5),
                if r.text(0, 6) == "t" { " CYCLE" } else { "" }
            ))
        }
        // Shown with their table
        Kind::Trigger => Err(Error::msg("Triggers are shown in the definition of their table")),
        Kind::Table | Kind::Foreign => {
            let cols = s
                .query(&format!(
                    "select a.attname, format_type(a.atttypid, a.atttypmod), a.attnotnull, pg_get_expr(ad.adbin, ad.adrelid), \
                       a.attgenerated, a.attidentity, col_description(a.attrelid, a.attnum) \
                     from pg_attribute a left join pg_attrdef ad on ad.adrelid = a.attrelid and ad.adnum = a.attnum \
                     where a.attrelid = {reg} and a.attnum > 0 and not a.attisdropped order by a.attnum"
                ))
                .await?;
            // contype 'n' (named NOT NULL, PostgreSQL 18) is already part of the column lines
            let cons = s
                .query(&format!(
                    "select conname, pg_get_constraintdef(oid) from pg_constraint where conrelid = {reg} and contype in ('p','u','f','c','x') \
                     order by position(contype::text in 'pufcx'), conname"
                ))
                .await?;
            let idx = s
                .query(&format!(
                    "select pg_get_indexdef(indexrelid) from pg_index i where indrelid = {reg} \
                     and not exists (select 1 from pg_constraint c where c.conindid = i.indexrelid and c.conrelid = i.indrelid)"
                ))
                .await?;
            let trg = s
                .query(&format!("select pg_get_triggerdef(oid) from pg_trigger where tgrelid = {reg} and not tgisinternal"))
                .await?;
            let part = s
                .query(&format!(
                    "select case when relkind = 'p' then pg_get_partkeydef(oid) end, \
                       (select inhparent::regclass::text from pg_inherits where inhrelid = c.oid and c.relispartition), \
                       pg_get_expr(relpartbound, oid), obj_description(oid, 'pg_class') from pg_class c where oid = {reg}"
                ))
                .await?;
            let mut lines = vec![];
            for i in 0..cols.rows() {
                let mut l = format!("    {} {}", quote_ident(cols.text(i, 0), d), cols.text(i, 1));
                match (cols.text(i, 4), cols.text(i, 5), cols.get(i, 3)) {
                    ("s", _, Some(e)) => l += &format!(" GENERATED ALWAYS AS ({e}) STORED"),
                    ("v", _, Some(e)) => l += &format!(" GENERATED ALWAYS AS ({e}) VIRTUAL"),
                    (_, "a", _) => l += " GENERATED ALWAYS AS IDENTITY",
                    (_, "d", _) => l += " GENERATED BY DEFAULT AS IDENTITY",
                    (_, _, Some(e)) => l += &format!(" DEFAULT {e}"),
                    _ => {}
                }
                if cols.text(i, 2) == "t" {
                    l += " NOT NULL";
                }
                lines.push(l);
            }
            for i in 0..cons.rows() {
                lines.push(format!("    CONSTRAINT {} {}", quote_ident(cons.text(i, 0), d), cons.text(i, 1)));
            }
            let mut out = format!("CREATE TABLE {full} (\n{}\n)", lines.join(",\n"));
            if let Some(k) = part.get(0, 0) {
                out += &format!(" PARTITION BY {k}");
            }
            out += ";\n";
            if let (Some(p), Some(b)) = (part.get(0, 1), part.get(0, 2)) {
                out = format!("-- Partition of {p} {b}\n{out}");
            }
            for r in [&idx, &trg] {
                for i in 0..r.rows() {
                    out += &format!("\n{};", r.text(i, 0));
                }
            }
            if let Some(c) = part.get(0, 3) {
                out += &format!("\nCOMMENT ON TABLE {full} IS {};", quote_str(c, d));
            }
            for i in 0..cols.rows() {
                if let Some(c) = cols.get(i, 6) {
                    out += &format!("\nCOMMENT ON COLUMN {full}.{} IS {};", quote_ident(cols.text(i, 0), d), quote_str(c, d));
                }
            }
            Ok(out.trim_end().to_string() + "\n")
        }
    }
}

/// The table behind a query result, for editing it in place.
#[derive(Clone, Debug)]
pub struct Source {
    /// Quoted and qualified.
    pub table: String,
    pub key: Vec<String>,
    /// The result's columns under their names in the table; unnamed when not from the table.
    pub columns: Vec<Column>,
    /// Columns that cannot be written: expressions, generated columns and repeats.
    pub locked: Vec<bool>,
}

/// Find the table a result can be edited through, or say why there is none.
pub async fn source(s: &Session, query: &str, columns: &[Column]) -> std::result::Result<Source, String> {
    let d = s.dialect();
    let from = sql::single_table(query, d).ok_or("only a simple query on one table can be edited")?;
    let first = columns.iter().find_map(|c| c.origin.as_ref()).ok_or("no column comes from a table")?;
    let fail = |e: Error| e.to_string();
    let (schema, name, names): (String, String, Vec<Option<String>>) = match first {
        Origin::Pg { table, .. } => {
            let r = s
                .query(&format!(
                    "select n.nspname, c.relname, a.attnum, a.attname from pg_class c join pg_namespace n on n.oid = c.relnamespace \
                     join pg_attribute a on a.attrelid = c.oid where c.oid = {table} and not a.attisdropped"
                ))
                .await
                .map_err(fail)?;
            if r.rows() == 0 {
                return Err("the table no longer exists".into());
            }
            let find = |n: i16| (0..r.rows()).find(|&i| r.text(i, 2) == n.to_string()).map(|i| r.text(i, 3).to_string());
            let names = columns.iter().map(|c| match &c.origin {
                Some(Origin::Pg { table: t, column }) if t == table => find(*column),
                _ => None,
            });
            (r.text(0, 0).into(), r.text(0, 1).into(), names.collect())
        }
        Origin::My { schema, table, .. } => {
            // Through a view the server reports the tables below it.
            if !table.eq_ignore_ascii_case(&from) {
                return Err("this is a view".into());
            }
            let names = columns.iter().map(|c| match &c.origin {
                Some(Origin::My { schema: s, table: t, column }) if s == schema && t == table => Some(column.clone()),
                _ => None,
            });
            (schema.clone(), table.clone(), names.collect())
        }
        Origin::Lite { schema, table, .. } => {
            if !table.eq_ignore_ascii_case(&from) {
                return Err("this is a view".into());
            }
            if schema != "main" {
                return Err("only tables in the database file itself can be edited".into());
            }
            let names = columns.iter().map(|c| match &c.origin {
                Some(Origin::Lite { schema: s, table: t, column }) if s == schema && t == table => Some(column.clone()),
                _ => None,
            });
            (schema.clone(), table.clone(), names.collect())
        }
    };
    let info = table(s, &schema, &name).await.map_err(fail)?;
    // SQLite reports the row number as `rowid` whatever name was used, which would be mistaken for a
    // column of that name.
    if info.key.is_empty() || info.rowid.as_ref().is_some_and(|r| r != "rowid") {
        return Err(format!("{name} has no primary key"));
    }
    if let Some(k) = info.key.iter().find(|k| !names.iter().flatten().any(|n| &n == k)) {
        return Err(format!("add the key column {k} to the query to edit"));
    }
    let locked = names
        .iter()
        .enumerate()
        .map(|(i, n)| {
            let writable = |n: &String| info.columns.iter().any(|c| &c.name == n && !c.generated) && !names[..i].contains(&Some(n.clone()));
            !n.as_ref().is_some_and(writable)
        })
        .collect();
    let columns = columns.iter().zip(names).map(|(c, n)| Column { name: n.unwrap_or_default(), ..c.clone() }).collect();
    Ok(Source { table: sql::qualified(&schema, &name, d), key: info.key, columns, locked })
}

/// One pending change to a table row.
#[derive(Clone, Debug)]
pub enum Change {
    /// (column, new value)
    Insert(Vec<(String, Option<String>)>),
    Update { row: usize, set: Vec<(String, Option<String>)> },
    Delete { row: usize },
}

/// Turn a change into SQL. `rs` holds the original rows, `cols` the table's names for its
/// columns; `key` identifies a row.
pub fn change_sql(table: &str, cols: &[Column], rs: &ResultSet, key: &[String], ch: &Change, d: Dialect) -> Result<String> {
    let col = |n: &str| -> Column {
        cols.iter().find(|c| c.name == n).cloned().unwrap_or(Column { name: n.into(), ..Default::default() })
    };
    // A new value for a cell that held `old`
    let lit = |n: &str, v: Option<&str>, old: Stored| -> Result<String> {
        let c = col(n);
        let kind = match v {
            Some(v) if d == Dialect::Sqlite => lite::entered(v, old, &c.type_name).map_err(|e| Error::msg(format!("{n}: {e}")))?,
            _ => Stored::Any,
        };
        Ok(export::literal(v, &c, kind, d))
    };
    let at = |n: &str| cols.iter().position(|c| c.name == n);
    let filter = |row: usize| -> Result<String> {
        if key.is_empty() {
            return Err(Error::msg("This table has no primary key, so rows cannot be edited safely"));
        }
        let mut parts = vec![];
        for k in key {
            let i = at(k).ok_or_else(|| Error::msg(format!("Key column {k} is missing from the result")))?;
            let (v, stored) = (rs.get(row, i), rs.stored(row, i));
            if stored == Stored::Cut {
                return Err(Error::msg(format!("The value of the key column {k} is too long to find the row by")));
            }
            // SQLite allows NULL in most primary keys.
            let is = if v.is_some() { "=" } else { "IS" };
            parts.push(format!("{} {is} {}", quote_ident(k, d), export::literal(v, &cols[i], stored, d)));
        }
        Ok(parts.join(" AND "))
    };
    Ok(match ch {
        Change::Insert(v) if v.is_empty() => match d {
            Dialect::Postgres | Dialect::Sqlite => format!("INSERT INTO {table} DEFAULT VALUES"),
            Dialect::MySql => format!("INSERT INTO {table} () VALUES ()"),
        },
        Change::Insert(v) => {
            let names: Vec<_> = v.iter().map(|(n, _)| quote_ident(n, d)).collect();
            let vals: Vec<_> = v.iter().map(|(n, x)| lit(n, x.as_deref(), Stored::Any)).collect::<Result<_>>()?;
            format!("INSERT INTO {table} ({}) VALUES ({})", names.join(", "), vals.join(", "))
        }
        Change::Update { row, set } => {
            let old = |n: &str| at(n).map_or(Stored::Any, |i| rs.stored(*row, i));
            let set: Vec<_> = set.iter().map(|(n, x)| Ok(format!("{} = {}", quote_ident(n, d), lit(n, x.as_deref(), old(n))?))).collect::<Result<_>>()?;
            format!("UPDATE {table} SET {} WHERE {}", set.join(", "), filter(*row)?)
        }
        Change::Delete { row } => format!("DELETE FROM {table} WHERE {}", filter(*row)?),
    })
}
