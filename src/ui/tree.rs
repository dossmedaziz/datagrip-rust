//! The database explorer.

use super::dialogs::{Dialog, NewTable};
use super::theme::{Icon, chevron, icon, palette};
use super::{App, Load, TableKey};
use crate::config::ConnConfig;
use crate::db::meta::{self, Kind, Object};
use crate::sql::{Dialect, qualified, quote_ident};
use eframe::egui::{self, Align2, Color32, FontId, Rect, Sense, Stroke, Ui, pos2, vec2};
use std::{collections::HashSet, sync::Arc};

const ROW: f32 = 23.0;

#[derive(Default)]
pub(crate) struct TreeState {
    expanded: HashSet<String>,
    selected: String,
    filter: String,
    /// Connection and database of the selected row.
    at: Option<(String, String)>,
}

impl TreeState {
    pub fn open(&mut self, path: &str) {
        self.expanded.insert(path.to_string());
    }
    pub fn target(&self, conns: &[Arc<ConnConfig>]) -> Option<(String, String)> {
        self.at.clone().filter(|a| conns.iter().any(|c| c.id == a.0)).or_else(|| (conns.len() == 1).then(|| (conns[0].id.clone(), String::new())))
    }
}

enum Node {
    Conn(Arc<ConnConfig>),
    Db,
    Schema(String),
    Group,
    Object(String, Object),
    Column(TableKey, String),
    Note(bool),
}

struct Row {
    path: String,
    depth: usize,
    label: String,
    detail: String,
    icon: Option<Icon>,
    expandable: bool,
    conn: String,
    db: String,
    node: Node,
}

fn size(b: i64) -> String {
    match b {
        b if b >= 1 << 30 => format!("{:.1} GB", b as f64 / (1u64 << 30) as f64),
        b if b >= 1 << 20 => format!("{} MB", b >> 20),
        b if b >= 1 << 10 => format!("{} KB", b >> 10),
        _ => String::new(),
    }
}

pub(crate) fn drop_sql(d: Dialect, schema: &str, o: &Object) -> String {
    let full = qualified(schema, &o.name, d);
    match (o.kind, d) {
        (Kind::Table, _) => format!("DROP TABLE {full}"),
        (Kind::View, _) => format!("DROP VIEW {full}"),
        (Kind::MatView, _) => format!("DROP MATERIALIZED VIEW {full}"),
        (Kind::Foreign, _) => format!("DROP FOREIGN TABLE {full}"),
        (Kind::Sequence, _) => format!("DROP SEQUENCE {full}"),
        (Kind::Routine, Dialect::Postgres) => format!("DROP ROUTINE {full}({})", o.info),
        (Kind::Routine, _) => format!("DROP {} {full}", o.info),
        (Kind::Trigger, _) => format!("DROP TRIGGER {full}"),
    }
}

/// In the order of the logos in assets/databases.png.
const KINDS: [&str; 4] = ["PostgreSQL", "MySQL", "MariaDB", "SQLite"];

impl App {
    fn kind(&self, c: &ConnConfig) -> usize {
        match c.dialect {
            Dialect::Postgres => 0,
            Dialect::MySql => 1 + self.state.mariadb.contains(&c.id) as usize,
            Dialect::Sqlite => 3,
        }
    }

    fn rows(&mut self) -> Vec<Row> {
        let mut out = vec![];
        let filter = self.tree.filter.trim().to_lowercase();
        let hit = |n: &str| filter.is_empty() || n.to_lowercase().contains(&filter);
        let open = |p: &str| self.tree.expanded.contains(p);
        let mut need_schemas = vec![];
        let mut need_tables = vec![];
        for c in &self.conns {
            let row = |path: String, depth: usize, label: &str, detail: String, icon: Option<Icon>, expandable: bool, db: &str, node: Node| Row {
                path, depth, label: label.to_string(), detail, icon, expandable, conn: c.id.clone(), db: db.to_string(), node,
            };
            let note = |path: &str, depth: usize, text: &str, bad: bool, db: &str| row(format!("{path}/!"), depth, text, String::new(), None, false, db, Node::Note(bad));
            let kind = KINDS[self.kind(c)];
            out.push(row(c.id.clone(), 0, &c.title(), kind.into(), None, true, "", Node::Conn(c.clone())));
            if !open(&c.id) {
                continue;
            }
            let dbs = match self.databases.get(&c.id) {
                Some(Load::Ok(d)) => d,
                Some(Load::Err(e)) => {
                    out.push(note(&c.id, 1, e, true, ""));
                    continue;
                }
                Some(Load::Loading) => {
                    out.push(note(&c.id, 1, "Connecting…", false, ""));
                    continue;
                }
                _ => continue,
            };
            for db in dbs {
                let dp = format!("{}/{db}", c.id);
                let loaded = self.schemas.get(&(c.id.clone(), db.clone()));
                let schemas = loaded.and_then(|l| l.ok());
                let matches = schemas.is_some_and(|s| s.iter().any(|s| s.objects.iter().any(|o| hit(&o.name))));
                let mut detail = String::new();
                if !filter.is_empty() && !matches && !hit(db) {
                    // Databases that were never opened: MySQL can search them over the same
                    // connection, PostgreSQL needs a new one, so leave that to the user.
                    let system = ["mysql", "sys", "information_schema", "performance_schema"].contains(&db.as_str());
                    match (loaded, c.dialect) {
                        (None, Dialect::MySql | Dialect::Sqlite) if !system => {
                            need_schemas.push((c.id.clone(), db.clone()));
                            continue;
                        }
                        (None, Dialect::Postgres) => detail = "open to search".into(),
                        _ => continue,
                    }
                }
                out.push(row(dp.clone(), 1, db, detail, Some(Icon::Database), true, db, Node::Db));
                if !open(&dp) && (filter.is_empty() || !matches) {
                    continue;
                }
                let schemas = match loaded {
                    Some(Load::Ok(s)) => s,
                    Some(Load::Err(e)) => {
                        out.push(note(&dp, 2, e, true, db));
                        continue;
                    }
                    Some(Load::Loading) => {
                        out.push(note(&dp, 2, "Loading…", false, db));
                        continue;
                    }
                    _ => {
                        need_schemas.push((c.id.clone(), db.clone()));
                        continue;
                    }
                };
                for s in schemas.iter() {
                    let mut depth = 2;
                    let mut sp = dp.clone();
                    if c.dialect == Dialect::Postgres {
                        if !filter.is_empty() && (s.system || !s.objects.iter().any(|o| hit(&o.name))) {
                            continue;
                        }
                        sp = format!("{dp}/{}", s.name);
                        // `public` starts open: a click on it closes it.
                        let is_open = open(&sp) != (s.name == "public");
                        out.push(row(sp.clone(), 2, &s.name, String::new(), Some(Icon::Schema), true, db, Node::Schema(s.name.clone())));
                        if !is_open && filter.is_empty() {
                            continue;
                        }
                        depth = 3;
                    }
                    let groups: [(&str, &[Kind], Icon); 5] = [
                        ("tables", &[Kind::Table, Kind::Foreign], Icon::Table),
                        ("views", &[Kind::View, Kind::MatView], Icon::View),
                        ("routines", &[Kind::Routine], Icon::Function),
                        ("sequences", &[Kind::Sequence], Icon::Sequence),
                        ("triggers", &[Kind::Trigger], Icon::Trigger),
                    ];
                    if s.objects.is_empty() {
                        out.push(note(&sp, depth, "No tables yet", false, db));
                    }
                    for (g, kinds, ic) in groups {
                        let items: Vec<&Object> = s.objects.iter().filter(|o| kinds.contains(&o.kind) && hit(&o.name)).collect();
                        if items.is_empty() {
                            continue;
                        }
                        let gp = format!("{sp}/:{g}");
                        let is_open = open(&gp) != (g == "tables");
                        out.push(row(gp.clone(), depth, g, items.len().to_string(), Some(Icon::Folder), true, db, Node::Group));
                        if !is_open && filter.is_empty() {
                            continue;
                        }
                        for o in items {
                            let op = format!("{gp}/{}{}", o.name, o.oid);
                            let has_cols = !matches!(o.kind, Kind::Routine | Kind::Sequence | Kind::Trigger);
                            let detail = match o.kind {
                                Kind::Routine => o.info.clone(),
                                Kind::Trigger => format!("on {}", o.info),
                                _ => size(o.bytes),
                            };
                            out.push(row(op.clone(), depth + 1, &o.name, detail, Some(ic), has_cols, db, Node::Object(s.name.clone(), o.clone())));
                            if !has_cols || !open(&op) {
                                continue;
                            }
                            let key: TableKey = (c.id.clone(), db.clone(), s.name.clone(), o.name.clone());
                            match self.tables.get(&key) {
                                Some(Load::Ok(t)) => {
                                    for col in &t.columns {
                                        let ic = if t.key.contains(&col.name) { Icon::Key } else { Icon::Column };
                                        let d = format!("{}{}", col.type_name, if col.nullable { "" } else { "  not null" });
                                        out.push(row(format!("{op}/{}", col.name), depth + 2, &col.name, d, Some(ic), false, db, Node::Column(key.clone(), col.name.clone())));
                                    }
                                    for i in &t.indexes {
                                        let d = if i.columns.is_empty() { i.definition.clone() } else { format!("({})", i.columns.join(", ")) };
                                        out.push(row(format!("{op}/#{}", i.name), depth + 2, &i.name, d, Some(Icon::Index), false, db, Node::Note(false)));
                                    }
                                }
                                Some(Load::Err(e)) => out.push(note(&op, depth + 2, e, true, db)),
                                _ => {
                                    need_tables.push(key);
                                    out.push(note(&op, depth + 2, "Loading…", false, db));
                                }
                            }
                        }
                    }
                }
            }
        }
        for (c, d) in need_schemas {
            self.load_schemas(&c, &d);
        }
        for k in need_tables {
            self.load_table(&k);
        }
        out
    }

    pub(crate) fn show_tree(&mut self, ui: &mut Ui) {
        let p = palette(ui);
        ui.add(egui::TextEdit::singleline(&mut self.tree.filter).hint_text("Find table").desired_width(f32::INFINITY));
        ui.add_space(2.0);
        let rows = self.rows();
        let mut act: Option<Box<dyn FnOnce(&mut App)>> = None;
        ui.spacing_mut().item_spacing.y = 0.0;
        egui::ScrollArea::vertical().auto_shrink([false, false]).show_rows(ui, ROW, rows.len(), |ui, range| {
            for r in &rows[range] {
                let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), ROW), Sense::hover());
                let resp = ui.interact(rect, ui.scope_id().with(&r.path), Sense::click());
                let selected = self.tree.selected == r.path;
                if selected {
                    ui.painter().rect_filled(rect, 4.0, p.select);
                } else if resp.hovered() {
                    ui.painter().rect_filled(rect, 4.0, p.raised);
                }
                let x = rect.min.x + 10.0 + r.depth as f32 * 13.0;
                let y = rect.center().y;
                let painter = ui.painter_at(rect);
                if r.expandable {
                    let base = self.tree.expanded.contains(&r.path);
                    let by_default = matches!(&r.node, Node::Schema(s) if s == "public") || (matches!(r.node, Node::Group) && r.label == "tables");
                    chevron(&painter, pos2(x, y), base != by_default, p.dim);
                }
                let col = match &r.node {
                    Node::Db => p.accent,
                    Node::Schema(_) => p.amber,
                    _ if r.icon == Some(Icon::Key) => p.amber,
                    _ => p.dim,
                };
                let mut tx = x + 10.0;
                if let Node::Conn(c) = &r.node {
                    let n = KINDS.len() as f32;
                    let k = self.kind(c) as f32 / n;
                    let at = Rect::from_center_size(pos2(x + 18.0, y), vec2(21.0, 21.0));
                    painter.image(self.db_logos.id(), at, Rect::from_min_max(pos2(k, 0.0), pos2(k + 1.0 / n, 1.0)), Color32::WHITE);
                    // Whether it is connected, on the corner of the logo
                    let dot = match self.databases.get(&c.id) {
                        Some(Load::Ok(_)) => Some(p.green),
                        Some(Load::Err(_)) => Some(p.red),
                        Some(Load::Loading) => Some(p.amber),
                        _ => None,
                    };
                    if let Some(dot) = dot {
                        let back = if selected { p.select } else if resp.hovered() { p.raised } else { ui.visuals().panel_fill };
                        painter.circle(at.max - vec2(3.5, 3.5), 3.6, dot, Stroke::new(1.4, back));
                    }
                    tx = x + 32.0;
                }
                if let Some(i) = r.icon {
                    icon(&painter, pos2(x + 17.0, y), i, col);
                    tx = x + 29.0;
                }
                let tcol = if matches!(r.node, Node::Note(true)) { p.red } else if matches!(r.node, Node::Note(false) | Node::Group) { p.dim } else { p.text };
                let label = r.label.replace('\n', " ");
                let end = painter.text(pos2(tx, y), Align2::LEFT_CENTER, &label, FontId::proportional(13.5), tcol).max.x;
                if !r.detail.is_empty() {
                    let clip = Rect::from_min_max(pos2(end + 8.0, rect.min.y), rect.max);
                    let g = painter.layout_no_wrap(r.detail.clone(), FontId::proportional(11.5), p.dim);
                    let at = (rect.max.x - 6.0 - g.size().x).max(clip.min.x);
                    ui.painter_at(clip.intersect(rect)).galley(pos2(at, y - g.size().y / 2.0), g, p.dim);
                }
                let resp = if matches!(r.node, Node::Note(true)) { resp.on_hover_text(&r.label) } else { resp };

                if resp.clicked() || resp.secondary_clicked() {
                    self.tree.selected = r.path.clone();
                    self.tree.at = Some((r.conn.clone(), r.db.clone()));
                }
                let on_arrow = resp.interact_pointer_pos().is_some_and(|q| q.x < x + 9.0);
                let leaf_action = matches!(&r.node, Node::Object(..));
                if resp.clicked() && r.expandable && (on_arrow || !leaf_action) {
                    if !self.tree.expanded.remove(&r.path) {
                        self.tree.expanded.insert(r.path.clone());
                    }
                    if let Node::Conn(c) = &r.node
                        && !matches!(self.databases.get(&c.id), Some(Load::Ok(_)))
                    {
                        let id = c.id.clone();
                        act = Some(Box::new(move |a| a.connect(&id)));
                    }
                }
                if resp.double_clicked()
                    && !on_arrow
                    && let Node::Object(s, o) = &r.node
                {
                    let (c, d, s, o) = (r.conn.clone(), r.db.clone(), s.clone(), o.clone());
                    act = Some(Box::new(move |a| match o.kind {
                        Kind::Routine | Kind::Sequence | Kind::Trigger => a.show_ddl(&c, &d, &s, &o),
                        _ => a.open_table(&c, &d, &s, &o.name, String::new()),
                    }));
                }
                resp.context_menu(|ui| {
                    if let Some(a) = self.menu(ui, r) {
                        act = Some(a);
                        ui.close();
                    }
                });
            }
        });
        if let Some(a) = act {
            a(self);
        }
    }

    fn menu(&self, ui: &mut Ui, r: &Row) -> Option<Box<dyn FnOnce(&mut App)>> {
        let mut out: Option<Box<dyn FnOnce(&mut App)>> = None;
        let (c, db) = (r.conn.clone(), r.db.clone());
        let d = self.conn(&c)?.dialect;
        macro_rules! item {
            ($t:expr, $f:expr) => {
                if ui.button($t).clicked() {
                    out = Some(Box::new($f));
                }
            };
        }
        let run = |title: String, sql: String, danger: bool, close_db: Option<String>| {
            let (c, db) = (r.conn.clone(), r.db.clone());
            move |a: &mut App| a.dialog = Some(Dialog::RunSql { title, conn: c, db, sql, danger, close_db, running: false, error: None, focus: true })
        };
        match &r.node {
            Node::Conn(cfg) => {
                let connected = matches!(self.databases.get(&c), Some(Load::Ok(_)));
                let id = c.clone();
                if connected {
                    item!("New console", move |a| a.open_console(&c, "", None, String::new()));
                    let i = id.clone();
                    item!("Refresh", move |a| a.refresh_all(&i));
                    if d != Dialect::Sqlite {
                        let q = if d == Dialect::Postgres { "CREATE DATABASE new_database" } else { "CREATE DATABASE new_database CHARACTER SET utf8mb4" };
                        item!("Create database…", run("Create database".into(), q.into(), false, None));
                    }
                    let i = id.clone();
                    item!("Disconnect", move |a| {
                        a.disconnect(&i);
                        a.tree.expanded.remove(&i);
                    });
                } else {
                    let i = id.clone();
                    item!("Connect", move |a| a.connect(&i));
                }
                ui.separator();
                let x = cfg.clone();
                item!("Edit…", move |a| a.edit_conn(&x));
                let x = cfg.clone();
                item!("Duplicate…", move |a| {
                    let mut n = (*x).clone();
                    n.id = crate::config::new_id();
                    n.name = format!("{} copy", x.title());
                    a.dialog = Some(Dialog::edit(n, Default::default(), true));
                });
                let (t, file) = (cfg.title(), d == Dialect::Sqlite);
                item!("Remove…", move |a| {
                    a.dialog = Some(Dialog::Confirm {
                        title: format!("Remove {t}?"),
                        text: if file {
                            "The saved connection and its open tabs are removed. The database file is not touched."
                        } else {
                            "The saved connection, its password and its open tabs are removed. The database itself is not touched."
                        }
                        .into(),
                        button: "Remove".into(),
                        then: Some(Box::new(move |a| a.remove_conn(&id))),
                    })
                });
            }
            Node::Db => {
                let (c1, d1) = (c.clone(), db.clone());
                item!("New console", move |a| a.open_console(&c1, &d1, None, String::new()));
                let (c1, d1) = (c.clone(), db.clone());
                item!("Refresh", move |a| a.refresh_db(&c1, &d1));
                ui.separator();
                let schema = if d == Dialect::Postgres { "public".to_string() } else { db.clone() };
                let (c1, d1) = (c.clone(), db.clone());
                item!("Create table…", move |a| a.dialog = Some(Dialog::NewTable(NewTable::new(c1, d1, schema, d))));
                if d == Dialect::Postgres {
                    item!("Create schema…", run("Create schema".into(), "CREATE SCHEMA new_schema".into(), false, None));
                }
                ui.separator();
                let (c1, d1) = (c.clone(), db.clone());
                // Every SQLite database is called main.
                let name = match self.conn(&c) {
                    Some(c) if d == Dialect::Sqlite => c.title(),
                    _ => db.clone(),
                };
                let n1 = name.clone();
                item!("Export database…", move |a| a.dialog = Some(Dialog::dump(c1, d1, n1, d, false)));
                if self.conn(&c).is_some_and(|c| !c.read_only) {
                    let (c1, d1) = (c.clone(), db.clone());
                    item!(if d == Dialect::Sqlite { "Import .sql…" } else { "Import .sql or .dump…" }, move |a| {
                        a.dialog = Some(Dialog::dump(c1, d1, name, d, true));
                    });
                }
                if d == Dialect::Sqlite {
                    return out; // deleting a file is left to the file manager
                }
                ui.separator();
                let q = format!("DROP DATABASE {}", quote_ident(&db, d));
                let (c1, d1) = (c, db);
                item!("Drop database…", move |a: &mut App| {
                    a.dialog = Some(Dialog::RunSql {
                        title: format!("Drop database {d1}"), conn: c1, db: String::new(), sql: q, danger: true, close_db: Some(d1), running: false, error: None, focus: true,
                    })
                });
            }
            Node::Schema(s) => {
                let (c1, d1, s1) = (c.clone(), db.clone(), s.clone());
                item!("Create table…", move |a| a.dialog = Some(Dialog::NewTable(NewTable::new(c1, d1, s1, d))));
                item!("Refresh", move |a| a.refresh_db(&c, &db));
                ui.separator();
                item!("Drop schema…", run(format!("Drop schema {s}"), format!("DROP SCHEMA {}", quote_ident(s, d)), true, None));
            }
            Node::Object(s, o) => {
                let full = qualified(s, &o.name, d);
                let data = !matches!(o.kind, Kind::Routine | Kind::Sequence | Kind::Trigger);
                if data {
                    let (c1, d1, s1, n) = (c.clone(), db.clone(), s.clone(), o.name.clone());
                    item!("Open data", move |a| a.open_table(&c1, &d1, &s1, &n, String::new()));
                    let (c1, d1, q) = (c.clone(), db.clone(), format!("SELECT * FROM {full} LIMIT 100;"));
                    item!("Query in console", move |a| a.open_console(&c1, &d1, None, q));
                }
                let (c1, d1, s1, o1) = (c.clone(), db.clone(), s.clone(), o.clone());
                item!("Show definition", move |a| a.show_ddl(&c1, &d1, &s1, &o1));
                let n = o.name.clone();
                item!("Copy name", move |a| a.ctx.copy_text(n));
                if data {
                    let (c1, d1, q, t, n) = (c.clone(), db.clone(), format!("SELECT * FROM {full}"), full.clone(), o.name.clone());
                    item!("Export…", move |a| a.dialog = Some(Dialog::export(c1, d1, q, t, &n)));
                }
                ui.separator();
                if o.kind == Kind::Table {
                    item!("Add column…", run(format!("Add a column to {}", o.name), format!("ALTER TABLE {full} ADD COLUMN new_column text"), false, None));
                    let index = format!("{}_idx", o.name);
                    let q = match d {
                        // Here the schema belongs to the name of the index.
                        Dialect::Sqlite => format!("CREATE INDEX {} ON {} (column_name)", qualified(s, &index, d), quote_ident(&o.name, d)),
                        _ => format!("CREATE INDEX {} ON {full} (column_name)", quote_ident(&index, d)),
                    };
                    item!("Add index…", run(format!("Add an index to {}", o.name), q, false, None));
                    let to = quote_ident(&format!("{}_new", o.name), d);
                    let q = match d {
                        Dialect::Postgres | Dialect::Sqlite => format!("ALTER TABLE {full} RENAME TO {to}"),
                        Dialect::MySql => format!("RENAME TABLE {full} TO {}.{to}", quote_ident(s, d)),
                    };
                    item!("Rename…", run(format!("Rename {}", o.name), q, false, None));
                    let q = if d == Dialect::Sqlite { format!("DELETE FROM {full}") } else { format!("TRUNCATE TABLE {full}") };
                    item!("Truncate…", run(format!("Remove every row of {}", o.name), q, true, None));
                }
                item!("Drop…", run(format!("Drop {}", o.name), drop_sql(d, s, o), true, None));
            }
            Node::Column(k, name) => {
                let n = name.clone();
                item!("Copy name", move |a| a.ctx.copy_text(n));
                let (t, col) = (qualified(&k.2, &k.3, d), quote_ident(name, d));
                item!("Rename…", run(format!("Rename {name}"), format!("ALTER TABLE {t} RENAME COLUMN {col} TO {}", quote_ident(&format!("{name}_new"), d)), false, None));
                item!("Drop…", run(format!("Drop column {name}"), format!("ALTER TABLE {t} DROP COLUMN {col}"), true, None));
            }
            Node::Group | Node::Note(_) => item!("Refresh", move |a| if db.is_empty() { a.connect(&c) } else { a.refresh_db(&c, &db) }),
        }
        out
    }

    pub(crate) fn edit_conn(&mut self, c: &Arc<ConnConfig>) {
        let c = c.clone();
        // Load the stored password first so saving does not erase it.
        let show = |c: &ConnConfig, s| Dialog::edit(c.clone(), s, false);
        if c.dialect == Dialect::Sqlite {
            self.dialog = Some(show(&c, Default::default()));
        } else if let Some(s) = self.secrets.get(&c.id) {
            self.dialog = Some(show(&c, s.clone()));
        } else {
            let id = c.id.clone();
            self.blocking(
                move || crate::config::keyring_store::load(&id).unwrap_or_default(),
                move |a, s| a.dialog = Some(show(&c, s)),
            );
        }
    }

    pub(crate) fn show_ddl(&mut self, conn: &str, db: &str, schema: &str, o: &Object) {
        let Some(s) = self.meta_session(conn, db) else { return };
        let (conn, db, schema, o) = (conn.to_string(), db.to_string(), schema.to_string(), o.clone());
        self.spawn(async move {
            let r = meta::ddl(&s, &schema, &o).await;
            Box::new(move |a: &mut App| match r {
                Ok(t) => a.open_console(&conn, &db, Some(format!("{} (definition)", o.name)), t),
                Err(e) => a.toast_err(e.to_string()),
            })
        });
    }
}
