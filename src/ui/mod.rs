mod complete;
mod dialogs;
mod editor;
mod grid;
mod tabs;
mod theme;
mod tree;

use crate::config::{self, ConnConfig, HistoryItem, SavedConsole, Secrets, State, keyring_store};
use crate::db::{Error, Result, Session, Txn, dump::Progress, meta};
use crate::sql::Dialect;
use crate::ssh::{self, Tunnels};
use dialogs::Dialog;
use eframe::egui::{self, Key, Modifiers, vec2};
use std::{
    collections::HashMap,
    future::Future,
    sync::{Arc, atomic::Ordering::Relaxed, mpsc},
    time::{Duration, Instant},
};
use tabs::{Console, Tab, TabKind, TableTab};

pub(crate) type Later = Box<dyn FnOnce(&mut App) + Send>;

#[derive(Default)]
pub(crate) enum Load<T> {
    #[default]
    No,
    Loading,
    Ok(T),
    Err(String),
}

impl<T> Load<T> {
    pub fn ok(&self) -> Option<&T> {
        if let Load::Ok(v) = self { Some(v) } else { None }
    }
}

/// Connection id and database ("" on MySQL connections means the server itself).
pub(crate) type DbKey = (String, String);
/// Connection, database, schema, table
pub(crate) type TableKey = (String, String, String, String);

pub struct App {
    pub(crate) ctx: egui::Context,
    logo: egui::TextureHandle,
    /// PostgreSQL, MySQL, MariaDB and SQLite, side by side.
    pub(crate) db_logos: egui::TextureHandle,
    rt: Option<tokio::runtime::Runtime>,
    tx: mpsc::Sender<Later>,
    rx: mpsc::Receiver<Later>,
    tunnels: Arc<Tunnels>,
    pub(crate) conns: Vec<Arc<ConnConfig>>,
    secrets: HashMap<String, Secrets>,
    /// Shared sessions for browsing.
    meta: HashMap<DbKey, Arc<Session>>,
    pub(crate) databases: HashMap<String, Load<Vec<String>>>,
    pub(crate) schemas: HashMap<DbKey, Load<Arc<Vec<meta::Schema>>>>,
    pub(crate) tables: HashMap<TableKey, Load<Arc<meta::TableInfo>>>,
    pub(crate) tree: tree::TreeState,
    pub(crate) tabs: Vec<Tab>,
    pub(crate) active: usize,
    /// The tab last scrolled into view.
    pub(crate) shown_tab: u64,
    next_id: u64,
    pub(crate) dialog: Option<Dialog>,
    /// What had the keyboard before a dialog opened.
    focus_back: Option<egui::Id>,
    toasts: Vec<(Instant, bool, String)>,
    pub(crate) state: State,
    pub(crate) history: Vec<HistoryItem>,
    dirty_since: Option<Instant>,
    quitting: bool,
    /// Databases being exported or imported.
    jobs: Vec<(String, Arc<Progress>)>,
    rss: (Option<Instant>, u64),
}

/// Rendered from assets/burrow.svg
fn logo_image() -> egui::IconData {
    eframe::icon_data::from_png_bytes(include_bytes!("../../assets/burrow.png")).expect("the embedded logo is valid")
}

pub fn launch() -> eframe::Result {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Burrow")
            .with_app_id("burrow")
            .with_icon(logo_image())
            .with_inner_size([1280.0, 800.0])
            .with_min_inner_size([760.0, 460.0]),
        renderer: eframe::Renderer::Glow,
        ..Default::default()
    };
    eframe::run_native("Burrow", options, Box::new(|cc| Ok(Box::new(App::new(&cc.egui_ctx)))))
}

/// Return freed result memory to the system.
pub(crate) fn trim_memory() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    unsafe {
        libc::malloc_trim(0);
    }
}

fn rss_bytes() -> u64 {
    // Resident pages minus shared ones: what this program costs on its own.
    let s = std::fs::read_to_string("/proc/self/statm").unwrap_or_default();
    let v: Vec<u64> = s.split(' ').filter_map(|x| x.trim().parse().ok()).collect();
    v.get(1).zip(v.get(2)).map_or(0, |(r, sh)| r.saturating_sub(*sh) * 4096)
}

pub(crate) fn needs_login(e: &Error) -> bool {
    let Error::Db(d) = e else { return false };
    matches!(d.code.as_str(), "28P01" | "28000" | "1045" | "1698")
        || ["password missing", "wrong password", "passphrase"].iter().any(|m| d.message.contains(m))
}

impl App {
    fn new(ctx: &egui::Context) -> Self {
        theme::apply(ctx);
        let (tx, rx) = mpsc::channel();
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .max_blocking_threads(4)
            .enable_all()
            .build()
            .expect("cannot start the async runtime");
        let mut toasts = vec![];
        let mut or_warn = |e: String| toasts.push((Instant::now(), true, e));
        let conns = config::load_connections().unwrap_or_else(|e| {
            or_warn(e);
            vec![]
        });
        let state = config::load_state().unwrap_or_else(|e| {
            or_warn(e);
            State::default()
        });
        ctx.set_theme(if state.dark { egui::Theme::Dark } else { egui::Theme::Light });
        ctx.set_zoom_factor(state.zoom.clamp(0.6, 2.5));
        let texture = |name: &str, i: egui::IconData| {
            ctx.load_texture(
                name,
                egui::ColorImage::from_rgba_unmultiplied([i.width as usize, i.height as usize], &i.rgba),
                egui::TextureOptions::LINEAR.with_mipmap_mode(Some(egui::TextureFilter::Linear)),
            )
        };
        let logo = texture("logo", logo_image());
        // Rendered from assets/logos/*.svg
        let db_logos = eframe::icon_data::from_png_bytes(include_bytes!("../../assets/databases.png")).expect("the embedded logos are valid");
        let db_logos = texture("databases", db_logos);
        let mut app = App {
            ctx: ctx.clone(),
            logo,
            db_logos,
            rt: Some(rt),
            tx,
            rx,
            tunnels: Default::default(),
            conns: conns.into_iter().map(Arc::new).collect(),
            secrets: HashMap::new(),
            meta: HashMap::new(),
            databases: HashMap::new(),
            schemas: HashMap::new(),
            tables: HashMap::new(),
            tree: Default::default(),
            tabs: vec![],
            active: 0,
            shown_tab: 0,
            next_id: 1,
            dialog: None,
            focus_back: None,
            toasts,
            history: config::load_history(),
            state,
            dirty_since: None,
            quitting: false,
            jobs: vec![],
            rss: (None, 0),
        };
        for c in std::mem::take(&mut app.state.consoles) {
            if app.conn(&c.conn_id).is_some() {
                app.open_console(&c.conn_id, &c.database, Some(c.title), c.text);
            }
        }
        app.active = 0;
        app
    }

    pub(crate) fn conn(&self, id: &str) -> Option<Arc<ConnConfig>> {
        self.conns.iter().find(|c| c.id == id).cloned()
    }

    /// Run a future in the background; what it returns is applied on the UI thread.
    pub(crate) fn spawn<F: FnOnce(&mut App) + Send + 'static>(&self, f: impl Future<Output = F> + Send + 'static) {
        let (tx, ctx) = (self.tx.clone(), self.ctx.clone());
        if let Some(rt) = &self.rt {
            rt.spawn(async move {
                let done = f.await;
                let _ = tx.send(Box::new(done));
                ctx.request_repaint();
            });
        }
    }

    fn blocking<T: Send + 'static>(&self, f: impl FnOnce() -> T + Send + 'static, then: impl FnOnce(&mut App, T) + Send + 'static) {
        self.spawn(async move {
            match tokio::task::spawn_blocking(f).await {
                Ok(v) => Box::new(move |a: &mut App| then(a, v)) as Later,
                Err(_) => Box::new(|a: &mut App| a.toast_err("A background task failed")),
            }
        });
    }

    pub(crate) fn toast(&mut self, m: impl Into<String>) {
        self.toasts.push((Instant::now(), false, m.into()));
    }
    pub(crate) fn toast_err(&mut self, m: impl Into<String>) {
        self.toasts.push((Instant::now(), true, m.into()));
    }
    pub(crate) fn touch(&mut self) {
        self.dirty_since.get_or_insert_with(Instant::now);
    }

    // ---- connections ----

    /// Make sure the passwords of a connection are at hand, asking if necessary.
    pub(crate) fn with_secrets(&mut self, id: &str, then: impl FnOnce(&mut App) + Send + 'static) {
        if self.secrets.contains_key(id) {
            return then(self);
        }
        let Some(c) = self.conn(id) else { return };
        if c.dialect == Dialect::Sqlite {
            // A file has no password.
            self.secrets.insert(id.into(), Secrets::default());
            return then(self);
        }
        if !c.save_password {
            self.ask_password(&c, None, Box::new(then));
            return;
        }
        let id = id.to_string();
        let key = id.clone();
        self.blocking(
            move || keyring_store::load(&key),
            move |a, r| {
                match r {
                    Ok(s) => {
                        a.secrets.insert(id, s);
                        then(a);
                    }
                    Err(e) => {
                        if let Some(c) = a.conn(&id) {
                            a.ask_password(&c, Some(format!("The system keyring is not available ({e})")), Box::new(then));
                        }
                    }
                };
            },
        );
    }

    fn ask_password(&mut self, c: &ConnConfig, why: Option<String>, then: Later) {
        let have = self.secrets.get(&c.id).cloned().unwrap_or_default();
        self.dialog = Some(Dialog::Password { conn: c.id.clone(), secrets: have, why, then: Some(then), focus: true });
    }

    pub(crate) fn set_secrets(&mut self, c: &ConnConfig, s: Secrets) {
        if c.save_password && c.dialect != Dialect::Sqlite {
            let (id, v) = (c.id.clone(), s.clone());
            self.blocking(
                move || keyring_store::save(&id, &v),
                |a, r| {
                    if let Err(e) = r {
                        let fix = if config::in_snap() { format!(". To allow it, run in a terminal: sudo snap connect {}:password-manager-service", config::SNAP) } else { String::new() };
                        a.toast_err(format!("The password could not be stored in the system keyring and will be asked again next time: {e}{fix}"));
                    }
                },
            );
        }
        self.secrets.insert(c.id.clone(), s);
    }

    /// Show problems that need an answer (host key, password) and retry afterwards.
    /// Returns the message to display, if any.
    pub(crate) fn conn_problem(&mut self, id: &str, e: Error, retry: impl FnOnce(&mut App) + Send + 'static) -> String {
        let msg = e.to_string();
        if self.dialog.is_none() {
            if let Error::UnknownHostKey(p) = e {
                self.dialog = Some(Dialog::HostKey { prompt: p, then: Some(Box::new(retry)) });
            } else if needs_login(&e)
                && let Some(c) = self.conn(id).filter(|c| c.dialect != Dialect::Sqlite)
            {
                self.ask_password(&c, Some(msg.clone()), Box::new(retry));
            }
        }
        msg
    }

    pub(crate) fn session(&self, id: &str, db: &str, found_rows: bool) -> Option<Arc<Session>> {
        let c = self.conn(id)?;
        let s = self.secrets.get(id).cloned().unwrap_or_default();
        Some(Session::new(c, s, db, found_rows, self.tunnels.clone()))
    }

    /// The shared browsing session. MySQL and SQLite need one per connection, PostgreSQL one per database.
    pub(crate) fn meta_session(&mut self, id: &str, db: &str) -> Option<Arc<Session>> {
        let c = self.conn(id)?;
        let db = if c.dialect == Dialect::Postgres { db } else { "" };
        let key = (id.to_string(), db.to_string());
        if let Some(s) = self.meta.get(&key) {
            return Some(s.clone());
        }
        let s = self.session(id, db, false)?;
        self.meta.insert(key, s.clone());
        Some(s)
    }

    pub(crate) fn connect(&mut self, id: &str) {
        if matches!(self.databases.get(id), Some(Load::Loading)) {
            return;
        }
        self.databases.insert(id.into(), Load::Loading);
        self.tree.open(id);
        let id = id.to_string();
        self.with_secrets(&id.clone(), move |a| a.load_databases(&id));
    }

    pub(crate) fn load_databases(&mut self, id: &str) {
        let Some(s) = self.meta_session(id, "") else { return };
        let refresh = matches!(self.databases.insert(id.into(), Load::Loading), Some(Load::Ok(_)));
        let id = id.to_string();
        self.spawn(async move {
            let r = meta::databases(&s).await;
            let maria = if r.is_ok() { meta::is_mariadb(&s).await.ok() } else { None };
            let warning = if r.is_ok() && !refresh { s.warning().await } else { None };
            Box::new(move |a: &mut App| match r {
                Ok(d) => {
                    // Go straight to the tables the user most likely wants.
                    let start = match s.dialect() {
                        Dialect::Postgres if s.database.is_empty() => "postgres".to_string(),
                        _ => s.database.clone(),
                    };
                    if d.contains(&start) {
                        a.tree.open(&format!("{id}/{start}"));
                        a.load_schemas(&id, &start);
                    }
                    let changed = match maria {
                        Some(true) => a.state.mariadb.insert(id.clone()),
                        Some(false) => a.state.mariadb.remove(&id),
                        None => false,
                    };
                    if changed {
                        a.touch();
                    }
                    a.databases.insert(id, Load::Ok(d));
                    if let Some(w) = warning {
                        a.toast_err(w);
                    }
                }
                Err(e) => {
                    let k = id.clone();
                    let m = a.conn_problem(&id, e, move |a| {
                        a.meta.retain(|m, _| m.0 != k);
                        a.load_databases(&k);
                    });
                    a.databases.insert(id, Load::Err(m));
                }
            })
        });
    }

    pub(crate) fn load_schemas(&mut self, id: &str, db: &str) {
        let key = (id.to_string(), db.to_string());
        if matches!(self.schemas.get(&key), Some(Load::Loading)) {
            return;
        }
        // Keep showing the old tree while refreshing.
        if !matches!(self.schemas.get(&key), Some(Load::Ok(_))) {
            self.schemas.insert(key.clone(), Load::Loading);
        }
        let (i, d) = key.clone();
        self.with_secrets(&i.clone(), move |a| {
            let Some(s) = a.meta_session(&i, &d) else { return };
            a.spawn(async move {
                let r = meta::schemas(&s, &d).await;
                Box::new(move |a: &mut App| {
                    let v = match r {
                        Ok(v) => Load::Ok(Arc::new(v)),
                        Err(e) => {
                            let (i, d) = key.clone();
                            Load::Err(a.conn_problem(&key.0, e, move |a| {
                                a.meta.retain(|m, _| m.0 != i);
                                a.schemas.remove(&(i.clone(), d.clone()));
                                a.load_schemas(&i, &d);
                            }))
                        }
                    };
                    a.schemas.insert(key, v);
                    a.catalog_changed();
                })
            });
        });
    }

    fn catalog_changed(&mut self) {
        for t in &mut self.tabs {
            if let TabKind::Console(c) = &mut t.kind {
                c.editor.catalog_changed();
            }
        }
    }

    /// Details of a table, fetched on first use.
    pub(crate) fn load_table(&mut self, key: &TableKey) {
        if self.tables.contains_key(key) || !self.secrets.contains_key(&key.0) {
            return;
        }
        let Some(s) = self.meta_session(&key.0, &key.1) else { return };
        self.tables.insert(key.clone(), Load::Loading);
        let key = key.clone();
        self.spawn(async move {
            let r = meta::table(&s, &key.2, &key.3).await;
            Box::new(move |a: &mut App| {
                a.tables.insert(key, r.map_or_else(|e| Load::Err(e.to_string()), |t| Load::Ok(Arc::new(t))));
                a.catalog_changed();
            })
        });
    }

    pub(crate) fn refresh_db(&mut self, id: &str, db: &str) {
        self.tables.retain(|k, _| !(k.0 == id && k.1 == db));
        self.load_schemas(id, db);
    }

    pub(crate) fn refresh_all(&mut self, id: &str) {
        self.load_databases(id);
        let dbs: Vec<String> = self.schemas.keys().filter(|k| k.0 == id).map(|k| k.1.clone()).collect();
        for d in dbs {
            self.refresh_db(id, &d);
        }
    }

    /// Close every session and forget what was loaded. Open tabs stay and reconnect on use.
    pub(crate) fn disconnect(&mut self, id: &str) {
        self.meta.retain(|k, _| k.0 != id);
        self.databases.remove(id);
        self.schemas.retain(|k, _| k.0 != id);
        self.tables.retain(|k, _| k.0 != id);
        self.secrets.remove(id);
        self.tunnels.close(id);
        for t in &mut self.tabs {
            t.drop_session(id, None);
        }
        trim_memory();
    }

    pub(crate) fn save_conn(&mut self, c: ConnConfig, s: Secrets) {
        self.disconnect(&c.id);
        let id = c.id.clone();
        self.set_secrets(&c, s);
        // A connection that was always a file never had a password.
        let had = self.conn(&id).is_some_and(|old| old.dialect != Dialect::Sqlite);
        if !c.save_password || (had && c.dialect == Dialect::Sqlite) {
            // Remove what an earlier version of this connection stored.
            let id = id.clone();
            self.blocking(move || drop(keyring_store::delete(&id)), |_, _| {});
        }
        match self.conns.iter_mut().find(|x| x.id == id) {
            Some(x) => *x = Arc::new(c),
            None => self.conns.push(Arc::new(c)),
        }
        self.write_conns();
        self.connect(&id);
    }

    pub(crate) fn remove_conn(&mut self, id: &str) {
        let file = self.conn(id).is_some_and(|c| c.dialect == Dialect::Sqlite);
        self.disconnect(id);
        self.tabs.retain(|t| t.conn != id);
        self.active = self.active.min(self.tabs.len().saturating_sub(1));
        self.conns.retain(|c| c.id != id);
        self.state.mariadb.remove(id);
        self.write_conns();
        self.touch();
        let id = id.to_string();
        if !file {
            self.blocking(move || drop(keyring_store::delete(&id)), |_, _| {});
        }
    }

    fn write_conns(&mut self) {
        let v: Vec<ConnConfig> = self.conns.iter().map(|c| (**c).clone()).collect();
        if let Err(e) = config::save_connections(&v) {
            self.toast_err(format!("Could not save the connections: {e}"));
        }
    }

    // ---- tabs ----

    fn push_tab(&mut self, conn: &str, db: &str, title: String, kind: TabKind) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        self.tabs.push(Tab { id, conn: conn.into(), db: db.into(), title, kind });
        self.active = self.tabs.len() - 1;
        id
    }

    pub(crate) fn open_console(&mut self, conn: &str, db: &str, title: Option<String>, text: String) {
        let title = title.unwrap_or_else(|| {
            let used: Vec<&str> = self.tabs.iter().map(|t| t.title.as_str()).collect();
            (1..).map(|n| format!("Console {n}")).find(|t| !used.contains(&t.as_str())).unwrap()
        });
        self.touch();
        let mut c = Console::new(text);
        // Start typing at the end.
        c.editor.goto = Some(c.text.len()..c.text.len());
        self.push_tab(conn, db, title, TabKind::Console(Box::new(c)));
    }

    pub(crate) fn open_table(&mut self, conn: &str, db: &str, schema: &str, name: &str, filter: String) {
        if filter.is_empty()
            && let Some(i) = self.tabs.iter().position(|t| {
                t.conn == conn && t.db == db && matches!(&t.kind, TabKind::Table(x) if x.schema == schema && x.name == name && x.filter.is_empty())
            })
        {
            self.active = i;
            return;
        }
        let t = TableTab::new(schema, name, filter);
        let id = self.push_tab(conn, db, name.to_string(), TabKind::Table(Box::new(t)));
        self.load_page(id);
    }

    pub(crate) fn tab(&mut self, id: u64) -> Option<&mut Tab> {
        self.tabs.iter_mut().find(|t| t.id == id)
    }

    pub(crate) fn close_tab(&mut self, id: u64, force: bool) {
        let Some(i) = self.tabs.iter().position(|t| t.id == id) else { return };
        if !force && let Some(why) = self.tabs[i].unsaved() {
            self.active = i;
            self.dialog = Some(Dialog::Confirm {
                title: format!("Close {}?", self.tabs[i].title),
                text: why,
                button: "Close and discard".into(),
                then: Some(Box::new(move |a| a.close_tab(id, true))),
            });
            return;
        }
        let mut t = self.tabs.remove(i);
        if let Some(s) = t.running_session() {
            self.spawn(async move {
                s.cancel().await;
                Box::new(|_: &mut App| ())
            });
        }
        drop(t);
        if self.active > i || self.active >= self.tabs.len() {
            self.active = self.active.saturating_sub(1);
        }
        trim_memory();
        // Show the lower number right away.
        self.rss.0 = None;
        self.ctx.request_repaint();
        self.touch();
    }

    fn save_state(&mut self) {
        self.dirty_since = None;
        self.state.consoles = self
            .tabs
            .iter()
            .filter_map(|t| match &t.kind {
                TabKind::Console(c) => Some(SavedConsole { conn_id: t.conn.clone(), database: t.db.clone(), title: t.title.clone(), text: c.text.clone() }),
                _ => None,
            })
            .collect();
        self.state.zoom = self.ctx.zoom_factor();
        let r = config::save_state(&self.state);
        self.state.consoles.clear();
        if let Err(e) = r {
            self.toast_err(format!("Could not save your consoles: {e}"));
        }
    }

    pub(crate) fn add_history(&mut self, h: HistoryItem) {
        // Statements such as ALTER ROLE … PASSWORD must not end up in a file.
        let l = h.sql.to_lowercase();
        if l.contains("password") || l.contains("identified by") {
            return;
        }
        let _ = config::append_history(&h);
        self.history.insert(0, h);
        self.history.truncate(1000);
    }

    // ---- drawing ----

    fn shortcuts(&mut self, ui: &mut egui::Ui) {
        let hit = |k: Key| ui.input_mut(|i| i.consume_key(Modifiers::COMMAND, k));
        let (new, close) = (hit(Key::T), hit(Key::W));
        if new && let Some((c, d)) = self.tabs.get(self.active).map(|t| (t.conn.clone(), t.db.clone())).or_else(|| self.tree.target(&self.conns)) {
            self.open_console(&c, &d, None, String::new());
        }
        if close && let Some(t) = self.tabs.get(self.active) {
            self.close_tab(t.id, false);
        }
        for (step, m) in [(1, Modifiers::CTRL), (self.tabs.len().max(1) - 1, Modifiers::CTRL | Modifiers::SHIFT)] {
            if !self.tabs.is_empty() && ui.input_mut(|i| i.consume_key(m, Key::Tab)) {
                self.active = (self.active + step) % self.tabs.len();
            }
        }
    }

    fn logo(&self, size: f32) -> egui::Image<'static> {
        egui::Image::new((self.logo.id(), vec2(size, size)))
    }

    fn top_bar(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.add(self.logo(24.0)).on_hover_text(concat!("Burrow ", env!("CARGO_PKG_VERSION")));
            ui.add_space(2.0);
            if theme::primary(ui, true, "+ Connection").clicked() {
                self.dialog = Some(Dialog::edit(ConnConfig::default(), Secrets::default(), true));
            }
            let target = self.tree.target(&self.conns).or_else(|| self.tabs.get(self.active).map(|t| (t.conn.clone(), t.db.clone())));
            if ui.add_enabled(target.is_some(), egui::Button::new("New console")).on_hover_text("Ctrl+T").clicked()
                && let Some((c, d)) = target
            {
                self.open_console(&c, &d, None, String::new());
            }
            if ui.button("History").clicked() {
                self.dialog = Some(Dialog::History { filter: String::new() });
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button(if self.state.dark { "Light" } else { "Dark" }).on_hover_text("Switch theme").clicked() {
                    self.state.dark = !self.state.dark;
                    self.ctx.set_theme(if self.state.dark { egui::Theme::Dark } else { egui::Theme::Light });
                    self.touch();
                }
                if ui.button("Shortcuts").clicked() {
                    self.dialog = Some(Dialog::Shortcuts);
                }
            });
        });
    }

    fn status_bar(&mut self, ui: &mut egui::Ui) {
        let p = theme::palette(ui);
        let mut finish = None;
        ui.horizontal(|ui| {
            if let Some(t) = self.tabs.get(self.active)
                && let Some(c) = self.conns.iter().find(|c| c.id == t.conn)
            {
                ui.label(egui::RichText::new(format!("{} / {}", c.title(), match (t.db.as_str(), c.dialect) { ("", Dialect::Sqlite) => c.default_db(), ("", _) => "default", (db, _) => db })).color(p.dim));
                if c.read_only {
                    ui.colored_label(p.amber, "read-only");
                }
                if c.ssh.enabled {
                    ui.label(egui::RichText::new(format!("SSH {}", c.ssh.host)).color(p.dim));
                }
                let txn = t.txn();
                if txn != Txn::Idle {
                    ui.separator();
                    ui.colored_label(if txn == Txn::Open { p.amber } else { p.red }, if txn == Txn::Open { "Transaction open" } else { "Transaction failed" });
                    let free = !t.is_running();
                    if txn == Txn::Open && ui.add_enabled(free, egui::Button::new("Commit").small()).clicked() {
                        finish = Some((t.id, "COMMIT"));
                    }
                    if ui.add_enabled(free, egui::Button::new("Roll back").small()).clicked() {
                        finish = Some((t.id, "ROLLBACK"));
                    }
                }
            }
            // A job whose dialog was closed
            if self.dialog.is_none() {
                for (what, j) in &self.jobs {
                    ui.separator();
                    ui.spinner();
                    ui.label(format!("{what} ({})", dialogs::bytes(j.done.load(Relaxed))));
                    if ui.small_button("Stop").clicked() {
                        j.stop();
                    }
                    ui.ctx().request_repaint_after(Duration::from_millis(200));
                }
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if self.rss.0.is_none_or(|t| t.elapsed() > Duration::from_secs(2)) {
                    self.rss = (Some(Instant::now()), rss_bytes());
                }
                ui.label(egui::RichText::new(format!("{} MB", self.rss.1 >> 20)).color(p.dim)).on_hover_text("Memory used by Burrow");
            });
        });
        if let Some((id, sql)) = finish {
            self.run_console(id, sql.into(), 0, true);
        }
    }

    fn toasts(&mut self, ui: &egui::Ui) {
        self.toasts.retain(|(t, bad, _)| t.elapsed() < Duration::from_secs(if *bad { 12 } else { 4 }));
        if self.toasts.is_empty() {
            return;
        }
        self.ctx.request_repaint_after(Duration::from_millis(500));
        let p = theme::palette(ui);
        let mut close = None;
        egui::Area::new(egui::Id::unique("toasts")).order(egui::Order::Tooltip).anchor(egui::Align2::RIGHT_BOTTOM, vec2(-14.0, -38.0)).show(&self.ctx.clone(), |ui| {
            for (i, (_, bad, m)) in self.toasts.iter().enumerate() {
                let f = egui::Frame::popup(ui.style()).stroke(egui::Stroke::new(1.0, if *bad { p.red } else { p.green })).inner_margin(10.0);
                let r = f.show(ui, |ui| {
                    ui.set_max_width(420.0);
                    ui.label(m);
                });
                if r.response.interact(egui::Sense::click()).clicked() {
                    close = Some(i);
                }
            }
        });
        if let Some(i) = close {
            self.toasts.remove(i);
        }
    }

    fn welcome(&mut self, ui: &mut egui::Ui) {
        ui.vertical_centered(|ui| {
            ui.add_space((ui.available_height() * 0.5 - 150.0).max(10.0));
            ui.add(self.logo(88.0));
            ui.add_space(6.0);
            ui.label(egui::RichText::new("Burrow").size(26.0).strong());
            ui.add_space(14.0);
            ui.heading(if self.conns.is_empty() { "Connect to a database" } else { "Nothing open" });
            ui.add_space(4.0);
            let dim = theme::palette(ui).dim;
            if self.conns.is_empty() {
                ui.colored_label(dim, "PostgreSQL or MySQL, on this machine or through SSH, or a SQLite file.");
                ui.add_space(12.0);
                if theme::primary(ui, true, "+ Connection").clicked() {
                    self.dialog = Some(Dialog::edit(ConnConfig::default(), Secrets::default(), true));
                }
            } else {
                ui.colored_label(dim, "Double-click a table on the left to see its rows, or press Ctrl+T for a SQL console.");
            }
        });
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _: &mut eframe::Frame) {
        // Dropping database connections needs the runtime.
        let handle = self.rt.as_ref().map(|r| r.handle().clone());
        let _guard = handle.as_ref().map(|h| h.enter());
        while let Ok(f) = self.rx.try_recv() {
            f(self);
        }

        if ui.input(|i| i.viewport().close_requested()) && !self.quitting {
            let mut open: Vec<String> = self.tabs.iter().filter_map(|t| t.unsaved().map(|w| format!("{}: {w}", t.title))).collect();
            open.extend(self.jobs.iter().map(|(what, _)| format!("{what} is not finished and will be stopped.")));
            if !open.is_empty() {
                self.ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                self.dialog = Some(Dialog::Confirm {
                    title: "Quit Burrow?".into(),
                    text: open.join("\n"),
                    button: "Quit and discard".into(),
                    then: Some(Box::new(|a| {
                        a.quitting = true;
                        a.ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    })),
                });
            }
        }

        if self.dialog.is_none() {
            self.shortcuts(ui);
        }
        let bar = |s: &egui::Style| egui::Frame::side_top_panel(s).inner_margin(egui::Margin::symmetric(8, 6));
        egui::Panel::top("top").frame(bar(ui.style())).show(ui, |ui| self.top_bar(ui));
        egui::Panel::bottom("status").frame(bar(ui.style()).inner_margin(egui::Margin::symmetric(8, 2))).show(ui, |ui| self.status_bar(ui));
        egui::Panel::left("tree")
            .default_size(270.0)
            .size_range(170.0..=600.0)
            .resizable(true)
            .frame(bar(ui.style()).inner_margin(egui::Margin::symmetric(6, 6)))
            .show(ui, |ui| self.show_tree(ui));
        egui::CentralPanel::default().frame(egui::Frame::central_panel(ui.style()).inner_margin(0.0)).show(ui, |ui| {
            if self.tabs.is_empty() {
                self.welcome(ui);
            } else {
                self.show_tabs(ui);
            }
        });
        if self.dialog.is_some() {
            if self.focus_back.is_none() {
                self.focus_back = ui.memory(|m| m.focused());
            }
            self.show_dialog(ui);
            if self.dialog.is_none() {
                self.ctx.request_repaint();
            }
        } else if self.focus_back.is_some() {
            // egui blocks focus outside a dialog until a frame passed without it.
            if ui.memory(|m| m.top_modal_layer().is_none()) {
                let id = self.focus_back.take().unwrap();
                ui.memory_mut(|m| m.request_focus(id));
            }
            self.ctx.request_repaint();
        }
        self.toasts(ui);

        if let Some(t) = self.dirty_since {
            if t.elapsed() > Duration::from_secs(3) {
                self.save_state();
            } else {
                self.ctx.request_repaint_after(Duration::from_secs(3));
            }
        }
    }

    fn on_exit(&mut self, _: Option<&eframe::glow::Context>) {
        self.save_state();
        for (_, j) in &self.jobs {
            j.stop();
        }
        {
            let handle = self.rt.as_ref().map(|r| r.handle().clone());
            let _guard = handle.as_ref().map(|h| h.enter());
            self.tabs.clear();
            self.meta.clear();
        }
        // SQLite then removes the files it keeps next to open databases.
        crate::db::lite::wait_closed(Duration::from_millis(1500));
        if let Some(rt) = self.rt.take() {
            rt.shutdown_timeout(Duration::from_millis(500));
        }
    }
}

/// Test a connection that has not been saved.
pub(crate) async fn test_connection(c: ConnConfig, s: Secrets) -> Result<String> {
    Session::new(Arc::new(c), s, "", false, Default::default()).ping().await
}

pub(crate) fn trust_host(p: &ssh::HostKeyPrompt) -> std::result::Result<(), String> {
    ssh::trust(p)
}
