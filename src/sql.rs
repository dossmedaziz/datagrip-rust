//! SQL lexing: highlighting, statement splitting, quoting and simple classification.

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize, Hash)]
pub enum Dialect {
    Postgres,
    MySql,
    Sqlite,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Tok {
    Word,
    QuotedIdent,
    Str,
    Number,
    Comment,
    Punct,
}

#[derive(Clone, Copy, Debug)]
pub struct Token {
    pub kind: Tok,
    pub start: usize,
    pub end: usize,
}

impl Token {
    pub fn text<'a>(&self, sql: &'a str) -> &'a str {
        &sql[self.start..self.end]
    }
    fn is(&self, sql: &str, word: &str) -> bool {
        self.kind == Tok::Word && self.text(sql).eq_ignore_ascii_case(word)
    }
}

fn is_word_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_' || b >= 0x80
}
fn is_word(b: u8) -> bool {
    is_word_start(b) || b.is_ascii_digit() || b == b'$'
}

/// Tokenize `sql`. Whitespace is skipped. Never fails: unterminated literals run to the end.
pub fn tokenize(sql: &str, dialect: Dialect) -> Vec<Token> {
    let b = sql.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        let start = i;
        let c = b[i];
        let kind = match c {
            _ if c.is_ascii_whitespace() => {
                i += 1;
                continue;
            }
            b'-' if b.get(i + 1) == Some(&b'-')
                // MySQL requires whitespace after `--`; otherwise it is a double minus.
                && (dialect != Dialect::MySql
                    || b.get(i + 2).is_none_or(|c| c.is_ascii_whitespace())) =>
            {
                i = line_end(b, i);
                Tok::Comment
            }
            b'#' if dialect == Dialect::MySql => {
                i = line_end(b, i);
                Tok::Comment
            }
            b'/' if b.get(i + 1) == Some(&b'*') => {
                i = block_comment_end(b, i, dialect == Dialect::Postgres);
                Tok::Comment
            }
            b'\'' => {
                i = quoted_end(b, i, b'\'', dialect == Dialect::MySql);
                Tok::Str
            }
            b'"' if dialect == Dialect::MySql => {
                i = quoted_end(b, i, b'"', true);
                Tok::Str
            }
            b'"' => {
                i = quoted_end(b, i, b'"', false);
                Tok::QuotedIdent
            }
            b'`' if dialect != Dialect::Postgres => {
                i = quoted_end(b, i, b'`', false);
                Tok::QuotedIdent
            }
            // SQLite also takes the quotes of SQL Server, which have no way to contain a `]`.
            b'[' if dialect == Dialect::Sqlite => {
                i = b[i..].iter().position(|&c| c == b']').map_or(b.len(), |p| i + p + 1);
                Tok::QuotedIdent
            }
            b'$' if dialect == Dialect::Postgres && dollar_tag(b, i).is_some() => {
                let tag_end = dollar_tag(b, i).unwrap();
                let tag = &b[i..tag_end];
                i = b[tag_end..]
                    .windows(tag.len())
                    .position(|w| w == tag)
                    .map_or(b.len(), |p| tag_end + p + tag.len());
                Tok::Str
            }
            _ if c.is_ascii_digit() => {
                while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'.' || b[i] == b'_') {
                    i += 1;
                }
                Tok::Number
            }
            _ if is_word_start(c) => {
                while i < b.len() && is_word(b[i]) {
                    i += 1;
                }
                // E'...' uses backslash escapes in PostgreSQL.
                if dialect == Dialect::Postgres
                    && i - start == 1
                    && (c == b'e' || c == b'E')
                    && b.get(i) == Some(&b'\'')
                {
                    i = quoted_end(b, i, b'\'', true);
                    Tok::Str
                } else {
                    Tok::Word
                }
            }
            _ => {
                i += 1;
                Tok::Punct
            }
        };
        out.push(Token { kind, start, end: i });
    }
    out
}

fn line_end(b: &[u8], i: usize) -> usize {
    b[i..].iter().position(|&c| c == b'\n').map_or(b.len(), |p| i + p)
}

fn block_comment_end(b: &[u8], mut i: usize, nested: bool) -> usize {
    let mut depth = 0;
    while i < b.len() {
        if b[i..].starts_with(b"/*") && (nested || depth == 0) {
            depth += 1;
            i += 2;
        } else if b[i..].starts_with(b"*/") {
            depth -= 1;
            i += 2;
            if depth == 0 {
                return i;
            }
        } else {
            i += 1;
        }
    }
    b.len()
}

fn quoted_end(b: &[u8], mut i: usize, q: u8, backslash: bool) -> usize {
    i += 1;
    while i < b.len() {
        if backslash && b[i] == b'\\' {
            i += 2;
        } else if b[i] == q {
            if b.get(i + 1) == Some(&q) {
                i += 2;
            } else {
                return i + 1;
            }
        } else {
            i += 1;
        }
    }
    b.len()
}

/// If a dollar-quote tag (`$$` or `$tag$`) starts at `i`, return the offset just after it.
fn dollar_tag(b: &[u8], i: usize) -> Option<usize> {
    let mut j = i + 1;
    while j < b.len() {
        match b[j] {
            b'$' => return Some(j + 1),
            c if is_word_start(c) || (j > i + 1 && c.is_ascii_digit()) => j += 1,
            _ => return None,
        }
    }
    None
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stmt {
    pub start: usize,
    pub end: usize,
}

/// Split a script into statements. Understands quoting, comments, routine bodies and
/// MySQL's `DELIMITER` client command. Ranges exclude the terminator.
pub fn split(sql: &str, dialect: Dialect) -> Vec<Stmt> {
    if dialect == Dialect::Sqlite {
        return split_sqlite(sql);
    }
    let toks = tokenize(sql, dialect);
    let mut out = Vec::new();
    let mut delim: String = ";".into();
    let mut first: Option<usize> = None; // index of first non-comment token of the statement
    let mut last_end = 0;
    let mut routine = false;
    let mut depth = 0i32;
    let mut i = 0;
    while i < toks.len() {
        let t = toks[i];
        if t.kind == Tok::Comment {
            i += 1;
            continue;
        }
        if dialect == Dialect::MySql && first.is_none() && t.is(sql, "delimiter") {
            let eol = line_end(sql.as_bytes(), t.start);
            let d = sql[t.end..eol].trim();
            if !d.is_empty() {
                delim = d.to_string();
            }
            while i < toks.len() && toks[i].start < eol {
                i += 1;
            }
            continue;
        }
        let at_delim = sql[t.start..].starts_with(delim.as_str())
            && matches!(t.kind, Tok::Punct | Tok::Word)
            && (delim != ";" || depth <= 0);
        if at_delim {
            if let Some(f) = first.take() {
                out.push(Stmt { start: toks[f].start, end: last_end });
            }
            let end = t.start + delim.len();
            while i < toks.len() && toks[i].start < end {
                i += 1;
            }
            routine = false;
            depth = 0;
            continue;
        }
        if first.is_none() {
            first = Some(i);
            routine = t.is(sql, "create") && creates_routine(sql, &toks[i..], dialect);
        }
        if routine && t.kind == Tok::Word {
            let next = toks[i + 1..].iter().find(|t| t.kind != Tok::Comment);
            let next_is = |w: &str| next.is_some_and(|n| n.is(sql, w));
            if t.is(sql, "begin") {
                if dialect == Dialect::MySql || next_is("atomic") || depth > 0 {
                    depth += 1;
                }
            } else if t.is(sql, "case") && depth > 0 {
                depth += 1;
            } else if t.is(sql, "end") && depth > 0 {
                if next_is("if") || next_is("loop") || next_is("while") || next_is("repeat") {
                    i += 1; // closes a block we do not count
                } else {
                    depth -= 1;
                    if next_is("case") {
                        i += 1;
                    }
                }
            }
        }
        last_end = toks[i.min(toks.len() - 1)].end;
        i += 1;
    }
    if let Some(f) = first {
        out.push(Stmt { start: toks[f].start, end: last_end });
    }
    out
}

/// Where a SQLite statement ends. SQLite's own rule, from sqlite3_complete(): at a semicolon, except
/// that a CREATE TRIGGER ends at `; END;`. Names like `begin` or `end` in its body do not matter.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
enum Part {
    #[default]
    Start,
    Normal,
    Explain,
    Create,
    Trigger,
    /// In a trigger after a semicolon, and after the END behind it
    Semicolon,
    End,
}

impl Part {
    /// Move past one token. Returns to `Start` at the end of a statement.
    fn step(self, word: &[u8]) -> Self {
        use Part::*;
        let is = |w: &str| word.eq_ignore_ascii_case(w.as_bytes());
        match self {
            Trigger | Semicolon | End if word == b";" => if self == End { Start } else { Semicolon },
            Trigger | Semicolon | End => if self == Semicolon && is("end") { End } else { Trigger },
            _ if word == b";" => Start,
            Start if is("explain") => Explain,
            Start | Explain if is("create") => Create,
            // EXPLAIN QUERY PLAN
            Explain if is("query") || is("plan") => Explain,
            Create if is("temp") || is("temporary") => Create,
            Create if is("trigger") => Trigger,
            _ => Normal,
        }
    }
}

fn split_sqlite(sql: &str) -> Vec<Stmt> {
    let mut out = Vec::new();
    let mut part = Part::Start;
    let mut open: Option<Stmt> = None;
    for t in tokenize(sql, Dialect::Sqlite).into_iter().filter(|t| t.kind != Tok::Comment) {
        let word = if matches!(t.kind, Tok::Word | Tok::Punct) { t.text(sql).as_bytes() } else { b"" };
        part = part.step(word);
        if part == Part::Start {
            out.extend(open.take());
        } else {
            open.get_or_insert(Stmt { start: t.start, end: 0 }).end = t.end;
        }
    }
    out.extend(open);
    out
}

/// Finds the ends of SQLite statements in a script that arrives in pieces of any size.
#[derive(Default)]
pub struct Splitter {
    part: Part,
    lex: Lex,
    word: Vec<u8>,
}

#[derive(Clone, Copy, Default)]
enum Lex {
    #[default]
    Plain,
    Word,
    /// Until this byte. A doubled quote ends one string and starts the next, which is as good.
    Quoted(u8),
    /// After a `-` or `/` that may start a comment
    Dash,
    Slash,
    Line,
    /// In a comment, and whether the last byte was a `*`
    Block(bool),
}

impl Splitter {
    /// Look at the next byte. True when it is the semicolon that ends a statement.
    pub fn push(&mut self, b: u8) -> bool {
        match self.lex {
            Lex::Word if is_word(b) => {
                // No word that matters is longer.
                if self.word.len() < 10 {
                    self.word.push(b);
                }
                return false;
            }
            Lex::Word => {
                self.part = self.part.step(&self.word);
                self.word.clear();
            }
            Lex::Quoted(q) => {
                if b == q {
                    self.lex = Lex::Plain;
                }
                return false;
            }
            Lex::Line => {
                if b == b'\n' {
                    self.lex = Lex::Plain;
                }
                return false;
            }
            Lex::Block(star) => {
                self.lex = if star && b == b'/' { Lex::Plain } else { Lex::Block(b == b'*') };
                return false;
            }
            Lex::Dash if b == b'-' => {
                self.lex = Lex::Line;
                return false;
            }
            Lex::Slash if b == b'*' => {
                self.lex = Lex::Block(false);
                return false;
            }
            Lex::Dash | Lex::Slash => self.part = self.part.step(b""),
            Lex::Plain => {}
        }
        self.lex = Lex::Plain;
        match b {
            _ if b.is_ascii_whitespace() => {}
            b'-' => self.lex = Lex::Dash,
            b'/' => self.lex = Lex::Slash,
            b'\'' | b'"' | b'`' | b'[' => {
                self.part = self.part.step(b"");
                self.lex = Lex::Quoted(if b == b'[' { b']' } else { b });
            }
            // Digits too: what follows them is not a word of its own.
            _ if is_word(b) => {
                self.word.push(b);
                self.lex = Lex::Word;
            }
            _ => {
                let inside = self.part != Part::Start;
                self.part = self.part.step(&[b]);
                return inside && self.part == Part::Start;
            }
        }
        false
    }

    /// Nothing but whitespace, comments and semicolons since the last statement.
    pub fn is_between(&self) -> bool {
        self.part == Part::Start && !matches!(self.lex, Lex::Word | Lex::Quoted(_) | Lex::Dash | Lex::Slash)
    }
}

pub(crate) fn creates_routine(sql: &str, toks: &[Token], dialect: Dialect) -> bool {
    toks.iter()
        .filter(|t| t.kind != Tok::Comment)
        .take(14)
        .take_while(|t| !(t.kind == Tok::Punct && matches!(t.text(sql), "(" | ";")))
        .any(|t| {
            t.is(sql, "procedure")
                || t.is(sql, "function")
                || (dialect != Dialect::Postgres && t.is(sql, "trigger"))
                || (dialect == Dialect::MySql && t.is(sql, "event"))
        })
}

/// The statement under the cursor. A cursor right after a terminator belongs to the statement
/// it ends; otherwise the next statement is preferred.
pub fn statement_at(sql: &str, dialect: Dialect, cursor: usize) -> Option<Stmt> {
    let stmts = split(sql, dialect);
    if let Some(s) = stmts.iter().find(|s| s.start <= cursor && cursor <= s.end + 1) {
        return Some(*s);
    }
    // Same line as the end of the previous statement, else the next, else the last.
    let prev = stmts.iter().rev().find(|s| s.end < cursor);
    if let Some(p) = prev
        && !sql.get(p.end..cursor).unwrap_or("\n").contains('\n')
    {
        return Some(*p);
    }
    stmts.iter().find(|s| s.start >= cursor).or(prev).copied()
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Class {
    /// A pure read whose result can safely be cut short.
    Select,
    /// May open, close or alter a transaction.
    Transaction,
    Other,
}

pub fn classify(sql: &str, dialect: Dialect) -> Class {
    let toks: Vec<Token> =
        tokenize(sql, dialect).into_iter().filter(|t| t.kind != Tok::Comment).collect();
    let Some(first) = toks.iter().find(|t| !(t.kind == Tok::Punct && t.text(sql) == "(")) else {
        return Class::Other;
    };
    let any = |words: &[&str]| toks.iter().any(|t| words.iter().any(|w| t.is(sql, w)));
    match first.text(sql).to_ascii_lowercase().as_str() {
        // SELECT ... INTO writes a table or file, so it must run to completion.
        "select" | "table" | "values" if !any(&["into"]) => Class::Select,
        "with" if !any(&["into", "insert", "update", "delete", "merge", "replace"]) => Class::Select,
        "begin" | "start" | "commit" | "end" | "rollback" | "abort" | "savepoint" | "release"
        | "prepare" | "xa" | "set" => Class::Transaction,
        _ => Class::Other,
    }
}

/// The table name when `sql` is a plain SELECT from exactly one table, without joins, set
/// operations, grouping or subqueries in FROM. Each result row is then one row of that table.
pub fn single_table(sql: &str, dialect: Dialect) -> Option<String> {
    let mut depth = 0;
    let mut top = vec![];
    for t in tokenize(sql, dialect).into_iter().filter(|t| t.kind != Tok::Comment) {
        match t.text(sql) {
            "(" if t.kind == Tok::Punct => {
                depth += 1;
                top.push(t);
            }
            ")" if t.kind == Tok::Punct => depth -= 1,
            _ if depth == 0 => top.push(t),
            _ => {}
        }
    }
    let any = |t: &Token, words: &[&str]| words.iter().any(|w| t.is(sql, w));
    if !top.first()?.is(sql, "select")
        || top.iter().any(|t| any(t, &["union", "intersect", "except", "minus", "join", "straight_join", "into", "group", "having"]))
    {
        return None;
    }
    // `a IS DISTINCT FROM b` is not the FROM clause.
    let from = (1..top.len()).find(|&i| top[i].is(sql, "from") && !top[i - 1].is(sql, "distinct"))?;
    let mut rest = top[from + 1..].iter().peekable();
    rest.next_if(|t| t.is(sql, "only"));
    let mut name = rest.next()?;
    while rest.next_if(|t| t.text(sql) == ".").is_some() {
        name = rest.next()?;
    }
    let clause = ["where", "order", "limit", "offset", "fetch", "for", "window", "lock"];
    if rest.take_while(|t| !any(t, &clause)).any(|t| matches!(t.text(sql), "," | "(")) {
        return None;
    }
    let text = name.text(sql);
    match name.kind {
        Tok::Word => Some(text.to_string()),
        Tok::QuotedIdent => {
            if let Some(t) = text.strip_prefix('[') {
                return Some(t.strip_suffix(']')?.to_string());
            }
            let q = &text[..1];
            Some(text.strip_prefix(q)?.strip_suffix(q)?.replace(&q.repeat(2), q))
        }
        _ => None,
    }
}

pub fn first_word(sql: &str, dialect: Dialect) -> String {
    tokenize(sql, dialect)
        .iter()
        .find(|t| t.kind == Tok::Word)
        .map(|t| t.text(sql).to_ascii_lowercase())
        .unwrap_or_default()
}

pub fn has_word(sql: &str, dialect: Dialect, word: &str) -> bool {
    tokenize(sql, dialect).iter().any(|t| t.is(sql, word))
}

/// A reason to ask the user before running, if the statement is broadly destructive.
pub fn danger(sql: &str, dialect: Dialect) -> Option<&'static str> {
    match first_word(sql, dialect).as_str() {
        "delete" if !has_word(sql, dialect, "where") => Some("DELETE without WHERE removes every row"),
        "update" if !has_word(sql, dialect, "where") => Some("UPDATE without WHERE changes every row"),
        "drop" => Some("DROP permanently removes the object and its data"),
        "truncate" => Some("TRUNCATE removes every row"),
        "pragma" if dialect == Dialect::Sqlite && has_word(sql, dialect, "writable_schema") => Some("Writing to the schema table directly can make the database unreadable"),
        _ => None,
    }
}

pub fn quote_ident(name: &str, dialect: Dialect) -> String {
    match dialect {
        Dialect::Postgres | Dialect::Sqlite => format!("\"{}\"", name.replace('"', "\"\"")),
        Dialect::MySql => format!("`{}`", name.replace('`', "``")),
    }
}

/// Quote only when needed, for text inserted into the editor.
pub fn ident(name: &str, dialect: Dialect) -> String {
    let b = name.as_bytes();
    let simple = !b.is_empty()
        && (b[0].is_ascii_lowercase() || b[0] == b'_' || (dialect != Dialect::Postgres && b[0].is_ascii_uppercase()))
        && b.iter().all(|&c| {
            c.is_ascii_lowercase()
                || c.is_ascii_digit()
                || c == b'_'
                || (dialect != Dialect::Postgres && c.is_ascii_uppercase())
        })
        && !is_keyword(name, dialect);
    if simple { name.to_string() } else { quote_ident(name, dialect) }
}

pub fn quote_str(s: &str, dialect: Dialect) -> String {
    match dialect {
        // SQLite stops reading at a zero byte, wherever it is.
        Dialect::Sqlite if s.contains('\0') => format!("('{}')", s.replace('\'', "''").replace('\0', "'||char(0)||'")),
        Dialect::Postgres | Dialect::Sqlite => format!("'{}'", s.replace('\'', "''")),
        // Sessions always run without NO_BACKSLASH_ESCAPES, see db::my.
        Dialect::MySql => format!("'{}'", s.replace('\\', "\\\\").replace('\'', "''")),
    }
}

pub fn qualified(schema: &str, name: &str, dialect: Dialect) -> String {
    format!("{}.{}", quote_ident(schema, dialect), quote_ident(name, dialect))
}

const KEYWORDS: &[&str] = &[
    "ADD", "ALL", "ALTER", "ANALYZE", "AND", "ANY", "AS", "ASC", "AUTO_INCREMENT", "BEGIN", "BETWEEN", "BIGINT",
    "BOOLEAN", "BY", "CASCADE", "CASE", "CAST", "CHAR", "CHECK", "COALESCE", "COLUMN", "COMMENT", "COMMIT",
    "CONCAT", "CONSTRAINT", "COUNT", "CREATE", "CROSS", "CURRENT_DATE", "CURRENT_TIMESTAMP", "DATABASE", "DATE",
    "DECIMAL", "DEFAULT", "DELETE", "DESC", "DESCRIBE", "DISTINCT", "DROP", "ELSE", "END", "EXCEPT", "EXISTS",
    "EXPLAIN", "EXTRACT", "FALSE", "FETCH", "FIRST", "FOR", "FOREIGN", "FROM", "FULL", "FUNCTION", "GRANT", "GROUP",
    "HAVING", "IF", "ILIKE", "IN", "INDEX", "INNER", "INSERT", "INT", "INTEGER", "INTERSECT", "INTERVAL", "INTO", "IS",
    "JOIN", "JSON", "JSONB", "KEY", "LATERAL", "LEFT", "LIKE", "LIMIT", "LOWER", "MATERIALIZED", "MAX", "MIN",
    "MODIFY", "NOT", "NOW", "NULL", "NULLIF", "NUMERIC", "OFFSET", "ON", "OR", "ORDER", "OUTER", "OVER",
    "PARTITION", "PRIMARY", "PROCEDURE", "RECURSIVE", "REFERENCES", "RENAME", "REPLACE", "RETURNING", "REVOKE",
    "RIGHT", "ROLLBACK", "ROW_NUMBER", "ROWS", "SCHEMA", "SELECT", "SEQUENCE", "SERIAL", "SET", "SHOW", "SMALLINT",
    "SUM", "TABLE", "TEMPORARY", "TEXT", "THEN", "TIMESTAMP", "TIMESTAMPTZ", "TO", "TRANSACTION", "TRIGGER",
    "TRUE", "TRUNCATE", "UNION", "UNIQUE", "UPDATE", "UPPER", "USE", "USER", "USING", "UUID", "VALUES", "VARCHAR",
    "VIEW", "WHEN", "WHERE", "WINDOW", "WITH", "AVG",
];

/// What only SQLite has, or only SQLite reserves.
const SQLITE_KEYWORDS: &[&str] = &[
    "ABORT", "AFTER", "ALWAYS", "ATTACH", "AUTOINCREMENT", "BEFORE", "BLOB", "COLLATE", "CONFLICT", "DEFERRABLE", "DEFERRED",
    "DETACH", "DO", "EACH", "ESCAPE", "EXCLUSIVE", "FAIL", "FILTER", "GENERATED", "GLOB", "GROUP_CONCAT", "IGNORE", "IMMEDIATE",
    "INDEXED", "INSTEAD", "ISNULL", "JULIANDAY", "MATCH", "NATURAL", "NOTHING", "NOTNULL", "OF", "PLAN", "PRAGMA", "QUERY", "RAISE",
    "REAL", "REGEXP", "REINDEX", "RELEASE", "ROW", "ROWID", "SAVEPOINT", "STORED", "STRFTIME", "STRICT", "TEMP", "VACUUM", "VIRTUAL",
    "WITHOUT",
];
/// What SQLite does not have.
const NOT_SQLITE: &[&str] = &[
    "AUTO_INCREMENT", "COMMENT", "DESCRIBE", "EXTRACT", "FUNCTION", "GRANT", "ILIKE", "INTERVAL", "JSONB", "LATERAL", "MODIFY",
    "NOW", "PROCEDURE", "REVOKE", "SCHEMA", "SEQUENCE", "SERIAL", "SHOW", "TIMESTAMPTZ", "TRUNCATE", "USE", "USER", "UUID",
];

pub fn keywords(d: Dialect) -> impl Iterator<Item = &'static str> {
    let lite = d == Dialect::Sqlite;
    let all = KEYWORDS.iter().filter(move |k| !(lite && NOT_SQLITE.contains(k)));
    all.chain(if lite { SQLITE_KEYWORDS } else { &[] }).copied()
}

pub fn is_keyword(w: &str, d: Dialect) -> bool {
    keywords(d).any(|k| k.eq_ignore_ascii_case(w))
}

#[cfg(test)]
mod tests {
    use super::*;
    use Dialect::*;

    fn parts(sql: &str, d: Dialect) -> Vec<&str> {
        split(sql, d).iter().map(|s| &sql[s.start..s.end]).collect()
    }

    #[test]
    fn splits_simple_and_quoted() {
        assert_eq!(parts("select 1; select ';' ;\n-- a;b\nselect 2", Postgres), ["select 1", "select ';'", "select 2"]);
        assert_eq!(parts("select 'it''s;'; select \"a;b\"", Postgres), ["select 'it''s;'", "select \"a;b\""]);
        assert_eq!(parts(";;  ; /* only ; comment */", Postgres), Vec::<&str>::new());
        assert_eq!(parts("select `a;b`; # x;y\nselect 'a\\';b'", MySql), ["select `a;b`", "select 'a\\';b'"]);
        assert_eq!(parts("select E'a\\';b'; select 'a\\'; select 3", Postgres), ["select E'a\\';b'", "select 'a\\'", "select 3"]);
        assert_eq!(parts("select 5--1; select 2", MySql), ["select 5--1", "select 2"]);
    }

    #[test]
    fn splits_postgres_bodies() {
        let f = "create function f() returns int as $body$ begin return 1; end; $body$ language plpgsql";
        assert_eq!(parts(&format!("{f}; select 1"), Postgres), [f, "select 1"]);
        let g = "create function g(a int) returns int begin atomic select case when a>1 then 1 else 2 end; select 2; end";
        assert_eq!(parts(&format!("{g}; select 1"), Postgres), [g, "select 1"]);
        assert_eq!(parts("begin; select 1; end; select 2", Postgres), ["begin", "select 1", "end", "select 2"]);
        assert_eq!(parts("select $1; select /* a /* b; */ ; */ 2", Postgres), ["select $1", "select /* a /* b; */ ; */ 2"]);
    }

    #[test]
    fn splits_mysql_routines() {
        let p = "create procedure p() begin declare x int; if x then select 1; end if; case x when 1 then select 2; end case; while x do set x=0; end while; end";
        assert_eq!(parts(&format!("{p}; select 1"), MySql), [p, "select 1"]);
        let s = "DELIMITER //\ncreate procedure q() begin select 1; end//\nDELIMITER ;\nselect 2;";
        assert_eq!(parts(s, MySql), ["create procedure q() begin select 1; end", "select 2"]);
        let s = "delimiter $$\nselect 1$$\nselect 2; $$";
        assert_eq!(parts(s, MySql), ["select 1", "select 2;"]);
    }

    #[test]
    fn splits_sqlite() {
        let t = "create temp trigger x after update on t begin update t set end = case when new.a then 1 else 2 end; select 'a;END;'; end";
        let u = "CREATE TRIGGER [a;b] BEFORE INSERT ON t BEGIN SELECT 1; END";
        let s = format!("{t}; select [a;b], `c;d`, \"e;f\" -- ;\n;; /* ; */ explain query plan {u};begin;select 1;end;select 5--1;\n/2");
        let want = [t, "select [a;b], `c;d`, \"e;f\"", &format!("explain query plan {u}"), "begin", "select 1", "end", "select 5--1;\n/2"];
        assert_eq!(parts(&s, Sqlite), want);
        assert_eq!(parts("create table trigger_log(a); select 1", Sqlite), ["create table trigger_log(a)", "select 1"]);
        // Read byte by byte, a script ends its statements in the same places.
        for s in [&s, "select 'it''s;' ; -- x\n ;/**/;/***/ select a-1;- 1;1/2;", "'", "create trigger t begin select 1; end", "1.5e3;END;x'00';é;"] {
            let mut f = Splitter::default();
            let ends: Vec<usize> = s.bytes().enumerate().filter_map(|(i, b)| f.push(b).then_some(i)).collect();
            let all = split(s, Sqlite);
            let want: Vec<usize> = all.iter().take(ends.len()).map(|p| p.end).collect();
            assert!(ends.iter().zip(&want).all(|(e, w)| e >= w) && all.windows(2).zip(&ends).all(|(p, e)| *e < p[1].start), "{s}: {ends:?} {all:?}");
            assert_eq!(all.len(), ends.len() + usize::from(!f.is_between()), "{s}");
        }
    }

    #[test]
    fn finds_statement_under_cursor() {
        let s = "select 1;\n\nselect 2;\nselect 3";
        let at = |c| { let r = statement_at(s, Postgres, c).unwrap(); &s[r.start..r.end] };
        assert_eq!(at(0), "select 1");
        assert_eq!(at(9), "select 1");
        assert_eq!(at(10), "select 2");
        assert_eq!(at(14), "select 2");
        assert_eq!(at(s.len()), "select 3");
        assert!(statement_at("  -- nothing", Postgres, 3).is_none());
    }

    #[test]
    fn classifies() {
        assert_eq!(classify("/* x */ (select 1) union (select 2)", Postgres), Class::Select);
        assert_eq!(classify("with a as (delete from t returning *) select * from a", Postgres), Class::Other);
        assert_eq!(classify("select * into t2 from t", Postgres), Class::Other);
        assert_eq!(classify("insert into t select 1", MySql), Class::Other);
        assert_eq!(classify("BEGIN", Postgres), Class::Transaction);
        assert!(danger("delete from t", MySql).is_some());
        assert!(danger("delete from t where a=1", MySql).is_none());
        assert!(danger("delete from t -- where", MySql).is_some());
    }

    #[test]
    fn recognises_single_tables() {
        let t = |s| single_table(s, Postgres);
        for q in [
            "select *from users where id=552180",
            "select id, (select max(x) from a join b on true) from public.users u -- , b",
            "select a is distinct from b, extract(year from c) from only \"users\" as u order by a, b limit 5",
            "select * from users where id in (select id from a union select id from b) for update",
        ] {
            assert_eq!(t(q).as_deref(), Some("users"), "{q}");
        }
        for q in [
            "select 1",
            "select * from a, b",
            "select * from a join b using (id)",
            "select * from a union all select * from b",
            "select * from (select * from a) x",
            "select * from generate_series(1,2)",
            "select city from a group by city",
            "with a as (select 1) select * from a",
            "select * into b from a",
            "update a set x=1 returning *",
            "select * from",
        ] {
            assert_eq!(t(q), None, "{q}");
        }
        assert_eq!(single_table("select * from `my db`.`we``ird` limit 1", MySql).as_deref(), Some("we`ird"));
    }

    #[test]
    fn quotes() {
        assert_eq!(quote_ident("a\"b", Postgres), "\"a\"\"b\"");
        assert_eq!(quote_str("a'\\", MySql), "'a''\\\\'");
        assert_eq!(quote_str("a'\\", Postgres), "'a''\\'");
        assert_eq!(quote_str("a'\\", Sqlite), "'a''\\'");
        assert_eq!(quote_str("a\0'", Sqlite), "('a'||char(0)||'''')");
        assert_eq!(single_table("select * from main.[my t] where a", Sqlite).as_deref(), Some("my t"));
        assert_eq!((ident("Users", Sqlite), ident("rowid", Sqlite), ident("user", Sqlite)), ("Users".into(), "\"rowid\"".into(), "user".into()));
        assert!(danger("pragma writable_schema=1", Sqlite).is_some() && danger("pragma table_info(t)", Sqlite).is_none());
        assert_eq!(ident("user", Postgres), "\"user\"");
        assert_eq!(ident("Users", Postgres), "\"Users\"");
        assert_eq!(ident("users", Postgres), "users");
    }

    #[test]
    fn tokenizer_survives_junk() {
        for s in ["'", "\"", "$", "$a", "$$", "/*", "é'ü", "\\", "'\\", "`", "--", "#", "1e", "E'", "[", "[a", "x'"] {
            for d in [Postgres, MySql, Sqlite] {
                for t in tokenize(s, d) { let _ = t.text(s); }
                split(s, d);
            }
        }
    }
}
