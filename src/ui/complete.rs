//! Schema-aware completion for the SQL editor.

use crate::db::meta::{Kind, Schema, TableInfo};
use crate::sql::{self, Dialect, Tok, Token};
use std::sync::Arc;

#[derive(Clone, Debug, PartialEq)]
pub struct TableRef {
    pub schema: Option<String>,
    pub name: String,
    pub alias: Option<String>,
}

#[derive(Debug, Default)]
pub struct Context {
    /// Byte range of the word being typed.
    pub start: usize,
    pub prefix: String,
    /// `a` in `a.pre|`
    pub qualifier: Option<String>,
    /// The word before the one being typed expects a table name.
    pub wants_table: bool,
    /// Tables used by the statement under the cursor.
    pub tables: Vec<TableRef>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ItemKind {
    Column,
    Table,
    Schema,
    Function,
    Keyword,
}

#[derive(Clone, Debug)]
pub struct Item {
    pub label: String,
    pub insert: String,
    pub detail: String,
    pub kind: ItemKind,
}

fn unquote(t: &Token, s: &str) -> String {
    let x = t.text(s);
    if t.kind == Tok::QuotedIdent && x.len() >= 2 {
        let q = if x.starts_with('[') { "]" } else { &x[..1] };
        x[1..x.len() - 1].replace(&q.repeat(2), q)
    } else {
        x.to_string()
    }
}

/// Tables named after FROM, JOIN, UPDATE, INTO or TABLE, with their aliases.
pub fn tables(s: &str, d: Dialect) -> Vec<TableRef> {
    let toks: Vec<Token> = sql::tokenize(s, d).into_iter().filter(|t| t.kind != Tok::Comment).collect();
    let name = |i: usize| toks.get(i).filter(|t| matches!(t.kind, Tok::Word | Tok::QuotedIdent));
    let plain = |i: usize| name(i).filter(|t| t.kind == Tok::QuotedIdent || !sql::is_keyword(t.text(s), d));
    let punct = |i: usize, p: &str| toks.get(i).is_some_and(|t| t.kind == Tok::Punct && t.text(s) == p);
    let mut out = vec![];
    let mut i = 0;
    while i < toks.len() {
        let starts = toks[i].kind == Tok::Word
            && ["from", "join", "update", "into", "table"].iter().any(|k| toks[i].text(s).eq_ignore_ascii_case(k));
        i += 1;
        if !starts {
            continue;
        }
        while let Some(a) = plain(i) {
            let mut r = TableRef { schema: None, name: unquote(a, s), alias: None };
            i += 1;
            if punct(i, ".") {
                let Some(b) = name(i + 1) else { break };
                r.schema = Some(std::mem::replace(&mut r.name, unquote(b, s)));
                i += 2;
            }
            if toks.get(i).is_some_and(|t| t.text(s).eq_ignore_ascii_case("as")) {
                i += 1;
            }
            if let Some(al) = plain(i) {
                r.alias = Some(unquote(al, s));
                i += 1;
            }
            out.push(r);
            if !punct(i, ",") {
                break;
            }
            i += 1;
        }
    }
    out
}

/// What is being typed at byte offset `cursor`; `None` inside strings, comments and numbers.
pub fn context(text: &str, d: Dialect, cursor: usize) -> Option<Context> {
    let stmt = sql::statement_at(text, d, cursor);
    let (base, body) = match stmt {
        Some(s) if s.start <= cursor => (s.start, &text[s.start..s.end.max(cursor)]),
        _ => (cursor, ""),
    };
    let at = cursor - base;
    let toks = sql::tokenize(body, d);
    let mut c = Context { start: cursor, tables: tables(body, d), ..Default::default() };
    let mut before = toks.iter().take_while(|t| t.start < at).collect::<Vec<_>>();
    if let Some(t) = before.last() {
        match t.kind {
            Tok::Word if t.end >= at => {
                c.start = base + t.start;
                c.prefix = body[t.start..at].to_string();
                before.pop();
            }
            Tok::Punct | Tok::Word => {}
            Tok::QuotedIdent if t.end <= at && t.end - t.start > 1 => {}
            Tok::Comment if t.end < at => {}
            Tok::Str | Tok::Number if t.end < at => {}
            _ => return None,
        }
    }
    let n = before.len();
    if n >= 2
        && before[n - 1].text(body) == "."
        && before[n - 1].end == c.start - base
        && matches!(before[n - 2].kind, Tok::Word | Tok::QuotedIdent)
    {
        c.qualifier = Some(unquote(before[n - 2], body));
    }
    c.wants_table = before.last().is_some_and(|t| {
        t.kind == Tok::Word && ["from", "join", "update", "into", "table"].iter().any(|k| t.text(body).eq_ignore_ascii_case(k))
    });
    Some(c)
}

/// Can a query read from it?
fn is_table(k: Kind) -> bool {
    !matches!(k, Kind::Routine | Kind::Trigger)
}

/// The schema and exact name a reference points to.
pub fn resolve<'a>(r: &TableRef, schemas: &'a [Schema]) -> Option<(&'a str, &'a str)> {
    let find = |s: &'a Schema| {
        let o = s.objects.iter().find(|o| o.name == r.name && is_table(o.kind));
        o.or_else(|| s.objects.iter().find(|o| o.name.eq_ignore_ascii_case(&r.name) && is_table(o.kind)))
            .map(|o| (s.name.as_str(), o.name.as_str()))
    };
    schemas.iter().filter(|s| r.schema.as_ref().is_none_or(|n| n.eq_ignore_ascii_case(&s.name))).find_map(find)
}

/// Lower is better; `None` when it does not match.
fn rank(label: &str, prefix: &str) -> Option<u8> {
    if prefix.is_empty() || label.starts_with(prefix) {
        return Some(0);
    }
    let (l, p) = (label.to_lowercase(), prefix.to_lowercase());
    if l.starts_with(&p) {
        Some(1)
    } else if l.contains(&format!("_{p}")) {
        Some(2)
    } else if p.len() > 1 && l.contains(&p) {
        Some(3)
    } else {
        None
    }
}

pub fn suggest(
    c: &Context,
    d: Dialect,
    schemas: &[Schema],
    mut columns: impl FnMut(&str, &str) -> Option<Arc<TableInfo>>,
) -> Vec<Item> {
    let mut found: Vec<(u8, u8, Item)> = vec![];
    let mut add = |group: u8, kind: ItemKind, label: &str, insert: String, detail: String| {
        if let Some(r) = rank(label, &c.prefix) {
            found.push((r, group, Item { label: label.to_string(), insert, detail, kind }));
        }
    };
    let mut cols = |r: &TableRef, add: &mut dyn FnMut(u8, ItemKind, &str, String, String)| {
        if let Some((s, n)) = resolve(r, schemas)
            && let Some(t) = columns(s, n)
        {
            for col in &t.columns {
                add(0, ItemKind::Column, &col.name, sql::ident(&col.name, d), format!("{}  {n}", col.type_name));
            }
        }
    };
    let object_kind = |k: Kind| if k == Kind::Routine { ItemKind::Function } else { ItemKind::Table };
    if let Some(q) = &c.qualifier {
        let is = |x: &str| x.eq_ignore_ascii_case(q);
        if let Some(t) = c.tables.iter().find(|t| t.alias.as_deref().is_some_and(is) || (t.alias.is_none() && is(&t.name))) {
            cols(t, &mut add);
        } else if let Some(s) = schemas.iter().find(|s| is(&s.name)) {
            for o in s.objects.iter().filter(|o| o.kind != Kind::Trigger) {
                add(1, object_kind(o.kind), &o.name, sql::ident(&o.name, d), String::new());
            }
        } else {
            cols(&TableRef { schema: None, name: q.clone(), alias: None }, &mut add);
        }
    } else {
        if !c.wants_table {
            for t in &c.tables {
                cols(t, &mut add);
                if let Some(a) = &t.alias {
                    add(1, ItemKind::Table, a, sql::ident(a, d), t.name.clone());
                }
            }
        }
        let table_group = if c.wants_table { 0 } else { 2 };
        for (i, s) in schemas.iter().enumerate() {
            for o in s.objects.iter().filter(|o| !s.system && o.kind != Kind::Trigger && !(c.wants_table && o.kind == Kind::Routine)) {
                // Only the first schema (public, or the MySQL database) is on the search path.
                let name = sql::ident(&o.name, d);
                let ins = if i == 0 { name } else { format!("{}.{name}", sql::ident(&s.name, d)) };
                add(table_group, object_kind(o.kind), &o.name, ins, s.name.clone());
            }
            add(4, ItemKind::Schema, &s.name, sql::ident(&s.name, d), "schema".into());
        }
        if !c.prefix.is_empty() && !c.wants_table {
            let lower = c.prefix.chars().next().is_some_and(char::is_lowercase);
            for k in sql::keywords(d) {
                let k = if lower { k.to_lowercase() } else { k.to_string() };
                add(3, ItemKind::Keyword, &k, k.clone(), String::new());
            }
        }
    }
    found.sort_by(|a, b| (a.0, a.1).cmp(&(b.0, b.1)).then_with(|| if !c.prefix.is_empty() { a.2.label.len().cmp(&b.2.label.len()) } else { std::cmp::Ordering::Equal }));
    let mut seen = std::collections::HashSet::new();
    found.retain(|f| seen.insert((f.2.insert.clone(), f.2.detail.clone())));
    found.truncate(60);
    found.into_iter().map(|f| f.2).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::meta::{ColumnInfo, Object};

    fn catalog() -> Vec<Schema> {
        let o = |n: &str| Object { name: n.into(), kind: Kind::Table, rows: 0, bytes: 0, info: String::new(), oid: String::new() };
        vec![
            Schema { name: "public".into(), system: false, objects: vec![o("users"), o("Orders"), o("user_roles")] },
            Schema { name: "audit".into(), system: false, objects: vec![o("log")] },
        ]
    }
    fn go(text: &str) -> Vec<String> {
        let cur = text.find('|').unwrap();
        let s = text.replace('|', "");
        let Some(c) = context(&s, Dialect::Postgres, cur) else { return vec!["<none>".into()] };
        suggest(&c, Dialect::Postgres, &catalog(), |_, n| {
            let col = |n: &str| ColumnInfo { name: n.into(), ..Default::default() };
            Some(Arc::new(TableInfo {
                columns: match n { "users" => vec![col("id"), col("email")], "Orders" => vec![col("id"), col("Total")], _ => vec![col("msg")] },
                ..Default::default()
            }))
        })
        .into_iter()
        .map(|i| i.insert)
        .collect()
    }

    #[test]
    fn suggestions() {
        assert_eq!(go("select * from us|")[..2], ["users", "user_roles"]);
        assert_eq!(go("select u.| from users u"), ["id", "email"]);
        assert_eq!(go("select u.em| from public.users as u where 1=1"), ["email"]);
        assert_eq!(go("select o.t| from users u join \"Orders\" o on true")[0], "\"Total\"");
        assert_eq!(go("select em| from users")[0], "email");
        assert_eq!(go("select * from audit.|"), ["log"]);
        assert_eq!(go("select * from lo|")[0], "audit.log");
        assert_eq!(go("sel|")[0], "select");
        assert_eq!(go("select 'us|'"), ["<none>"]);
        assert_eq!(go("select 1 -- us|"), ["<none>"]);
        assert_eq!(go("select 1; select * from us|")[0], "users");
        assert_eq!(go("update users set em|")[0], "email");
    }

    #[test]
    fn finds_tables() {
        let t = tables("select * from a.b x, c as y join \"D\" on 1=1 where z in (select 1 from e)", Dialect::Postgres);
        let s: Vec<_> = t.iter().map(|t| format!("{:?}.{}:{:?}", t.schema, t.name, t.alias)).collect();
        assert_eq!(s, ["Some(\"a\").b:Some(\"x\")", "None.c:Some(\"y\")", "None.D:None", "None.e:None"]);
    }
}
