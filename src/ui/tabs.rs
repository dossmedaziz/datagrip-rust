//! Editor tabs: SQL consoles and table data.

use super::dialogs::Dialog;
use super::editor::{self, EditorState};
use super::grid::{Cell, Edits, Grid, GridState, Output as GridOut, selection_tsv};
use super::theme::{Icon, icon, mono, palette, primary};
use super::{App, Later, Load, TableKey, trim_memory};
use crate::config::HistoryItem;
use crate::db::{Error, Output, ResultSet, Session, StmtOutcome, Stored, Txn, lite, meta};
use crate::export::{self, Format, Writer};
use crate::sql::{self, Dialect, qualified, quote_ident};
use eframe::egui::{self, Id, Key, Modifiers, RichText, Sense, Ui, vec2};
use std::{
    sync::Arc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

pub(crate) struct Tab {
    pub id: u64,
    pub conn: String,
    pub db: String,
    pub title: String,
    pub kind: TabKind,
}

pub(crate) enum TabKind {
    Console(Box<Console>),
    Table(Box<TableTab>),
}

pub(crate) struct ResultView {
    rs: ResultSet,
    grid: GridState,
    sql: String,
    elapsed: Duration,
    /// The session that produced the rows. The tab may have moved to another database since.
    session: Arc<Session>,
    /// The table to write edits to, or why there is none. Arrives after the rows.
    source: Option<Result<Arc<meta::Source>, String>>,
    edits: Edits,
    error: Option<String>,
}

impl ResultView {
    fn dirty(&self) -> bool {
        !self.edits.is_empty() || self.grid.is_editing()
    }
    fn pending_sql(&self) -> Result<Vec<String>, Error> {
        let Some(Ok(s)) = &self.source else { return Ok(vec![]) };
        let d = self.session.dialect();
        self.edits.changes(&s.columns).iter().map(|c| meta::change_sql(&s.table, &s.columns, &self.rs, &s.key, c, d)).collect()
    }
}

struct LogLine {
    text: String,
    bad: bool,
    dim: bool,
}

pub(crate) struct Console {
    pub text: String,
    pub editor: EditorState,
    session: Option<Arc<Session>>,
    running: Option<Instant>,
    results: Vec<ResultView>,
    /// Counts runs, to ignore answers about results that were replaced.
    generation: u64,
    log: Vec<LogLine>,
    /// 0 is the log, results start at 1.
    view: usize,
}

pub(crate) struct TableTab {
    pub schema: String,
    pub name: String,
    pub filter: String,
    filter_input: String,
    order: Option<(String, bool)>,
    offset: usize,
    session: Option<Arc<Session>>,
    rs: ResultSet,
    loaded: bool,
    /// Columns and key of the rows shown. The explorer's copy may be dropped at any time.
    info: Arc<meta::TableInfo>,
    grid: GridState,
    edits: Edits,
    running: Option<Instant>,
    error: Option<String>,
    total: Option<u64>,
    /// Ignore answers to requests that were superseded.
    generation: u64,
}

impl Console {
    pub fn new(text: String) -> Self {
        Self { text, editor: Default::default(), session: None, running: None, results: vec![], generation: 0, log: vec![], view: 0 }
    }
}

impl Console {
    /// Edited rows in the results that were not saved.
    fn changed_rows(&self) -> usize {
        self.results.iter().filter(|v| v.dirty()).map(|v| v.edits.len().max(1)).sum()
    }
}

impl TableTab {
    pub fn new(schema: &str, name: &str, filter: String) -> Self {
        Self {
            schema: schema.into(),
            name: name.into(),
            filter_input: filter.clone(),
            filter,
            order: None,
            offset: 0,
            session: None,
            rs: Default::default(),
            loaded: false,
            info: Default::default(),
            grid: Default::default(),
            edits: Default::default(),
            running: None,
            error: None,
            total: None,
            generation: 0,
        }
    }
}

impl Tab {
    fn session_ref(&self) -> Option<&Arc<Session>> {
        match &self.kind {
            TabKind::Console(c) => c.session.as_ref(),
            TabKind::Table(t) => t.session.as_ref(),
        }
    }
    pub fn txn(&self) -> Txn {
        self.session_ref().map_or(Txn::Idle, |s| s.txn())
    }
    pub fn is_running(&self) -> bool {
        match &self.kind {
            TabKind::Console(c) => c.running.is_some(),
            TabKind::Table(t) => t.running.is_some(),
        }
    }
    pub fn running_session(&mut self) -> Option<Arc<Session>> {
        if self.is_running() { self.session_ref().cloned() } else { None }
    }
    /// Why closing this tab would lose something.
    pub fn unsaved(&self) -> Option<String> {
        match &self.kind {
            TabKind::Table(t) if !t.edits.is_empty() || t.grid.is_editing() => Some(format!("{} changed rows were not saved.", t.edits.len().max(1))),
            TabKind::Console(c) if c.changed_rows() > 0 => Some(format!("{} changed rows were not saved.", c.changed_rows())),
            _ if self.txn() == Txn::Open => Some("A transaction is still open and will be rolled back.".into()),
            _ => None,
        }
    }
    pub fn drop_session(&mut self, conn: &str, db: Option<&str>) {
        if self.conn == conn && db.is_none_or(|d| d == self.db) {
            match &mut self.kind {
                TabKind::Console(c) => c.session = None,
                TabKind::Table(t) => t.session = None,
            }
        }
    }
}

fn secs(d: Duration) -> String {
    if d.as_millis() < 1000 { format!("{} ms", d.as_millis()) } else { format!("{:.1} s", d.as_secs_f32()) }
}

fn plural(n: impl Into<u64>, what: &str) -> String {
    let n = n.into();
    format!("{n} {what}{}", if n == 1 { "" } else { "s" })
}

/// Selected rows as CSV, JSON or INSERT statements.
fn rows_as(rs: &ResultSet, ed: &Edits, st: &GridState, f: Format, d: Dialect, table: &str) -> String {
    use crate::db::RowSink;
    let Some(((r0, r1), (c0, c1))) = st.range() else { return String::new() };
    let mut w = Writer::new(Vec::new(), f, d, table.to_string());
    let _ = w.columns(&rs.columns[c0..=c1]);
    for r in r0..=r1.min(ed.rows(rs).saturating_sub(1)) {
        let row: Vec<Option<&str>> = (c0..=c1).map(|c| if let Cell::Text(t) = ed.cell(rs, r, c) { Some(t) } else { None }).collect();
        let kind = |c: usize| {
            let old = if r < rs.rows() { rs.stored(r, c) } else { Stored::Any };
            match row[c - c0] {
                Some(t) if r >= rs.rows() || ed.updates.contains_key(&(r, c)) => lite::entered(t, old, &rs.columns[c].type_name).unwrap_or(Stored::Text),
                _ => old,
            }
        };
        let kinds: Vec<Stored> = if d == Dialect::Sqlite { (c0..=c1).map(kind).collect() } else { vec![] };
        let _ = w.row(&row, &kinds);
    }
    w.finish().map(|b| String::from_utf8_lossy(&b).into_owned()).unwrap_or_default()
}

fn copy_menu(ui: &mut Ui, rs: &ResultSet, ed: &Edits, st: &GridState, d: Dialect, table: &str) {
    if ui.button("Copy").clicked() {
        ui.ctx().copy_text(selection_tsv(rs, ed, st).unwrap_or_default());
        ui.close();
    }
    for (t, f) in [("Copy as CSV", Format::Csv), ("Copy as JSON", Format::Json), ("Copy as INSERT", Format::Sql)] {
        if ui.button(t).clicked() {
            ui.ctx().copy_text(rows_as(rs, ed, st, f, d, table));
            ui.close();
        }
    }
}

/// Things a tab asks the app to do once its borrow ends.
type Act = Box<dyn FnOnce(&mut App)>;

impl App {
    pub(crate) fn show_tabs(&mut self, ui: &mut Ui) {
        self.active = self.active.min(self.tabs.len() - 1);
        self.tab_strip(ui);
        let Some(t) = self.tabs.get(self.active) else { return };
        let id = t.id;
        // Take the tab out while drawing so it can call back into the app.
        let i = self.active;
        let mut tab = self.tabs.remove(i);
        let act = match &mut tab.kind {
            TabKind::Console(_) => self.show_console(ui, &mut tab),
            TabKind::Table(_) => self.show_table(ui, &mut tab),
        };
        self.tabs.insert(i, tab);
        for a in act {
            a(self);
        }
        if self.tabs.iter().any(|t| t.id == id && t.is_running()) {
            self.ctx.request_repaint_after(Duration::from_millis(100));
        }
    }

    fn tab_strip(&mut self, ui: &mut Ui) {
        let p = palette(ui);
        let mut close = None;
        egui::ScrollArea::horizontal().id_salt("tabs").scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysHidden).show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 0.0;
                for (i, t) in self.tabs.iter().enumerate() {
                    let on = i == self.active;
                    let col = if on { p.text } else { p.dim };
                    let g = ui.painter().layout_no_wrap(t.title.clone(), egui::FontId::proportional(13.5), col);
                    let (r, resp) = ui.allocate_exact_size(vec2(g.size().x + 58.0, 32.0), Sense::click());
                    if on && self.shown_tab != t.id {
                        self.shown_tab = t.id;
                        ui.scroll_to_rect(r, None);
                    }
                    if on {
                        ui.painter().rect_filled(r, 0.0, p.bg);
                        ui.painter().hline(r.x_range(), r.max.y - 1.0, egui::Stroke::new(2.0, p.accent));
                    } else if resp.hovered() {
                        ui.painter().rect_filled(r, 0.0, p.raised);
                    }
                    let ic = if matches!(t.kind, TabKind::Console(_)) { Icon::Console } else { Icon::Table };
                    let busy = t.is_running();
                    icon(ui.painter(), egui::pos2(r.min.x + 17.0, r.center().y), ic, if busy { p.amber } else if on { p.accent } else { p.dim });
                    ui.painter().galley(egui::pos2(r.min.x + 31.0, r.center().y - g.size().y / 2.0), g, col);
                    let x = egui::Rect::from_center_size(egui::pos2(r.max.x - 14.0, r.center().y), vec2(16.0, 16.0));
                    let xr = ui.interact(x, Id::unique(("close", t.id)), Sense::click());
                    if xr.hovered() {
                        ui.painter().rect_filled(x, 3.0, p.raised);
                    }
                    let dirty = match &t.kind {
                        TabKind::Table(d) => !d.edits.is_empty(),
                        TabKind::Console(c) => c.changed_rows() > 0,
                    };
                    if dirty && !xr.hovered() {
                        ui.painter().circle_filled(x.center(), 3.5, p.amber);
                    } else if on || resp.hovered() || xr.hovered() {
                        let s = egui::Stroke::new(1.2, p.dim);
                        let k = x.shrink(4.5);
                        ui.painter().line_segment([k.left_top(), k.right_bottom()], s);
                        ui.painter().line_segment([k.right_top(), k.left_bottom()], s);
                    }
                    if xr.clicked() || resp.middle_clicked() {
                        close = Some(t.id);
                    } else if resp.clicked() {
                        self.active = i;
                    }
                    resp.context_menu(|ui| {
                        if ui.button("Close").clicked() {
                            close = Some(t.id);
                            ui.close();
                        }
                    });
                }
            });
        });
        ui.painter().hline(ui.max_rect().x_range(), ui.min_rect().max.y, egui::Stroke::new(1.0, p.line));
        ui.spacing_mut().item_spacing.y = 5.0;
        if let Some(id) = close {
            self.close_tab(id, false);
        }
    }

    // ---- consoles ----

    /// Run `sql`, which starts at byte `offset` of the console's text.
    pub(crate) fn run_console(&mut self, id: u64, sql: String, offset: usize, sure: bool) {
        let Some(t) = self.tabs.iter().find(|t| t.id == id) else { return };
        let Some(c) = self.conn(&t.conn) else { return };
        if t.is_running() || sql.trim().is_empty() {
            return;
        }
        if !sure {
            let mut risky: Vec<_> = sql::split(&sql, c.dialect)
                .into_iter()
                .filter_map(|s| {
                    let q = &sql[s.start..s.end];
                    sql::danger(q, c.dialect).map(|w| format!("{w}:\n{}", q.chars().take(200).collect::<String>()))
                })
                .collect();
            if let TabKind::Console(c) = &t.kind
                && c.changed_rows() > 0
            {
                risky.insert(0, format!("{} in the results not saved yet. Running a query discards the changes.", plural(c.changed_rows() as u64, "changed row")));
            }
            if !risky.is_empty() {
                self.dialog = Some(Dialog::Confirm {
                    title: format!("Run on {}?", c.title()),
                    text: risky.join("\n\n"),
                    button: "Run".into(),
                    then: Some(Box::new(move |a| a.run_console(id, sql, offset, true))),
                });
                return;
            }
        }
        let conn = t.conn.clone();
        self.with_secrets(&conn.clone(), move |a| {
            let limit = a.state.row_limit;
            let Some(t) = a.tabs.iter().find(|t| t.id == id) else { return };
            let db = t.db.clone();
            let s = match t.session_ref() {
                Some(s) => s.clone(),
                None => match a.session(&conn, &db, false) {
                    Some(s) => s,
                    None => return,
                },
            };
            let Some(Tab { kind: TabKind::Console(c), .. }) = a.tab(id) else { return };
            c.session = Some(s.clone());
            c.running = Some(Instant::now());
            c.editor.error = None;
            a.spawn(async move {
                let out = s.run(&sql, limit).await;
                Box::new(move |a: &mut App| a.console_done(id, sql, offset, out)) as Later
            });
        });
    }

    fn console_done(&mut self, id: u64, script: String, offset: usize, out: Vec<StmtOutcome>) {
        let Some(tab) = self.tabs.iter_mut().find(|t| t.id == id) else { return };
        let (conn, db) = (tab.conn.clone(), tab.db.clone());
        let TabKind::Console(c) = &mut tab.kind else { return };
        c.running = None;
        c.results.clear();
        c.generation += 1;
        let session = c.session.clone();
        let mut problem = None;
        let mut history = vec![];
        let mut ddl = false;
        for o in out {
            let first = o.sql.lines().next().unwrap_or("");
            let brief: String = first.chars().take(120).collect();
            c.log.push(LogLine { text: format!("> {brief}{}", if brief.len() < o.sql.len() { " …" } else { "" }), bad: false, dim: true });
            for n in o.notices {
                c.log.push(LogLine { text: n, bad: false, dim: false });
            }
            let word = sql::first_word(&o.sql, if let Some(s) = &c.session { s.dialect() } else { Dialect::Postgres });
            ddl |= matches!(word.as_str(), "create" | "drop" | "alter" | "rename" | "truncate" | "comment");
            history.push(HistoryItem {
                at: SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs()),
                conn: conn.clone(),
                database: db.clone(),
                sql: o.sql.clone(),
                ok: o.result.is_ok(),
                ms: o.elapsed.as_millis() as u64,
            });
            match o.result {
                Ok(items) => {
                    for x in items {
                        let text = match &x {
                            Output::Rows(r) => format!("{}{}", plural(r.rows() as u64, "row"), if r.truncated { " (more available)" } else { "" }),
                            Output::Affected(n) => format!("OK, {} affected", plural(*n, "row")),
                        };
                        c.log.push(LogLine { text: format!("{text}  {}", secs(o.elapsed)), bad: false, dim: false });
                        if let Output::Rows(rs) = x
                            && !rs.columns.is_empty()
                            && let Some(session) = &session
                        {
                            c.results.push(ResultView {
                                rs,
                                grid: Default::default(),
                                sql: o.sql.clone(),
                                elapsed: o.elapsed,
                                session: session.clone(),
                                source: None,
                                edits: Default::default(),
                                error: None,
                            });
                        }
                    }
                }
                Err(e) => {
                    c.log.push(LogLine { text: e.to_string(), bad: true, dim: false });
                    if let Error::Db(d) = &e
                        && let Some(p) = d.position
                    {
                        let at = offset + o.offset + p;
                        // Only when the console still holds the text that was run.
                        if c.text.get(offset..offset + script.len()) == Some(script.as_str()) {
                            let dialect = c.session.as_ref().map_or(Dialect::Postgres, |s| s.dialect());
                            let end = sql::tokenize(&c.text[at.min(c.text.len())..], dialect).first().map_or(1, |t| t.end.max(1));
                            c.editor.error = Some(at..(at + end).min(c.text.len()));
                        }
                    }
                    problem = Some(e);
                }
            }
        }
        if c.log.len() > 500 {
            c.log.drain(..c.log.len() - 500);
        }
        c.view = if problem.is_some() { 0 } else { c.results.len().min(1) };
        trim_memory();
        for h in history {
            self.add_history(h);
        }
        self.find_sources(id);
        if ddl {
            self.refresh_db(&conn, &db);
            self.load_databases(&conn);
        }
        if let Some(e) = problem {
            let k = conn.clone();
            self.conn_problem(&conn, e, move |a| {
                a.meta.retain(|m, _| m.0 != k);
                if let Some(t) = a.tab(id) {
                    t.drop_session(&k, None);
                }
                a.run_console(id, script, offset, true);
            });
        }
    }

    /// Look up which tables the results can be edited through, without delaying the rows.
    fn find_sources(&mut self, id: u64) {
        let Some(tab) = self.tabs.iter().find(|t| t.id == id) else { return };
        let conn = tab.conn.clone();
        let TabKind::Console(c) = &tab.kind else { return };
        if self.conn(&conn).is_none_or(|c| c.read_only) {
            return;
        }
        let generation = c.generation;
        let todo: Vec<_> = c
            .results
            .iter()
            .enumerate()
            .filter(|(_, v)| sql::classify(&v.sql, v.session.dialect()) == sql::Class::Select)
            .map(|(i, v)| (i, v.sql.clone(), v.rs.columns.clone()))
            .collect();
        let Some(first) = c.results.first() else { return };
        // Not the console's own session: a failed lookup would break its open transaction.
        let db = match first.session.database.as_str() {
            "" => first.session.config.default_db().to_string(),
            db => db.to_string(),
        };
        let Some(s) = self.meta_session(&conn, &db) else { return };
        self.spawn(async move {
            let mut found = vec![];
            for (i, q, cols) in todo {
                found.push((i, meta::source(&s, &q, &cols).await.map(Arc::new)));
            }
            Box::new(move |a: &mut App| {
                let Some(TabKind::Console(c)) = a.tab(id).map(|t| &mut t.kind) else { return };
                if c.generation == generation {
                    for (i, r) in found {
                        c.results[i].source = Some(r);
                    }
                }
            })
        });
    }

    /// Save the edits made in result `i` of a console, then read the rows again.
    fn submit_result(&mut self, id: u64, i: usize) {
        let limit = self.state.row_limit;
        let Some(TabKind::Console(c)) = self.tab(id).map(|t| &mut t.kind) else { return };
        if c.running.is_some() {
            return;
        }
        let Some(v) = c.results.get_mut(i) else { return };
        let stmts = match v.pending_sql() {
            Ok(s) if s.is_empty() => return,
            Ok(s) => s,
            Err(e) => {
                v.error = Some(e.to_string());
                return;
            }
        };
        v.error = None;
        let (s, q, generation) = (v.session.clone(), v.sql.clone(), c.generation);
        c.running = Some(Instant::now());
        self.spawn(async move {
            let saved = s.apply(&stmts).await;
            let rows = match saved {
                Ok(()) => s.run(&q, limit).await.pop(),
                Err(_) => None,
            };
            Box::new(move |a: &mut App| {
                let Some(TabKind::Console(c)) = a.tab(id).map(|t| &mut t.kind) else { return };
                c.running = None;
                if c.generation != generation {
                    return;
                }
                let v = &mut c.results[i];
                if let Err(e) = saved {
                    // Keep the edits so they can be corrected.
                    v.error = Some(e.to_string());
                    return;
                }
                v.edits = Default::default();
                match rows.map(|o| (o.elapsed, o.result)) {
                    Some((elapsed, Ok(out))) => {
                        if let Some(rs) = out.into_iter().find_map(|o| if let Output::Rows(r) = o { Some(r) } else { None }) {
                            v.rs = rs;
                            v.elapsed = elapsed;
                            v.grid.refit();
                        }
                    }
                    Some((_, Err(e))) => v.error = Some(format!("Saved, but reading the rows again failed: {e}")),
                    None => {}
                }
                let n = plural(stmts.len() as u64, "change");
                let open = s.txn() == Txn::Open;
                a.toast(if open { format!("{n} added to the open transaction. Commit to keep them") } else { format!("Saved {n}") });
                trim_memory();
            })
        });
    }

    fn cancel(&self, s: Arc<Session>) {
        self.spawn(async move {
            s.cancel().await;
            Box::new(|_: &mut App| ())
        });
    }

    fn show_console(&mut self, ui: &mut Ui, tab: &mut Tab) -> Vec<Act> {
        let mut act: Vec<Act> = vec![];
        let Some(conn) = self.conn(&tab.conn) else { return act };
        let d = conn.dialect;
        let p = palette(ui);
        let id = tab.id;
        let txn = tab.txn();
        let eid = Id::unique(("sql", id));
        let TabKind::Console(c) = &mut tab.kind else { return act };

        let free = self.dialog.is_none();
        let key = |ui: &Ui, m: Modifiers, k: Key| free && ui.input_mut(|i| i.consume_key(m, k));
        let all = key(ui, Modifiers::COMMAND | Modifiers::SHIFT, Key::Enter);
        let one = key(ui, Modifiers::COMMAND, Key::Enter);
        let mut tidy = key(ui, Modifiers::COMMAND | Modifiers::ALT, Key::L);

        let mut run: Option<(std::ops::Range<usize>, bool)> = None;
        let pick = |c: &Console| {
            if !c.editor.selection.is_empty() {
                Some(c.editor.selection.clone())
            } else {
                sql::statement_at(&c.text, d, c.editor.cursor).map(|s| s.start..s.end)
            }
        };
        ui.add_space(5.0);
        ui.horizontal(|ui| {
            ui.add_space(6.0);
            let idle = c.running.is_none();
            if primary(ui, idle, "Run").on_hover_text("Run the selection or the statement at the cursor (Ctrl+Enter)").clicked() || (one && idle) {
                run = pick(c).map(|r| (r, false));
            }
            if ui.add_enabled(idle, egui::Button::new("Run all")).on_hover_text("Ctrl+Shift+Enter").clicked() || (all && idle) {
                run = Some((0..c.text.len(), false));
            }
            if ui.add_enabled(idle, egui::Button::new("Explain")).on_hover_text("Show the execution plan without running the query").clicked() {
                run = pick(c).map(|r| (r, true));
            }
            tidy |= ui.button("Format").on_hover_text("Tidy up the selection or the whole console (Ctrl+Alt+L)").clicked();
            if let (Some(t), Some(s)) = (c.running, &c.session) {
                if ui.button("Cancel").clicked() {
                    self.cancel(s.clone());
                }
                ui.spinner();
                ui.label(secs(t.elapsed()));
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.add_space(6.0);
                egui::ComboBox::from_id_salt(("limit", id)).width(72.0).selected_text(format!("{} rows", self.state.row_limit)).show_ui(ui, |ui| {
                    for n in [100, 500, 1000, 5000, 20_000, 100_000] {
                        if ui.selectable_value(&mut self.state.row_limit, n, format!("{n} rows")).changed() {
                            self.touch();
                        }
                    }
                });
                let dbs = self.databases.get(&tab.conn).and_then(|x| x.ok()).cloned().unwrap_or_default();
                let shown = match (tab.db.as_str(), d) {
                    ("", Dialect::Sqlite) => conn.default_db(),
                    ("", _) if conn.database.is_empty() => "default",
                    ("", _) => &conn.database,
                    (db, _) => db,
                }
                .to_string();
                let r = ui.add_enabled_ui(idle && txn == Txn::Idle, |ui| {
                    egui::ComboBox::from_id_salt(("db", id)).width(130.0).selected_text(shown).show_ui(ui, |ui| {
                        for x in dbs {
                            if ui.selectable_label(tab.db == x, &x).clicked() && tab.db != x {
                                tab.db = x;
                                c.session = None;
                                self.touch();
                            }
                        }
                    });
                });
                if txn != Txn::Idle {
                    r.response.on_hover_text("Finish the transaction before switching database");
                }
            });
        });

        // The catalog used for completion
        let db = if tab.db.is_empty() { conn.default_db().to_string() } else { tab.db.clone() };
        let key = (tab.conn.clone(), db.clone());
        if !db.is_empty() && self.secrets.contains_key(&tab.conn) && !self.schemas.contains_key(&key) {
            self.load_schemas(&tab.conn, &db);
        }
        let schemas = self.schemas.get(&key).and_then(|s| s.ok()).cloned().unwrap_or_default();
        let mut wanted: Vec<TableKey> = vec![];

        let show_results = !c.results.is_empty() || !c.log.is_empty();
        if show_results {
            egui::Panel::bottom(Id::unique(("results", id)))
                .resizable(true)
                .default_size(ui.available_height() * 0.55)
                .size_range(80.0..=(ui.available_height() - 60.0).max(90.0))
                .frame(egui::Frame::NONE.fill(p.panel))
                .show(ui, |ui| {
                    self.show_results(ui, id, &tab.conn, &tab.db, d, c, &mut act);
                });
        }
        let tidied = tidy && editor::format(ui.ctx(), eid, &mut c.text, d, &mut c.editor);
        let changed = editor::show(ui, eid, &mut c.text, d, &mut c.editor, &schemas, |s, n| {
            let k: TableKey = (tab.conn.clone(), db.clone(), s.to_string(), n.to_string());
            match self.tables.get(&k) {
                Some(Load::Ok(t)) => Some(t.clone()),
                Some(_) => None,
                None => {
                    wanted.push(k);
                    None
                }
            }
        });
        if changed || tidied {
            self.touch();
        }
        for k in wanted {
            self.load_table(&k);
        }
        if let Some((r, explain)) = run {
            let text = c.text.get(r.clone()).unwrap_or("").to_string();
            if explain {
                let text = text.trim_end().trim_end_matches(';').to_string();
                // Alone, EXPLAIN lists the steps of SQLite's virtual machine.
                let how = if d == Dialect::Sqlite { "EXPLAIN QUERY PLAN" } else { "EXPLAIN" };
                act.push(Box::new(move |a| a.run_console(id, format!("{how} {text}"), 0, false)));
            } else {
                act.push(Box::new(move |a| a.run_console(id, text, r.start, false)));
            }
        }
        act
    }

    #[allow(clippy::too_many_arguments)]
    fn show_results(&mut self, ui: &mut Ui, id: u64, conn: &str, db: &str, d: Dialect, c: &mut Console, act: &mut Vec<Act>) {
        let p = palette(ui);
        let idle = c.running.is_none();
        let save_key = self.dialog.is_none() && ui.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::S));
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            ui.add_space(6.0);
            ui.selectable_value(&mut c.view, 0, "Messages");
            for i in 0..c.results.len() {
                ui.selectable_value(&mut c.view, i + 1, format!("Result {}", i + 1));
            }
            if let Some(v) = c.view.checked_sub(1).and_then(|i| c.results.get_mut(i)) {
                if v.dirty() {
                    ui.separator();
                    let n = v.edits.len().max(1) as u64;
                    if primary(ui, idle, &format!("Save {}", plural(n, "row"))).on_hover_text("Ctrl+S").clicked() || (save_key && idle) {
                        if let Some((r, c, x)) = v.grid.finish_edit() {
                            v.edits.set(&v.rs, r, c, x);
                        }
                        let i = c.view - 1;
                        act.push(Box::new(move |a| a.submit_result(id, i)));
                    }
                    if ui.button("Preview SQL").clicked() {
                        let text = v.pending_sql().map_or_else(|e| e.to_string(), |s| s.iter().map(|s| format!("{s};\n")).collect());
                        act.push(Box::new(move |a| a.dialog = Some(Dialog::Value { title: "SQL that will run".into(), text, target: None })));
                    }
                    if ui.add_enabled(idle, egui::Button::new("Discard")).clicked() {
                        v.grid.finish_edit();
                        v.edits = Default::default();
                        v.error = None;
                    }
                } else {
                    match &v.source {
                        Some(Ok(_)) => ui.label(RichText::new("Double-click a cell to edit").color(p.dim)),
                        Some(Err(why)) => ui.label(RichText::new(format!("Not editable: {why}")).color(p.dim)),
                        None => ui.label(""),
                    };
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.add_space(6.0);
                    if sql::classify(&v.sql, d) == sql::Class::Select && ui.button("Export…").on_hover_text("Save every row to a file").clicked() {
                        let (cn, db, q) = (conn.to_string(), db.to_string(), v.sql.clone());
                        act.push(Box::new(move |a| a.dialog = Some(Dialog::export(cn, db, q, "\"result\"".into(), "result"))));
                    }
                    let more = if v.rs.truncated { "First " } else { "" };
                    ui.label(RichText::new(format!("{more}{}  {}", plural(v.rs.rows() as u64, "row"), secs(v.elapsed))).color(p.dim));
                });
            }
        });
        match c.view.checked_sub(1).and_then(|i| c.results.get_mut(i)) {
            Some(v) => {
                if let Some(e) = &v.error {
                    egui::Frame::NONE.inner_margin(egui::Margin::symmetric(8, 4)).show(ui, |ui| {
                        ui.add(egui::Label::new(RichText::new(e).font(mono()).color(p.red)).wrap().selectable(true));
                    });
                }
                let source = v.source.as_ref().and_then(|s| s.as_ref().ok()).cloned();
                let locked = source.as_ref().map_or(&[][..], |s| &s.locked);
                let editable = source.is_some() && idle;
                let table = source.as_ref().map_or("result", |s| &s.table);
                let gid = Id::unique(("grid", id, c.view));
                let g = Grid { rs: &v.rs, edits: &v.edits, editable, locked, first_row: 0, sort: None, sortable: false };
                let (r, out) = g.show(ui, gid, &mut v.grid);
                for (r, c, x) in out.commits {
                    if locked[c] {
                        self.toast_err(format!("{} cannot be changed here", v.rs.columns[c].name));
                    } else {
                        v.edits.set(&v.rs, r, c, x);
                    }
                }
                r.context_menu(|ui| {
                    copy_menu(ui, &v.rs, &v.edits, &v.grid, d, table);
                    if editable && let Some(((r0, r1), (c0, c1))) = v.grid.range() {
                        ui.separator();
                        if ui.button("Set NULL").clicked() {
                            for r in r0..=r1 {
                                for c in (c0..=c1).filter(|&c| !locked[c]) {
                                    v.edits.set(&v.rs, r, c, None);
                                }
                            }
                            ui.close();
                        }
                    }
                });
                if let Some((r, c)) = out.open {
                    let text = if let Cell::Text(x) = v.edits.cell(&v.rs, r, c) { x.to_string() } else { String::new() };
                    let title = v.rs.columns[c].name.clone();
                    let target = (editable && !locked[c]).then_some((id, r, c));
                    act.push(Box::new(move |a| a.dialog = Some(Dialog::Value { title, text, target })));
                }
            }
            None => {
                egui::ScrollArea::both().id_salt(("log", id)).auto_shrink([false, false]).stick_to_bottom(true).show(ui, |ui| {
                    egui::Frame::NONE.inner_margin(8.0).show(ui, |ui| {
                        for l in &c.log {
                            let col = if l.bad { p.red } else if l.dim { p.dim } else { p.text };
                            ui.add(egui::Label::new(RichText::new(&l.text).font(mono()).color(col)).selectable(true).extend());
                        }
                    });
                });
            }
        }
    }

    // ---- table data ----

    /// Fetch the current page of a table tab.
    pub(crate) fn load_page(&mut self, id: u64) {
        let Some(conn) = self.tab(id).map(|t| t.conn.clone()) else { return };
        self.with_secrets(&conn.clone(), move |a| {
            let limit = a.state.row_limit;
            let Some(i) = a.tabs.iter().position(|t| t.id == id) else { return };
            let db = a.tabs[i].db.clone();
            let session = a.tabs[i].session_ref().cloned().or_else(|| a.session(&conn, &db, true));
            let Some(s) = session else { return };
            let TabKind::Table(t) = &mut a.tabs[i].kind else { return };
            let d = s.dialect();
            t.session = Some(s.clone());
            t.running = Some(Instant::now());
            t.error = None;
            t.generation += 1;
            let generation = t.generation;
            let (schema, name, filter, order, offset) = (t.schema.clone(), t.name.clone(), t.filter.trim().to_string(), t.order.clone(), t.offset);
            let key: TableKey = (conn.clone(), db, schema.clone(), name.clone());
            let known = a.tables.get(&key).and_then(|x| x.ok()).cloned();
            a.spawn(async move {
                let r = async {
                    // The key decides whether rows can be edited and gives a stable order.
                    let info = match known {
                        Some(i) => i,
                        None => Arc::new(meta::table(&s, &schema, &name).await?),
                    };
                    // Without a primary key a SQLite row is told by its number, which `*` leaves out.
                    let what = info.rowid.as_ref().map_or("*".into(), |r| format!("{0} AS {0}, *", quote_ident(r, d)));
                    let mut q = format!("SELECT {what} FROM {}", qualified(&schema, &name, d));
                    if !filter.is_empty() {
                        q += &format!(" WHERE {filter}\n");
                    }
                    let ord = match &order {
                        Some((c, desc)) => vec![format!("{}{}", quote_ident(c, d), if *desc { " DESC" } else { "" })],
                        None => info.key.iter().map(|c| quote_ident(c, d)).collect(),
                    };
                    if !ord.is_empty() {
                        q += &format!(" ORDER BY {}", ord.join(", "));
                    }
                    q += &format!(" LIMIT {limit} OFFSET {offset}");
                    if sql::split(&q, d).len() != 1 {
                        return Err(Error::msg("The filter must be a single condition, without a semicolon"));
                    }
                    let o = s.run(&q, limit).await.pop().ok_or(Error::Cancelled)?;
                    let rs = o.result?.into_iter().find_map(|o| if let Output::Rows(r) = o { Some(r) } else { None });
                    Ok((info, rs.unwrap_or_default()))
                }
                .await;
                Box::new(move |a: &mut App| a.page_done(id, generation, key, r)) as Later
            });
        });
    }

    fn page_done(&mut self, id: u64, generation: u64, key: TableKey, r: Result<(Arc<meta::TableInfo>, ResultSet), Error>) {
        let Some(TabKind::Table(t)) = self.tab(id).map(|t| &mut t.kind) else { return };
        if t.generation != generation {
            return;
        }
        t.running = None;
        t.edits = Default::default();
        match r {
            Ok((info, rs)) => {
                t.loaded = true;
                if t.rs.columns != rs.columns {
                    t.grid = Default::default();
                }
                t.grid.refit();
                t.rs = rs;
                t.info = info.clone();
                self.tables.insert(key, Load::Ok(info));
            }
            Err(e) => {
                let k = key.0.clone();
                let conn = k.clone();
                let msg = self.conn_problem(&conn, e, move |a| {
                    if let Some(t) = a.tab(id) {
                        t.drop_session(&k, None);
                    }
                    a.load_page(id);
                });
                if let Some(TabKind::Table(t)) = self.tab(id).map(|t| &mut t.kind) {
                    t.error = Some(msg);
                }
            }
        }
        trim_memory();
    }

    fn count(&mut self, id: u64) {
        let Some(t) = self.tab(id) else { return };
        let (conn, db) = (t.conn.clone(), t.db.clone());
        let TabKind::Table(t) = &t.kind else { return };
        let (schema, name, filter) = (t.schema.clone(), t.name.clone(), t.filter.trim().to_string());
        // Its own session, so paging stays responsive while a big table is counted.
        let Some(s) = self.session(&conn, &db, false) else { return };
        self.spawn(async move {
            let mut q = format!("SELECT count(*) FROM {}", qualified(&schema, &name, s.dialect()));
            if !filter.is_empty() {
                q += &format!(" WHERE {filter}");
            }
            let r = s.query(&q).await;
            Box::new(move |a: &mut App| match r {
                Ok(r) => {
                    if let Some(TabKind::Table(t)) = a.tab(id).map(|t| &mut t.kind) {
                        t.total = r.text(0, 0).parse().ok();
                    }
                }
                Err(e) => a.toast_err(e.to_string()),
            })
        });
    }

    fn pending_sql(&self, tab: &Tab) -> Result<Vec<String>, Error> {
        let TabKind::Table(t) = &tab.kind else { return Ok(vec![]) };
        let d = self.conn(&tab.conn).map_or(Dialect::Postgres, |c| c.dialect);
        let full = qualified(&t.schema, &t.name, d);
        t.edits.changes(&t.rs.columns).iter().map(|c| meta::change_sql(&full, &t.rs.columns, &t.rs, &t.info.key, c, d)).collect()
    }

    fn submit(&mut self, id: u64) {
        let Some(tab) = self.tabs.iter().find(|t| t.id == id) else { return };
        let stmts = match self.pending_sql(tab) {
            Ok(s) if s.is_empty() => return,
            Ok(s) => s,
            Err(e) => return self.toast_err(e.to_string()),
        };
        let Some(TabKind::Table(t)) = self.tab(id).map(|t| &mut t.kind) else { return };
        let Some(s) = t.session.clone() else { return };
        if t.running.is_some() {
            return;
        }
        t.running = Some(Instant::now());
        t.error = None;
        self.spawn(async move {
            let r = s.apply(&stmts).await;
            Box::new(move |a: &mut App| {
                let Some(TabKind::Table(t)) = a.tab(id).map(|t| &mut t.kind) else { return };
                t.running = None;
                match r {
                    Ok(()) => {
                        t.edits = Default::default();
                        t.total = None;
                        a.toast(format!("Saved {}", plural(stmts.len() as u64, "change")));
                        a.load_page(id);
                    }
                    // Keep the edits so they can be corrected.
                    Err(e) => t.error = Some(e.to_string()),
                }
            })
        });
    }

    fn show_table(&mut self, ui: &mut Ui, tab: &mut Tab) -> Vec<Act> {
        let mut act: Vec<Act> = vec![];
        let Some(conn) = self.conn(&tab.conn) else { return act };
        let d = conn.dialect;
        let p = palette(ui);
        let id = tab.id;
        let info = match &tab.kind {
            TabKind::Table(t) => t.info.clone(),
            _ => return act,
        };
        let free = self.dialog.is_none();
        let save_key = free && ui.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::S));
        let refresh_key = free && ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::F5));
        if save_key
            && let TabKind::Table(t) = &mut tab.kind
            && let Some((r, c, v)) = t.grid.finish_edit()
        {
            t.edits.set(&t.rs, r, c, v);
        }
        let preview = match &tab.kind {
            TabKind::Table(t) if !t.edits.is_empty() => Some(self.pending_sql(tab)),
            _ => None,
        };
        let limit = self.state.row_limit;
        let TabKind::Table(t) = &mut tab.kind else { return act };
        let idle = t.running.is_none();
        let clean = t.edits.is_empty();
        let editable = !info.key.is_empty() && !conn.read_only && t.loaded && idle;
        let mut reload = refresh_key && idle && clean;

        ui.add_space(5.0);
        ui.horizontal(|ui| {
            ui.add_space(6.0);
            if ui.add_enabled(idle && clean, egui::Button::new("Refresh")).on_hover_text("F5").clicked() {
                reload = true;
            }
            if ui.add_enabled(editable, egui::Button::new("Add row")).clicked() {
                t.edits.inserted.push(vec![None; t.rs.columns.len()]);
                let r = t.edits.rows(&t.rs) - 1;
                // Not on the row number, which nobody types
                t.grid.select(r, usize::from(info.rowid.is_some()));
            }
            if ui.add_enabled(editable && t.grid.sel.is_some(), egui::Button::new("Delete rows")).clicked()
                && let Some(((a, b), _)) = t.grid.range()
            {
                t.edits.delete(&t.rs, a..=b);
            }
            if !clean || t.grid.is_editing() {
                ui.separator();
                let n = t.edits.len().max(1) as u64;
                if primary(ui, idle, &format!("Save {}", plural(n, "row"))).on_hover_text("Ctrl+S").clicked() || (save_key && idle) {
                    if let Some((r, c, v)) = t.grid.finish_edit() {
                        t.edits.set(&t.rs, r, c, v);
                    }
                    act.push(Box::new(move |a| a.submit(id)));
                }
                if ui.button("Preview SQL").clicked() {
                    let text = match &preview {
                        Some(Ok(v)) => v.iter().map(|s| format!("{s};\n")).collect(),
                        Some(Err(e)) => e.to_string(),
                        None => String::new(),
                    };
                    act.push(Box::new(move |a| a.dialog = Some(Dialog::Value { title: "SQL that will run".into(), text, target: None })));
                }
                if ui.button("Discard").clicked() {
                    t.edits = Default::default();
                    t.error = None;
                }
            }
            if let Some(since) = t.running {
                if let Some(s) = &t.session
                    && ui.button("Cancel").clicked()
                {
                    self.cancel(s.clone());
                }
                ui.spinner();
                ui.label(secs(since.elapsed()));
            }
            if t.loaded && idle && info.key.is_empty() {
                ui.label(RichText::new("Not editable: no primary key").color(p.dim));
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.add_space(6.0);
                if ui.button("Export…").clicked() {
                    let full = qualified(&t.schema, &t.name, d);
                    let mut q = format!("SELECT * FROM {full}");
                    if !t.filter.trim().is_empty() {
                        q += &format!(" WHERE {}", t.filter);
                    }
                    let (c, db, n) = (tab.conn.clone(), tab.db.clone(), t.name.clone());
                    act.push(Box::new(move |a| a.dialog = Some(Dialog::export(c, db, q, full, &n))));
                }
                let rows = t.rs.rows();
                let can = idle && clean;
                if ui.add_enabled(can && rows >= limit, egui::Button::new("Next")).clicked() {
                    t.offset += rows;
                    reload = true;
                }
                if ui.add_enabled(can && t.offset > 0, egui::Button::new("Previous")).clicked() {
                    t.offset = t.offset.saturating_sub(limit);
                    reload = true;
                }
                let shown = if rows == 0 { "No rows".to_string() } else { format!("{}–{}", t.offset + 1, t.offset + rows) };
                match t.total {
                    Some(n) => {
                        ui.label(RichText::new(format!("{shown} of {n}")).color(p.dim));
                    }
                    None => {
                        if ui.button("Count").on_hover_text("Count every matching row").clicked() {
                            act.push(Box::new(move |a| a.count(id)));
                        }
                        ui.label(RichText::new(shown).color(p.dim));
                    }
                }
            });
        });
        ui.horizontal(|ui| {
            ui.add_space(8.0);
            ui.label(RichText::new("WHERE").font(mono()).color(p.keyword));
            let r = ui.add_enabled(
                idle && clean,
                egui::TextEdit::singleline(&mut t.filter_input).font(mono()).hint_text("id > 100 AND name LIKE 'a%'").desired_width(ui.available_width() - 70.0),
            );
            let enter = r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
            let clear = !t.filter.is_empty() && ui.button("Clear").clicked();
            if clear {
                t.filter_input.clear();
            }
            if enter || clear {
                t.filter = t.filter_input.clone();
                t.offset = 0;
                t.total = None;
                reload = true;
            }
        });
        if let Some(e) = &t.error {
            egui::Frame::NONE.inner_margin(egui::Margin::symmetric(8, 4)).show(ui, |ui| {
                ui.add(egui::Label::new(RichText::new(e).font(mono()).color(p.red)).wrap().selectable(true));
            });
        }
        if t.loaded {
            let first = t.offset;
            let sort = t.order.as_ref().map(|(c, d)| (c.as_str(), *d));
            // Generated columns are refused below, with the reason.
            let locked = [info.rowid.is_some()];
            let g = Grid { rs: &t.rs, edits: &t.edits, editable, locked: &locked, first_row: first, sort, sortable: idle && clean };
            let (resp, out) = g.show(ui, Id::unique(("data", id)), &mut t.grid);
            let GridOut { sort, commits, open, delete_rows } = out;
            for (r, c, v) in commits {
                let n = &t.rs.columns[c].name;
                if c == 0 && info.rowid.is_some() {
                    act.push(Box::new(move |a| a.toast_err("The row number is given by SQLite and cannot be changed here")));
                } else if info.columns.iter().any(|x| &x.name == n && x.generated) {
                    let n = n.clone();
                    act.push(Box::new(move |a| a.toast_err(format!("{n} is computed by the database and cannot be changed"))));
                } else if !t.edits.deleted.contains(&r) {
                    t.edits.set(&t.rs, r, c, v);
                }
            }
            if let Some(c) = sort {
                let n = t.rs.columns[c].name.clone();
                t.order = match t.order.take() {
                    Some((o, false)) if o == n => Some((n, true)),
                    Some((o, true)) if o == n => None,
                    _ => Some((n, false)),
                };
                t.offset = 0;
                reload = true;
            }
            if delete_rows && editable && let Some(((a, b), _)) = t.grid.range() {
                t.edits.delete(&t.rs, a..=b);
            }
            let value = |t: &TableTab, r: usize, c: usize| {
                let text = if let Cell::Text(x) = t.edits.cell(&t.rs, r, c) { x.to_string() } else { String::new() };
                Dialog::Value { title: t.rs.columns[c].name.clone(), text, target: (editable && locked.get(c) != Some(&true)).then_some((id, r, c)) }
            };
            if let Some((r, c)) = open {
                let v = value(t, r, c);
                act.push(Box::new(move |a| a.dialog = Some(v)));
            }
            resp.context_menu(|ui| {
                let Some((_, (r, c))) = t.grid.sel else { return };
                if r >= t.edits.rows(&t.rs) {
                    return;
                }
                copy_menu(ui, &t.rs, &t.edits, &t.grid, d, &qualified(&t.schema, &t.name, d));
                ui.separator();
                if ui.button("View value…").clicked() {
                    let v = value(t, r, c);
                    act.push(Box::new(move |a| a.dialog = Some(v)));
                    ui.close();
                }
                let col = t.rs.columns[c].clone();
                if r < t.rs.rows() && clean && ui.button("Show only rows with this value").clicked() {
                    let q = quote_ident(&col.name, d);
                    let v = t.rs.get(r, c);
                    let cond = v.map_or(format!("{q} IS NULL"), |_| format!("{q} = {}", export::literal(v, &col, t.rs.stored(r, c), d)));
                    t.filter = if t.filter.trim().is_empty() { cond } else { format!("({}) AND {cond}", t.filter) };
                    t.filter_input = t.filter.clone();
                    t.offset = 0;
                    t.total = None;
                    reload = true;
                    ui.close();
                }
                if r < t.rs.rows()
                    && let Some(fk) = info.foreign_keys.iter().find(|f| f.columns.contains(&col.name))
                    && ui.button(format!("Go to {}", fk.ref_table)).clicked()
                {
                    let conds: Vec<String> = fk
                        .columns
                        .iter()
                        .zip(&fk.ref_columns)
                        .filter_map(|(a, b)| {
                            let i = t.rs.columns.iter().position(|c| &c.name == a)?;
                            Some(format!("{} = {}", quote_ident(b, d), export::literal(Some(t.rs.get(r, i)?), &t.rs.columns[i], t.rs.stored(r, i), d)))
                        })
                        .collect();
                    if conds.len() == fk.columns.len() {
                        let (cn, s, n) = (tab.conn.clone(), fk.ref_schema.clone(), fk.ref_table.clone());
                        let db = if d == Dialect::MySql { s.clone() } else { tab.db.clone() };
                        act.push(Box::new(move |a| a.open_table(&cn, &db, &s, &n, conds.join(" AND "))));
                    }
                    ui.close();
                }
                if editable {
                    ui.separator();
                    if ui.button("Set NULL").clicked() {
                        if let Some(((r0, r1), (c0, c1))) = t.grid.range() {
                            for r in r0..=r1 {
                                for c in (c0..=c1).filter(|&c| locked.get(c) != Some(&true)) {
                                    t.edits.set(&t.rs, r, c, None);
                                }
                            }
                        }
                        ui.close();
                    }
                    if ui.button("Delete or restore rows").clicked() {
                        if let Some(((a, b), _)) = t.grid.range() {
                            t.edits.delete(&t.rs, a..=b);
                        }
                        ui.close();
                    }
                }
            });
        }
        if reload {
            act.push(Box::new(move |a| a.load_page(id)));
        }
        act
    }

    /// Store a value edited in the large viewer.
    pub(crate) fn set_cell(&mut self, (id, r, c): (u64, usize, usize), v: Option<String>) {
        let (rs, edits) = match self.tab(id).map(|t| &mut t.kind) {
            Some(TabKind::Table(t)) => (&t.rs, &mut t.edits),
            Some(TabKind::Console(t)) => match t.view.checked_sub(1).and_then(|i| t.results.get_mut(i)) {
                Some(v) => (&v.rs, &mut v.edits),
                None => return,
            },
            None => return,
        };
        if r < edits.rows(rs) && c < rs.columns.len() {
            edits.set(rs, r, c, v);
        }
    }
}
