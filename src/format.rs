//! SQL formatter in the style of DataGrip's "Reformat Code".
//!
//! Only whitespace ever changes. The result is read back and compared with the input, and a
//! statement that would not come out the same is left exactly as it was typed.

use crate::sql::{self, Dialect, Tok};
use std::ops::Range;

/// Longer lines are broken up.
const WIDTH: usize = 100;
/// Subqueries up to this length stay on one line.
const SHORT: usize = 60;

/// Format every statement that touches `sel`, or all of them when it is empty.
pub fn format(text: &str, d: Dialect, sel: Range<usize>) -> String {
    let stmts = sql::split(text, d);
    let mut out = String::with_capacity(text.len() + text.len() / 4);
    let mut last = 0;
    let mut prev = false;
    for s in &stmts {
        let hit = sel.is_empty() || (s.start < sel.end && s.end > sel.start);
        let gap = &text[last..s.start];
        out += &if hit { between(gap, d, prev) } else { gap.to_string() };
        let body = &text[s.start..s.end];
        match hit.then(|| statement(body, d)).flatten() {
            Some(new) => out += &new,
            None => out += body,
        }
        last = s.end;
        prev = hit;
    }
    let tail = &text[last..];
    out += &if prev && tail.trim_start().starts_with(';') { tail.trim_start() } else { tail };
    out
}

/// The offset in `new` that matches `pos` in `old`, when only whitespace differs.
pub fn moved(old: &str, new: &str, pos: usize) -> usize {
    let n = old[..pos].chars().filter(|c| !c.is_whitespace()).count();
    if n == 0 {
        return pos.min(new.len() - new.trim_start().len());
    }
    new.char_indices().filter(|(_, c)| !c.is_whitespace()).nth(n - 1).map_or(new.len(), |(i, c)| i + c.len_utf8())
}

/// Terminators, blank lines and comments between two statements.
fn between(gap: &str, d: Dialect, prev: bool) -> String {
    let toks = sql::tokenize(gap, d);
    // Block comments may be laid out by hand, and DELIMITER lines must stay as they are.
    if toks.iter().any(|t| t.kind != Tok::Comment && t.text(gap) != ";" || gap[t.start..].starts_with("/*")) {
        return gap.to_string();
    }
    let mut out = String::new();
    let mut blank = 0;
    for (i, l) in gap.split('\n').enumerate() {
        let l = l.trim();
        if i > 0 {
            blank = if l.is_empty() { blank + 1 } else { 0 };
            // At most two blank lines in a row. The last piece is the start of the next statement.
            if blank <= 3 {
                out.push('\n');
            }
        } else if l.starts_with("--") || l.starts_with('#') {
            out.push_str(if prev { " " } else { "" });
        }
        out += l;
    }
    if prev && !out.contains('\n') {
        out.push('\n');
    }
    out
}

/// One indivisible piece: a token, or several that must stay together, such as `->>` or `1e-5`.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Kind {
    Word,
    Ident,
    Str,
    Number,
    Comment,
    Op,
    Punct,
}

#[derive(Clone, Copy, Debug)]
struct Unit<'a> {
    kind: Kind,
    s: &'a str,
    /// Whitespace came before it in the source, and whether that included a line break.
    gap: bool,
    nl: bool,
    /// Columns since the start of its line, for statements that keep their line breaks.
    col: usize,
}

impl Unit<'_> {
    fn is(&self, w: &str) -> bool {
        self.kind == Kind::Word && self.s.eq_ignore_ascii_case(w)
    }
    fn any(&self, w: &[&str]) -> bool {
        w.iter().any(|w| self.is(w))
    }
    fn p(&self, s: &str) -> bool {
        self.kind == Kind::Punct && self.s == s
    }
    fn line_comment(&self) -> bool {
        self.kind == Kind::Comment && !self.s.starts_with("/*")
    }
}

/// Length in bytes of the operator at the start of `b`, or 0.
fn operator(b: &[u8], d: Dialect) -> usize {
    if b.starts_with(b"::") || b.starts_with(b":=") {
        return 2;
    }
    match d {
        Dialect::Postgres => {
            let set = |c: &u8| b"+-*/<>=~!@#%^&|`?".contains(c);
            let mut n = b.iter().take_while(|c| set(c)).count();
            // A comment ends an operator.
            n = (1..n).find(|&i| b[i..].starts_with(b"--") || b[i..].starts_with(b"/*")).unwrap_or(n);
            // PostgreSQL's own rule for where `>-1` splits.
            if !b[..n].iter().any(|c| b"~!@#%^&|`?".contains(c)) {
                while n > 1 && matches!(b[n - 1], b'+' | b'-') {
                    n -= 1;
                }
            }
            n
        }
        Dialect::Sqlite => {
            let ops: [&[u8]; 10] = [b"->>", b"->", b"<>", b"!=", b"==", b"<=", b">=", b"||", b"<<", b">>"];
            ops.iter().find(|o| b.starts_with(o)).map_or(usize::from(b.first().is_some_and(|c| b"+-*/<>=~%&|".contains(c))), |o| o.len())
        }
        Dialect::MySql => {
            let ops: [&[u8]; 11] = [b"<=>", b"->>", b"->", b"<>", b"!=", b"<=", b">=", b"&&", b"||", b"<<", b">>"];
            ops.iter().find(|o| b.starts_with(o)).map_or(usize::from(b.first().is_some_and(|c| b"+-*/<>=~!%^&|".contains(c))), |o| o.len())
        }
    }
}

fn units(src: &str, d: Dialect) -> Vec<Unit<'_>> {
    let toks = sql::tokenize(src, d);
    let b = src.as_bytes();
    let mut out: Vec<Unit> = Vec::with_capacity(toks.len());
    let mut last = 0;
    let mut i = 0;
    let mut col = 0;
    while i < toks.len() {
        let t = toks[i];
        let touches = |n: usize| toks.get(n).is_some_and(|t| toks[n - 1].end == t.start);
        let mut end = t.end;
        let kind = match t.kind {
            Tok::Word if d == Dialect::Postgres && t.text(src).eq_ignore_ascii_case("u") && touches(i + 1) && b[t.end] == b'&' && touches(i + 2) && matches!(b[t.end + 1], b'\'' | b'"') => {
                end = toks[i + 2].end; // U&'...'
                Kind::Str
            }
            Tok::Word => Kind::Word,
            Tok::QuotedIdent => Kind::Ident,
            Tok::Str => Kind::Str,
            Tok::Number => {
                let s = t.text(src).as_bytes();
                let exp = matches!(s.last(), Some(b'e' | b'E')) && !s.starts_with(b"0x") && !s.starts_with(b"0X");
                if exp && touches(i + 1) && matches!(b[t.end], b'+' | b'-') && touches(i + 2) && toks[i + 2].kind == Tok::Number {
                    end = toks[i + 2].end; // 1e-5
                }
                Kind::Number
            }
            Tok::Comment => Kind::Comment,
            Tok::Punct => match operator(&b[t.start..], d) {
                0 => Kind::Punct,
                n => {
                    end = t.start + n;
                    Kind::Op
                }
            },
        };
        let space = &src[last..t.start];
        let nl = space.rfind('\n');
        let wide = |s: &str| -> usize { s.chars().map(|c| if c == '\t' { 4 } else { 1 }).sum() };
        col = nl.map_or(col, |_| 0) + wide(&space[nl.map_or(0, |p| p + 1)..]);
        out.push(Unit { kind, s: src[t.start..end].trim_end(), gap: !space.is_empty(), nl: nl.is_some(), col });
        col += wide(&src[t.start..end]);
        last = end;
        while i < toks.len() && toks[i].start < end {
            i += 1;
        }
    }
    out
}

/// The same pieces in the same order, with nothing that whitespace could have changed.
fn same(a: &[Unit], b: &[Unit]) -> bool {
    a.len() == b.len()
        && a.iter().zip(b).enumerate().all(|(i, (x, y))| {
            let prev = i.checked_sub(1).map(|i| a[i]);
            // x'ff' is not x 'ff', and PostgreSQL joins 'a' 'b' only across a line break.
            let strict = x.kind == Kind::Str && prev.is_some_and(|p| matches!(p.kind, Kind::Word | Kind::Str));
            x.kind == y.kind && x.s == y.s && (!strict || (x.gap == y.gap && x.nl == y.nl))
        })
}

#[derive(Debug)]
enum Node<'a> {
    U(Unit<'a>),
    /// `( )`, `[ ]` or `CASE END`
    G(Unit<'a>, Vec<Node<'a>>, Unit<'a>),
}

impl Node<'_> {
    fn is(&self, w: &str) -> bool {
        matches!(self, Node::U(u) if u.is(w))
    }
    fn any(&self, w: &[&str]) -> bool {
        matches!(self, Node::U(u) if u.any(w))
    }
    fn paren(&self) -> Option<&Vec<Self>> {
        match self {
            Node::G(o, k, _) if o.s == "(" => Some(k),
            _ => None,
        }
    }
    fn comment(&self) -> bool {
        matches!(self, Node::U(u) if u.kind == Kind::Comment)
    }
    /// A comment on a line of its own.
    fn own_line(&self) -> bool {
        matches!(self, Node::U(u) if u.kind == Kind::Comment && u.nl)
    }
    fn comma(&self) -> bool {
        matches!(self, Node::U(u) if u.p(","))
    }
}

/// Build the tree. `None` when brackets do not match up.
fn parse<'a>(u: &[Unit<'a>]) -> Option<Vec<Node<'a>>> {
    let mut stack: Vec<(Unit, Vec<Node>)> = vec![];
    let mut cur = vec![];
    for (i, &x) in u.iter().enumerate() {
        let name = i > 0 && u[i - 1].p(".");
        if x.p("(") || x.p("[") || (x.is("case") && !name) {
            stack.push((x, std::mem::take(&mut cur)));
            if stack.len() > 100 {
                return None;
            }
        } else if x.p(")") || x.p("]") || (x.is("end") && !name && stack.last().is_some_and(|s| s.0.is("case"))) {
            let (open, outer) = stack.pop()?;
            let ok = match open.s {
                "(" => x.s == ")",
                "[" => x.s == "]",
                _ => x.is("end"),
            };
            if !ok {
                return None;
            }
            let kids = std::mem::replace(&mut cur, outer);
            cur.push(Node::G(open, kids, x));
        } else {
            cur.push(Node::U(x));
        }
    }
    stack.is_empty().then_some(cur)
}

/// Words that cannot be a name or a value, so an operator after one has no left side and a
/// bracket after one is not a function call.
const RESERVED: &[&str] = &[
    "all", "and", "any", "as", "asc", "between", "by", "case", "check", "conflict", "cross", "default", "desc", "distinct",
    "do", "else", "except", "exists", "filter", "for", "from", "group", "having", "ilike", "in", "inner", "intersect",
    "into", "is", "join", "key", "lateral", "like", "limit", "materialized", "not", "offset", "on", "only", "or", "order",
    "outer", "over", "partition", "primary", "recursive", "references", "regexp", "returning", "rlike", "select", "set",
    "similar", "some", "table", "then", "union", "unique", "using", "values", "when", "where", "with", "within",
];

fn word(u: &Unit, list: &[&str]) -> bool {
    u.any(list)
}

struct Printer<'a> {
    out: String,
    col: usize,
    /// The line has nothing but indentation so far.
    fresh: bool,
    /// Something needs a line break before anything else is written, such as a `--` comment.
    pending: bool,
    /// Where such a line continues.
    ind: usize,
    /// Everything has to go on one line; set `bad` if it cannot.
    flat: bool,
    bad: bool,
    last: Option<Unit<'a>>,
    /// The last operator had no left side, as in `-1`.
    unary: bool,
    after_dot: bool,
}

impl<'a> Printer<'a> {
    fn new() -> Self {
        Self { out: String::new(), col: 0, fresh: true, pending: false, ind: 0, flat: false, bad: false, last: None, unary: false, after_dot: false }
    }

    /// The width of `f` on one line, or `None` when it needs several.
    fn width(&self, f: impl FnOnce(&mut Self)) -> Option<usize> {
        let mut p = Printer { flat: true, last: self.last, unary: self.unary, after_dot: self.after_dot, fresh: self.fresh, pending: self.pending && self.flat, ..Printer::new() };
        f(&mut p);
        (!p.bad).then_some(p.col)
    }
    fn fits(&self, nodes: &[Node<'a>]) -> bool {
        let start = if self.pending { self.ind } else { self.col };
        self.width(|p| p.expr(nodes)).is_some_and(|w| start + w <= WIDTH)
    }

    fn nl(&mut self, indent: usize) {
        self.bad |= self.flat;
        self.pending = false;
        self.out.truncate(self.out.trim_end_matches(' ').len());
        if !self.out.is_empty() {
            self.out.push('\n');
        }
        self.out.extend(std::iter::repeat_n(' ', indent));
        self.col = indent;
        self.fresh = true;
    }

    /// Put a space here, whatever comes next.
    fn gap(&mut self) {
        if !self.fresh && !self.pending {
            self.out.push(' ');
            self.col += 1;
            self.fresh = true;
        }
    }

    /// Does the last piece end a value, so that an operator can follow?
    fn value(&self) -> bool {
        self.last.is_some_and(|l| match l.kind {
            Kind::Word => self.after_dot || !word(&l, RESERVED),
            Kind::Ident | Kind::Str | Kind::Number => true,
            // The star of `select *`
            Kind::Op => l.s == "*" && self.unary,
            Kind::Punct => matches!(l.s, ")" | "]"),
            Kind::Comment => false,
        })
    }

    fn space(&self, u: &Unit) -> bool {
        let Some(l) = self.last else { return false };
        if l.p("(") || l.p("[") || u.p(")") || u.p("]") || u.p(",") {
            return false;
        }
        if l.p(",") || l.kind == Kind::Comment || u.kind == Kind::Comment {
            return true;
        }
        if l.p(".") || u.p(".") {
            return u.gap;
        }
        if l.s == "::" || u.s == "::" {
            return false;
        }
        if u.kind == Kind::Op {
            // Right after `:` or `@`, as in the slice a[1:-1]
            return l.kind != Kind::Punct || l.p(")") || l.p("]") || u.gap;
        }
        if l.kind == Kind::Op {
            return match l.s {
                "*" => true,
                "-" | "+" if self.unary => false,
                _ if self.unary => u.gap,
                _ => true,
            };
        }
        if u.p("(") {
            // `count (*)` and `count(*)` can differ in MySQL, so calls stay as typed.
            return if l.kind == Kind::Word && !self.after_dot && word(&l, RESERVED) { u.gap || !word(&l, &["values", "any", "all", "some", "default", "key", "set"]) } else { u.gap };
        }
        if u.p("[") {
            return u.gap;
        }
        if (l.kind == Kind::Punct && !matches!(l.s, ")" | "]")) || u.kind == Kind::Punct {
            return u.gap;
        }
        u.gap || !(l.kind == Kind::Word && u.kind == Kind::Str)
    }

    fn put(&mut self, u: Unit<'a>) {
        let joined = u.nl && u.kind == Kind::Str && self.last.is_some_and(|l| l.kind == Kind::Str);
        if self.pending || joined || (u.kind == Kind::Comment && u.nl && !self.fresh) {
            self.nl(self.ind);
        }
        if !self.fresh && self.space(&u) {
            self.out.push(' ');
            self.col += 1;
        }
        if u.kind == Kind::Op {
            self.unary = !self.value();
        }
        self.after_dot = self.last.is_some_and(|l| l.p("."));
        self.out += u.s;
        match u.s.rfind('\n') {
            Some(i) => {
                self.bad |= self.flat;
                self.col = u.s[i + 1..].chars().count();
            }
            None => self.col += u.s.chars().count(),
        }
        self.fresh = false;
        self.last = Some(u);
        if u.kind == Kind::Comment && (u.nl || u.line_comment()) {
            self.pending = true;
            self.bad |= self.flat;
        }
    }

    /// Run `f` with lines continuing at column `ind`.
    fn at(&mut self, ind: usize, f: impl FnOnce(&mut Self)) {
        let old = std::mem::replace(&mut self.ind, ind);
        f(self);
        self.ind = old;
    }

    /// The column where the next piece will start.
    fn next(&self) -> usize {
        if self.pending { self.ind } else { self.col + usize::from(!self.fresh) }
    }

    fn expr(&mut self, nodes: &[Node<'a>]) {
        for n in nodes {
            if self.bad {
                return;
            }
            match n {
                Node::U(u) => self.put(*u),
                Node::G(o, k, c) if o.s == "(" || o.s == "[" => self.group(*o, k, *c),
                Node::G(o, k, c) => self.case(*o, k, *c),
            }
        }
    }

    fn group(&mut self, open: Unit<'a>, kids: &[Node<'a>], close: Unit<'a>) {
        self.put(open);
        let c = self.col;
        let query = is_query(kids);
        if self.flat {
            self.bad |= query && !simple(kids);
            self.expr(kids);
            self.bad |= query && self.col > c + SHORT;
        } else if query {
            let short = simple(kids) && self.width(|p| p.expr(kids)).is_some_and(|w| w <= SHORT && c + w <= WIDTH);
            self.at(c, |p| if short { p.expr(kids) } else { p.query(kids, c) });
        } else if self.fits(kids) {
            self.expr(kids);
        } else if kids.first().is_some_and(|n| n.any(&["partition", "order"])) {
            self.at(c, |p| p.query(kids, c));
        } else if kids.iter().any(|n| n.any(&["and", "or"])) && !kids.iter().any(Node::comma) {
            self.at(c, |p| p.logical(kids, c, 0));
        } else {
            self.at(c, |p| p.fill(kids, c));
        }
        if self.pending {
            self.nl(c.saturating_sub(1));
        }
        self.put(close);
    }

    fn case(&mut self, open: Unit<'a>, kids: &[Node<'a>], close: Unit<'a>) {
        let at = self.next();
        self.put(open);
        // The width of " end" is not in `fits`.
        if self.flat || self.width(|p| p.expr(kids)).is_some_and(|w| self.col + w + 4 <= WIDTH) {
            self.expr(kids);
            self.put(close);
            return;
        }
        for part in cut(kids, |k, i| k[i].any(&["when", "else"])) {
            if part[0].any(&["when", "else"]) {
                self.nl(at + 4);
            }
            self.at(at + 8, |p| p.expr(part));
        }
        self.nl(at + 4);
        self.put(close);
    }

    /// Items separated by commas: on one line if they fit, otherwise one below the other.
    fn list(&mut self, nodes: &[Node<'a>], always: bool) {
        let c = self.next();
        let items = items(nodes);
        let one = items.len() < 2 || (!always && self.fits(nodes));
        self.at(c, |p| {
            for (i, it) in items.iter().enumerate() {
                if i > 0 && !one {
                    p.nl(c);
                }
                p.expr(it);
            }
        });
    }

    /// Items separated by commas, as many on each line as fit.
    fn fill(&mut self, nodes: &[Node<'a>], c: usize) {
        for (i, it) in items(nodes).iter().enumerate() {
            if i > 0 && !self.pending && !self.width(|p| p.expr(it)).is_some_and(|w| self.col + w <= WIDTH) {
                self.nl(c);
            }
            self.expr(it);
        }
    }

    /// A condition with each AND and OR on a new line, right-aligned with a word of length `head`.
    fn logical(&mut self, nodes: &[Node<'a>], base: usize, head: usize) {
        let mut between = false;
        for (i, n) in nodes.iter().enumerate() {
            if n.is("between") {
                between = true;
            } else if n.any(&["and", "or"]) && i > 0 {
                if between && n.is("and") {
                    between = false;
                } else {
                    let len = if n.is("and") { 3 } else { 2 };
                    self.nl(base + head.saturating_sub(len));
                }
            }
            self.expr(std::slice::from_ref(n));
        }
    }

    /// Tables, with every join on its own line.
    fn tables(&mut self, nodes: &[Node<'a>], base: usize) {
        let parts = cut(nodes, join_at);
        for (i, part) in parts.iter().enumerate() {
            if i == 0 && !join_at(part, 0) {
                self.list(part, false);
                continue;
            }
            let c = base + 9;
            self.nl(c);
            let on = part.iter().position(|n| n.is("on")).unwrap_or(part.len());
            self.at(c + 5, |p| {
                p.expr(&part[..on]);
                if on < part.len() {
                    if !p.fits(&part[on..]) {
                        p.nl(c + 5);
                        if !p.fits(&part[on..]) {
                            return p.logical(&part[on..], c + 5, 2);
                        }
                    }
                    p.expr(&part[on..]);
                }
            });
        }
    }

    /// A whole query with its clauses starting at column `base`.
    fn query(&mut self, nodes: &[Node<'a>], base: usize) {
        let mut done: Option<Clause> = None;
        let mut i = 0;
        let mut first = true;
        while i < nodes.len() {
            let (clause, head) = starts(nodes, i, done).unwrap_or((Clause::Other, 0));
            let mut end = i + head;
            let old = done;
            done = Some(clause);
            while end < nodes.len() && starts(nodes, end, done).is_none() {
                end += 1;
            }
            // Comments on their own line belong to what follows them.
            let mut body = end;
            while end < nodes.len() && body > i + head && nodes[body - 1].own_line() {
                body -= 1;
            }
            let same_line = clause == Clause::Offset && old == Some(Clause::Limit) && !self.pending;
            if !first && !same_line {
                self.nl(base);
            }
            self.at(base, |p| p.expr(&nodes[i..i + head]));
            let width = self.col - base.min(self.col);
            let rest = &nodes[i + head..body];
            match clause {
                Clause::With => self.at(base, |p| p.list(rest, true)),
                Clause::Select | Clause::By | Clause::Returning => self.list(rest, false),
                Clause::Values | Clause::Set => {
                    self.gap();
                    self.list(rest, true);
                }
                Clause::From | Clause::Update => self.tables(rest, base),
                Clause::Where => self.at(base + width + 1, |p| p.logical(rest, base, width)),
                Clause::Insert => {
                    let names = rest.iter().position(|n| n.paren().is_some()).unwrap_or(rest.len());
                    self.expr(&rest[..names]);
                    if names < rest.len() {
                        self.gap();
                    }
                    self.expr(&rest[names..]);
                }
                Clause::Union if !rest.is_empty() => {
                    self.nl(base);
                    self.expr(rest);
                }
                _ => self.at(base + 4, |p| p.expr(rest)),
            }
            if body < end {
                self.nl(base);
                self.at(base, |p| p.expr(&nodes[body..end]));
            }
            i = end;
            first = false;
        }
    }

    /// CREATE TABLE with one column per line and the types lined up.
    fn create_table(&mut self, nodes: &[Node<'a>], at: usize) {
        let Node::G(open, kids, close) = &nodes[at] else { return };
        self.expr(&nodes[..at]);
        self.nl(0);
        self.put(*open);
        let items = items(kids);
        let name = |it: &[Node<'a>]| match it {
            [Node::U(u), Node::U(_), ..]
                if matches!(u.kind, Kind::Word | Kind::Ident)
                    && !word(u, &["primary", "foreign", "unique", "constraint", "check", "key", "index", "exclude", "like", "fulltext", "spatial"]) =>
            {
                Some(u.s.chars().count())
            }
            _ => None,
        };
        let widest = items.iter().filter_map(|it| name(it)).filter(|&w| w <= 40).max().unwrap_or(0);
        self.at(4, |p| {
            for it in items {
                p.nl(4);
                if let Some(w) = name(it) {
                    p.expr(&it[..1]);
                    p.out.extend(std::iter::repeat_n(' ', widest.saturating_sub(w)));
                    p.col += widest.saturating_sub(w);
                    p.expr(&it[1..]);
                } else {
                    p.expr(it);
                }
            }
        });
        self.nl(0);
        self.put(*close);
        self.expr(&nodes[at + 1..]);
    }
}

fn is_query(k: &[Node]) -> bool {
    let k = &k[k.iter().take_while(|n| n.comment()).count()..];
    k.first().is_some_and(|n| {
        n.any(&["select", "with"])
            || (n.is("values") && k.get(1).is_some_and(|n| n.paren().is_some()))
            || (n.any(&["insert", "delete"]) && k.get(1).is_some_and(|n| n.any(&["into", "from"])))
            || (n.is("update") && k.iter().any(|n| n.is("set")))
            // (select ..) union (select ..)
            || (n.paren().is_some_and(|k| is_query(k)) && k.iter().any(|n| n.any(&["union", "intersect", "except"])))
    })
}

/// A query worth keeping on one line: a single SELECT with little to it.
fn simple(k: &[Node]) -> bool {
    k.first().is_some_and(|n| n.is("select"))
        && !k.iter().any(|n| n.any(&["join", "union", "intersect", "except", "group", "having"]) || n.paren().is_some_and(|k| is_query(k)))
}

/// Split before every position where `at` holds.
fn cut<'n, 'a>(nodes: &'n [Node<'a>], at: impl Fn(&[Node<'a>], usize) -> bool) -> Vec<&'n [Node<'a>]> {
    let mut out = vec![];
    let mut start = 0;
    for i in 1..nodes.len() {
        if at(nodes, i) && (i == 1 || !at(nodes, i - 1) || nodes[i - 1].comment()) {
            out.push(&nodes[start..i]);
            start = i;
        }
    }
    if start < nodes.len() {
        out.push(&nodes[start..]);
    }
    out
}

/// Split after commas. A comment behind a comma stays with the item in front of it.
fn items<'n, 'a>(nodes: &'n [Node<'a>]) -> Vec<&'n [Node<'a>]> {
    let mut out = vec![];
    let mut start = 0;
    let mut i = 0;
    while i < nodes.len() {
        i += 1;
        if nodes[i - 1].comma() {
            while i < nodes.len() && nodes[i].comment() && !nodes[i].own_line() {
                i += 1;
            }
            out.push(&nodes[start..i]);
            start = i;
        }
    }
    if start < nodes.len() {
        out.push(&nodes[start..]);
    }
    out
}

/// Is there a join at `i`, counting its first word, such as LEFT?
fn join_at(n: &[Node], i: usize) -> bool {
    let mut j = i;
    while n.get(j).is_some_and(|n| n.any(&["natural", "left", "right", "full", "inner", "cross", "outer"])) {
        j += 1;
    }
    n.get(j).is_some_and(|n| n.is("join") || (j == i && n.is("straight_join")))
        || (j > i && n[j - 1].is("cross") && n.get(j).is_some_and(|n| n.is("apply")))
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Clause {
    With,
    Select,
    From,
    Where,
    By,
    Limit,
    Offset,
    Insert,
    Values,
    Update,
    Set,
    Delete,
    Returning,
    Union,
    /// ON CONFLICT and ON DUPLICATE KEY, where SET and VALUES mean something else
    Upsert,
    Other,
}

/// Does a clause start at `i`, and how many nodes make up its keywords?
fn starts(n: &[Node], i: usize, done: Option<Clause>) -> Option<(Clause, usize)> {
    use Clause::*;
    let is = |k: usize, w: &str| n.get(i + k).is_some_and(|n| n.is(w));
    let any = |k: usize, w: &[&str]| n.get(i + k).is_some_and(|n| n.any(w));
    let Node::U(u) = &n[i] else { return None };
    if u.kind != Kind::Word {
        return None;
    }
    // After a dot, an operator or a comma it is a name.
    let prev = n[..i].iter().rev().find(|n| !n.comment());
    if let Some(Node::U(p)) = prev
        && (p.p(".") || p.p(",") || p.p(":") || p.p("@") || (p.kind == Kind::Op && p.s != "*") || p.any(&["as", "and", "or", "not"]) && !any(0, &["select", "with", "values"]))
    {
        return None;
    }
    // `order by offset`
    if any(0, &["limit", "offset", "fetch", "window", "rows", "range", "groups"]) && prev.is_some_and(|p| p.any(&["by", "where", "having", "on", "select", "distinct", "from"])) {
        return None;
    }
    let begin = matches!(done, None | Some(With | Other));
    let query = matches!(done, Some(Select | From | Where | By | Limit | Offset | Union | Other | Update | Set | Delete | Upsert | Values));
    let len = |c, l| Some((c, l));
    match u.s.to_ascii_lowercase().as_str() {
        "with" if matches!(done, None | Some(Insert)) || (done == Some(Other) && prev.is_some_and(|p| p.any(&["as", "explain", "analyze", "verbose"]))) => len(With, 1 + usize::from(is(1, "recursive"))),
        "select" => {
            let mut l = 1;
            while any(l, &["distinct", "distinctrow", "all", "sql_no_cache", "sql_calc_found_rows", "straight_join", "high_priority"]) {
                l += 1;
            }
            if is(l, "on") && n.get(i + l + 1).is_some_and(|n| n.paren().is_some()) {
                l += 2;
            }
            len(Select, l)
        }
        // IS DISTINCT FROM is not the FROM clause.
        "from" if !prev.is_some_and(|p| p.is("distinct")) && matches!(done, Some(Select | Delete | Set | Update)) => len(From, 1),
        "using" if done == Some(From) && n[..i].iter().any(|n| n.is("delete")) && !n[..i].iter().any(|n| n.is("join")) => len(From, 1),
        "where" | "having" if query => len(Where, 1),
        "group" | "order" | "partition" if is(1, "by") => len(By, 2),
        "limit" if query => len(Limit, 1),
        "offset" if query && done != Some(Select) => len(Offset, 1),
        "fetch" if query && any(1, &["first", "next"]) => len(Other, 1),
        "for" if query && any(1, &["update", "share", "no", "key"]) => len(Other, 2),
        "lock" if query && is(1, "in") => len(Other, 1),
        "window" if matches!(done, Some(From | Where | By)) && is(2, "as") => len(Returning, 1),
        "rows" | "range" | "groups" if done == Some(By) && any(1, &["between", "unbounded", "current"]) => len(Other, 1),
        "union" | "intersect" | "except" if query => len(Union, 1 + usize::from(any(1, &["all", "distinct"]))),
        "insert" | "replace" if begin => {
            let mut l = 1;
            while any(l, &["low_priority", "delayed", "high_priority", "ignore", "into"]) {
                l += 1;
            }
            (l > 1 || is(0, "insert")).then_some((Insert, l))
        }
        "values" if matches!(done, None | Some(Insert | Union)) => len(Values, 1),
        "update" if begin && n[i..].iter().any(|n| n.is("set")) => len(Update, 1),
        "set" if matches!(done, Some(Update | Insert)) => len(Set, 1),
        "delete" if begin => len(if is(1, "from") { From } else { Delete }, 1 + usize::from(is(1, "from"))),
        "returning" if done.is_some() => len(Returning, 1),
        "on" if any(1, &["conflict", "duplicate"]) => len(Upsert, 2),
        _ => None,
    }
}

/// One statement without its terminator. `None` means it is better left alone.
fn statement(src: &str, d: Dialect) -> Option<String> {
    let u = units(src, d);
    let toks = sql::tokenize(src, d);
    // The bodies of routines are programs, not queries, and `\` starts a psql command.
    if u.first()?.is("create") && sql::creates_routine(src, &toks, d) || u.iter().any(|u| u.p("\\") || u.p(";")) {
        return None;
    }
    let nodes = parse(&u)?;
    // What a SQLite module makes of its arguments is its own business.
    if nodes[0].is("create") && nodes.get(1).is_some_and(|n| n.is("virtual")) {
        return None;
    }
    let mut p = Printer::new();
    let has = |w: &str| nodes.iter().position(|n| n.is(w));
    let table = has("table").filter(|_| nodes[0].is("create")).and_then(|t| {
        let at = nodes.iter().position(|n| n.paren().is_some())?;
        let plain = at > t && !nodes[t..at].iter().any(|n| n.any(&["as", "partition", "like", "select"]));
        let rest = nodes[at + 1..].iter().any(|n| n.any(&["select", "with"]) || n.comment());
        (plain && !rest && !is_query(nodes[at].paren()?)).then_some(at)
    });
    let view = nodes[0].is("create") && has("as").is_some_and(|a| nodes.get(a + 1).is_some_and(|n| n.any(&["select", "with"])));
    let explain = nodes[0].any(&["explain", "describe", "desc"]) && nodes.iter().any(|n| n.any(&["select", "with", "insert", "update", "delete"]));
    if let Some(at) = table {
        p.create_table(&nodes, at);
    } else if view || explain || is_query(&nodes) || nodes[0].any(&["insert", "update", "delete", "replace"]) || nodes[0].paren().is_some() {
        p.query(&nodes, 0);
    } else {
        // Anything else only gets its spacing tidied.
        for x in &u {
            if x.nl {
                p.nl(x.col);
            }
            p.put(*x);
        }
    }
    let out = p.out.trim_end().to_string();
    same(&u, &units(&out, d)).then_some(out)
}

#[cfg(test)]
mod tests {
    use super::Dialect::*;
    use super::*;

    fn pg(s: &str) -> String {
        check(s, Postgres)
    }
    fn my(s: &str) -> String {
        check(s, MySql)
    }
    /// Formatting twice must change nothing more.
    fn check(s: &str, d: Dialect) -> String {
        let a = format(s, d, 0..0);
        assert_eq!(format(&a, d, 0..0), a, "not stable");
        let strip = |s: &str| s.split_whitespace().collect::<String>();
        assert_eq!(strip(&a), strip(s), "text changed");
        a
    }

    #[test]
    fn queries() {
        assert_eq!(pg("select *from users where id=552180"), "select *\nfrom users\nwhere id = 552180");
        assert_eq!(
            pg("SELECT u.id,u.name , count( * ) FROM users u left  join orders o on o.user_id=u.id and o.ok inner join x using(id) where u.a>-1 and u.b between 1 and 2 or not u.c group by u.id,u.name having count(*)>1 and true order by 3 desc nulls last,1 limit 10 offset 5;"),
            "SELECT u.id, u.name, count(*)
FROM users u
         left join orders o on o.user_id = u.id and o.ok
         inner join x using (id)
where u.a > -1
  and u.b between 1 and 2
   or not u.c
group by u.id, u.name
having count(*) > 1
   and true
order by 3 desc nulls last, 1
limit 10 offset 5;"
        );
        assert_eq!(pg("select 1"), "select 1");
        assert_eq!(pg("(select 1) union all (select 2) order by 1"), "(select 1)\nunion all\n(select 2)\norder by 1");
        assert_eq!(pg("select a from b union select c from d"), "select a\nfrom b\nunion\nselect c\nfrom d");
        assert_eq!(pg("select a is distinct from b from t for update skip locked"), "select a is distinct from b\nfrom t\nfor update skip locked");
        assert_eq!(pg("select distinct on (a) a, extract(year from b) from t"), "select distinct on (a) a, extract(year from b)\nfrom t");
    }

    #[test]
    fn subqueries() {
        assert_eq!(
            pg("with a as (select id, name from users where active and created_at > now() - interval '1 day'), b(x) as (select 1) select * from a, (select id, count(*) n from orders group by id) o where a.id in (select id from b) and exists(select 1)"),
            "with a as (select id, name
           from users
           where active
             and created_at > now() - interval '1 day'),
     b(x) as (select 1)
select *
from a,
     (select id, count(*) n
      from orders
      group by id) o
where a.id in (select id from b)
  and exists (select 1)"
        );
    }

    #[test]
    fn long_lines() {
        assert_eq!(
            pg("select first_name, last_name, email_address, telephone_number, date_of_birth, postal_code, country_name from t"),
            "select first_name,\n       last_name,\n       email_address,\n       telephone_number,\n       date_of_birth,\n       postal_code,\n       country_name\nfrom t"
        );
        assert_eq!(
            pg("select case when status = 'waiting for payment' then 'unpaid order' when status = 'sent to customer' then 'done' else 'x' end as state, id from t"),
            "select case
           when status = 'waiting for payment' then 'unpaid order'
           when status = 'sent to customer' then 'done'
           else 'x'
           end as state,
       id
from t"
        );
        assert_eq!(pg("select case a when 1 then 2 end from t"), "select case a when 1 then 2 end\nfrom t");
        let ids: Vec<String> = (1000..1060).map(|n| n.to_string()).collect();
        let s = pg(&format!("select 1 from t where id in ({})", ids.join(",")));
        assert!(s.lines().all(|l| l.len() <= WIDTH) && s.lines().count() < 10, "{s}");
    }

    #[test]
    fn writes() {
        assert_eq!(
            pg("insert into t(a,b) values(1,'x'),(2,now()) on conflict(a) do update set b=excluded.b returning id"),
            "insert into t (a, b)\nvalues (1, 'x'),\n       (2, now())\non conflict (a) do update set b = excluded.b\nreturning id"
        );
        assert_eq!(pg("update t set a=1,b=a+2 from x where t.id=x.id"), "update t\nset a = 1,\n    b = a + 2\nfrom x\nwhere t.id = x.id");
        assert_eq!(pg("delete from t where a=1"), "delete from t\nwhere a = 1");
        assert_eq!(my("delete a from a join b on a.x=b.x where b.y"), "delete a\nfrom a\n         join b on a.x = b.x\nwhere b.y");
        assert_eq!(my("insert into t (a) select b from c on duplicate key update a=values(a)"), "insert into t (a)\nselect b\nfrom c\non duplicate key update a = values(a)");
        assert_eq!(my("replace into t values (1)"), "replace into t\nvalues (1)");
    }

    #[test]
    fn definitions() {
        assert_eq!(
            pg("create table if not exists s.t(id bigint primary key,full_name varchar(20) not null default 'x', price numeric(10,2), constraint u unique(id,full_name))"),
            "create table if not exists s.t\n(\n    id        bigint primary key,\n    full_name varchar(20) not null default 'x',\n    price     numeric(10, 2),\n    constraint u unique (id, full_name)\n)"
        );
        assert_eq!(pg("create view v as select a from b"), "create view v as\nselect a\nfrom b");
        assert_eq!(pg("create index i on t(a,b)"), "create index i on t(a, b)");
        assert_eq!(pg("alter table t\n    add a int,\n    drop b"), "alter table t\n    add a int,\n    drop b");
        // Routine bodies are left alone.
        let f = "create function f()  returns int as $$ begin  return 1; end $$ language plpgsql";
        assert_eq!(pg(f), f);
        let s = "DELIMITER //\ncreate procedure q()  begin select  1; end//\nDELIMITER ;\nselect 2";
        assert_eq!(my(s), s);
    }

    #[test]
    fn operators_keep_their_meaning() {
        assert_eq!(pg("select a->>'x',b::int,-1,a-1,a - -1,- 2,1e-5,.5,t.*,a[1:2],array[1,2],$1,x'ff',date '2020-01-01',:p"), ["select a ->> 'x'", "b::int", "-1", "a - 1", "a - -1", "-2", "1e-5", ".5", "t.*", "a[1:2]", "array[1, 2]", "$1", "x'ff'", "date '2020-01-01'", ":p"].join(",\n       "));
        assert_eq!(pg("select a@>b,a||b,a!=b,a*b,(a)-(b),a<-1,not a"), "select a @> b, a || b, a != b, a * b, (a) - (b), a < -1, not a");
        assert_eq!(pg("select U&'\\0041', 'a'\n'b'"), "select U&'\\0041',\n       'a'\n       'b'");
        assert_eq!(my("select @a:=1,@@global.x,a--1,a->'$.b',a<=>b,`x y`.`z`, count(*)"), "select @a := 1, @@global.x, a - -1, a -> '$.b', a <=> b, `x y`.`z`, count(*)");
        assert_eq!(my("grant all on db.* to 'root'@'localhost'"), "grant all on db.* to 'root'@'localhost'");
        // A column may share a name with a keyword.
        assert_eq!(my("select t.limit, offset from t order by offset"), "select t.limit, offset\nfrom t\norder by offset");
    }

    #[test]
    fn sqlite() {
        let lite = |s: &str| check(s, Sqlite);
        assert_eq!(
            lite("insert or replace into [my t](a,b) values(?1,x'ff'),(:a,-1) on conflict(a) do update set b=excluded.b returning rowid"),
            "insert or replace into [my t] (a, b)\nvalues (?1, x'ff'),\n       (:a, -1)\non conflict (a) do update set b = excluded.b\nreturning rowid"
        );
        assert_eq!(lite("select a->>'$.x',b==1,`c d`,a||b from t where a is not b and c glob 'x*'"), "select a ->> '$.x', b == 1, `c d`, a || b\nfrom t\nwhere a is not b\n  and c glob 'x*'");
        assert_eq!(lite("create table t(id integer primary key,name text) strict,without rowid"), "create table t\n(\n    id   integer primary key,\n    name text\n) strict, without rowid");
        for s in ["create trigger x after insert on t begin  update t set a=1;  end", "create virtual table f using fts5(a,  content='')"] {
            assert_eq!(lite(s), s);
        }
        assert_eq!(lite("pragma  table_info( t )"), "pragma table_info(t)");
    }

    #[test]
    fn comments_survive() {
        assert_eq!(
            pg("-- top\nselect a, -- first\nb /* two */, c -- last\n-- about the table\nfrom t where a=1 -- one\nand b=2;  -- end\nselect 2"),
            "-- top
select a, -- first
       b /* two */,
       c -- last
-- about the table
from t
where a = 1 -- one
  and b = 2;  -- end
select 2"
        );
        assert_eq!(my("select /*+ NO_CACHE */ a from t # x\n"), "select /*+ NO_CACHE */ a\nfrom t # x\n");
    }

    #[test]
    fn scripts_and_selections() {
        assert_eq!(pg("select 1;select 2 ;\n\n\n\n\n  select 3 ;"), "select 1;\nselect 2;\n\n\nselect 3;");
        assert_eq!(format("select  1;\nselect  2;\nselect  3;", Postgres, 12..14), "select  1;\nselect 2;\nselect  3;");
        for (a, b) in [("select a from t where x=1", "select a\nfrom t\nwhere x = 1")] {
            assert_eq!(moved(a, b, a.find("t where").unwrap() + 1), b.find("\nwhere").unwrap());
            assert_eq!(moved(a, b, a.len()), b.len());
            assert_eq!(moved(a, b, 0), 0);
        }
    }

    #[test]
    fn big_input_is_quick() {
        let t = std::time::Instant::now();
        let rows = (0..30_000).map(|n| format!("({n},'name {n}',null)")).collect::<Vec<_>>().join(",");
        assert_eq!(pg(&format!("insert into t(a,b,c) values {rows}")).lines().count(), 30_001);
        for (a, b) in [("(", ")"), ("case when 1 then ", " end"), ("(select ", ")"), ("f(case when (select ", ") then 1 end)")] {
            pg(&format!("select {}1{}", a.repeat(45), b.repeat(45)));
        }
        assert!(t.elapsed().as_secs() < 20, "{:?}", t.elapsed());
    }

    /// Cut real queries off at every character: nothing may be lost, and nothing may panic.
    #[test]
    fn half_typed_sql() {
        let all = "with a as (select case when x then 'é' else \"q\" end from t -- c\n where b in (1,2)) insert into t(a) values (1,e'\\'') on conflict do nothing; update t set a=b->>'x' /* z */ where a[1]=$1::int; create table t(id int, primary key(id)); delete from `x`;select 1.5e-3--1";
        for d in [Postgres, MySql, Sqlite] {
            for (i, _) in all.char_indices() {
                check(&all[..i], d);
                check(&all[i..], d);
            }
        }
    }
}
