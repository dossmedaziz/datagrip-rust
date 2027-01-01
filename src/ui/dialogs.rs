use super::theme::{destructive, mono, palette, primary};
use super::{App, Later, test_connection, trust_host};
use crate::config::{ConnConfig, Secrets, SshAuth, TlsMode};
use crate::db::{Error, dump};
use crate::export::{self, Format};
use crate::sql::{Dialect, qualified, quote_ident};
use crate::ssh::HostKeyPrompt;
use eframe::egui::{self, Id, Key, RichText, TextEdit, Ui};
use std::{path::{Path, PathBuf}, sync::{Arc, atomic::Ordering::Relaxed}, time::Duration};

#[derive(Default)]
pub(crate) enum Test {
    #[default]
    None,
    Running,
    Ok(String),
    Err(String),
}

pub(crate) struct Edit {
    c: ConnConfig,
    s: Secrets,
    new: bool,
    port: String,
    ssh_port: String,
    /// SQLite: make the file when it does not exist.
    create: bool,
    test: Test,
    run: u64,
}

pub(crate) struct NewColumn {
    name: String,
    ty: String,
    not_null: bool,
    pk: bool,
    default: String,
}

pub(crate) struct NewTable {
    conn: String,
    db: String,
    schema: String,
    dialect: Dialect,
    name: String,
    columns: Vec<NewColumn>,
    focus: bool,
}

pub(crate) struct Export {
    conn: String,
    db: String,
    sql: String,
    table: String,
    format: Format,
    path: String,
    running: bool,
    error: Option<String>,
}

/// A whole database to or from a file.
pub(crate) struct Dump {
    conn: String,
    db: String,
    name: String,
    dialect: Dialect,
    import: bool,
    options: dump::Options,
    path: String,
    running: Option<Arc<dump::Progress>>,
    error: Option<String>,
}

pub(crate) enum Dialog {
    Connection(Box<Edit>),
    Password { conn: String, secrets: Secrets, why: Option<String>, then: Option<Later>, focus: bool },
    HostKey { prompt: Box<HostKeyPrompt>, then: Option<Later> },
    Confirm { title: String, text: String, button: String, then: Option<Later> },
    RunSql { title: String, conn: String, db: String, sql: String, danger: bool, close_db: Option<String>, running: bool, error: Option<String>, focus: bool },
    NewTable(NewTable),
    Export(Export),
    Dump(Dump),
    /// `target` (tab, row, column) makes the value editable.
    Value { title: String, text: String, target: Option<(u64, usize, usize)> },
    History { filter: String },
    Shortcuts,
}

impl Dialog {
    pub fn edit(c: ConnConfig, s: Secrets, new: bool) -> Self {
        Dialog::Connection(Box::new(Edit { port: c.port.to_string(), ssh_port: c.ssh.port.to_string(), c, s, new, create: false, test: Test::None, run: 0 }))
    }
    pub fn export(conn: String, db: String, sql: String, table: String, name: &str) -> Self {
        let path = default_path(name, "csv");
        Dialog::Export(Export { conn, db, sql, table, format: Format::Csv, path, running: false, error: None })
    }
    /// `name` is what the user calls the database.
    pub fn dump(conn: String, db: String, name: String, dialect: Dialect, import: bool) -> Self {
        let options = dump::Options { kind: dump::Kind::Sql, parts: dump::Parts::All, owners: false };
        let path = if import { String::new() } else { default_path(&format!("{}-{}", file_stem(&name), today()), "sql") };
        Dialog::Dump(Dump { conn, db, name, dialect, import, options, path, running: None, error: None })
    }
}

/// What the desktop's file window is for.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Pick {
    Save,
    /// Endings of SQL scripts and dumps
    Import,
    Open,
}

const SQLITE_FILES: &[&str] = &["sqlite", "sqlite3", "db", "db3", "s3db", "sl3"];

/// `shop` for `shop.db`.
fn file_stem(name: &str) -> &str {
    name.rsplit_once('.').filter(|(stem, ext)| !stem.is_empty() && SQLITE_FILES.contains(ext)).map_or(name, |(stem, _)| stem)
}

fn default_path(name: &str, ext: &str) -> String {
    let dir = crate::config::downloads().or_else(crate::config::home).unwrap_or_default();
    let safe: String = name.chars().map(|c| if c.is_alphanumeric() || "-_.".contains(c) { c } else { '_' }).collect();
    dir.join(format!("{safe}.{ext}")).display().to_string()
}

/// The local date as 2026-12-28.
fn today() -> String {
    unsafe {
        let now = libc::time(std::ptr::null_mut());
        let mut t: libc::tm = std::mem::zeroed();
        libc::localtime_r(&now, &mut t);
        format!("{:04}-{:02}-{:02}", t.tm_year + 1900, t.tm_mon + 1, t.tm_mday)
    }
}

/// What was typed as a path, with `~` spelled out.
fn full_path(typed: &str) -> PathBuf {
    match (typed.trim().strip_prefix("~/"), crate::config::home()) {
        (Some(r), Some(h)) => h.join(r),
        _ => typed.trim().into(),
    }
}

fn with_ext(path: &mut String, from: &str, to: &str) {
    if let Some(s) = path.strip_suffix(&format!(".{from}")) {
        *path = format!("{s}.{to}");
    }
}

pub(crate) fn bytes(n: u64) -> String {
    match n {
        0..1024 => format!("{n} bytes"),
        1024..1_048_576 => format!("{} KB", n >> 10),
        _ => format!("{:.1} MB", n as f64 / 1_048_576.0),
    }
}

impl NewTable {
    pub fn new(conn: String, db: String, schema: String, dialect: Dialect) -> Self {
        let id = match dialect {
            Dialect::Postgres => "bigint GENERATED ALWAYS AS IDENTITY",
            Dialect::MySql => "bigint AUTO_INCREMENT",
            // Exactly this word numbers the rows by itself.
            Dialect::Sqlite => "INTEGER",
        };
        let text = if dialect == Dialect::Sqlite { "TEXT" } else { "varchar(255)" };
        let col = |name: &str, ty: &str, pk| NewColumn { name: name.into(), ty: ty.into(), not_null: pk, pk, default: String::new() };
        Self { conn, db, schema, dialect, name: "new_table".into(), columns: vec![col("id", id, true), col("name", text, false)], focus: true }
    }

    pub fn sql(&self) -> String {
        let d = self.dialect;
        let used: Vec<_> = self.columns.iter().filter(|c| !c.name.trim().is_empty()).collect();
        let mut lines: Vec<String> = used
            .iter()
            .map(|c| {
                let mut l = format!("    {} {}", quote_ident(c.name.trim(), d), c.ty.trim());
                if c.not_null || c.pk {
                    l += " NOT NULL";
                }
                if !c.default.trim().is_empty() {
                    l += &format!(" DEFAULT {}", c.default.trim());
                }
                l
            })
            .collect();
        let pk: Vec<_> = used.iter().filter(|c| c.pk).map(|c| quote_ident(c.name.trim(), d)).collect();
        if !pk.is_empty() {
            lines.push(format!("    PRIMARY KEY ({})", pk.join(", ")));
        }
        format!("CREATE TABLE {} (\n{}\n)", qualified(&self.schema, self.name.trim(), d), lines.join(",\n"))
    }
}

/// Select the name the user is expected to replace.
fn select_placeholder(ui: &Ui, mut out: egui::text_edit::TextEditOutput, sql: &str) {
    use egui::text::{CCursor, CCursorRange};
    let chars = |b: usize| sql[..b].chars().count();
    let names = ["new_database", "new_schema", "new_column", "column_name"];
    let found = names.iter().find_map(|n| sql.find(n).map(|i| (i, i + n.len()))).or_else(|| {
        // "… RENAME TO "old_new"": the last quoted name
        let end = sql.rfind(['"', '`']).filter(|e| *e == sql.len() - 1 && sql.contains("RENAME"))?;
        let start = sql[..end].rfind(['"', '`'])? + 1;
        Some((start, end))
    });
    if let Some((a, b)) = found {
        out.state.cursor.set_char_range(Some(CCursorRange::two(CCursor::new(chars(a)), CCursor::new(chars(b)))));
        out.state.store(ui.ctx(), out.response.response.id);
    }
    out.response.response.request_focus();
}

fn field(ui: &mut Ui, label: &str, add: impl FnOnce(&mut Ui)) {
    ui.label(label);
    add(ui);
    ui.end_row();
}

fn text(ui: &mut Ui, s: &mut String, w: f32) -> egui::Response {
    ui.add(TextEdit::singleline(s).desired_width(w))
}

/// What to do after a dialog was drawn.
enum Next {
    Keep,
    Close,
    Then(Box<dyn FnOnce(&mut App)>),
}

impl App {
    pub(crate) fn show_dialog(&mut self, ui: &mut Ui) {
        let Some(mut dlg) = self.dialog.take() else { return };
        let ctx = self.ctx.clone();
        let mut next = Next::Keep;
        let m = egui::Modal::new(Id::unique("dialog")).frame(egui::Frame::popup(ui.style()).inner_margin(18.0)).show(&ctx, |ui| {
            let h = ctx.content_rect().height() - 90.0;
            egui::ScrollArea::vertical().max_height(h).min_scrolled_height(h).show(ui, |ui| match &mut dlg {
                Dialog::Connection(e) => self.connection(ui, e, &mut next),
                Dialog::Password { conn, secrets, why, then, focus } => self.password(ui, conn, secrets, why, then, focus, &mut next),
                Dialog::HostKey { prompt, then } => host_key(ui, prompt, then, &mut next),
                Dialog::Confirm { title, text, button, then } => {
                    ui.set_width(460.0);
                    ui.heading(title.as_str());
                    ui.add_space(4.0);
                    ui.label(text.as_str());
                    ui.add_space(10.0);
                    ui.horizontal(|ui| {
                        if destructive(ui, true, button).clicked()
                            && let Some(f) = then.take()
                        {
                            next = Next::Then(f);
                        }
                        if ui.button("Cancel").clicked() {
                            next = Next::Close;
                        }
                    });
                }
                Dialog::RunSql { title, sql, danger, running, error, conn, db, close_db, focus } => {
                    ui.set_width(560.0);
                    ui.heading(title.as_str());
                    let run_key = ui.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, Key::Enter));
                    let edit = TextEdit::multiline(sql).font(mono()).desired_rows(3).desired_width(f32::INFINITY).show(ui);
                    if std::mem::take(focus) {
                        select_placeholder(ui, edit, sql);
                    }
                    if let Some(e) = error {
                        ui.colored_label(palette(ui).red, e.as_str());
                    }
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        let go = if *danger { destructive(ui, !*running, "Run") } else { primary(ui, !*running, "Run") };
                        if go.on_hover_text("Ctrl+Enter").clicked() || (run_key && !*running) {
                            *running = true;
                            *error = None;
                            self.run_dialog_sql(conn, db, sql, close_db.as_deref());
                        }
                        if ui.button("Cancel").clicked() {
                            next = Next::Close;
                        }
                        if *running {
                            ui.spinner();
                        }
                    });
                }
                Dialog::NewTable(t) => new_table(ui, t, &mut next),
                Dialog::Export(e) => self.export(ui, e, &mut next),
                Dialog::Dump(e) => self.dump(ui, e, &mut next),
                Dialog::Value { title, text, target } => {
                    ui.set_width(680.0);
                    ui.horizontal(|ui| {
                        ui.heading(title.as_str());
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.button("Copy").clicked() {
                                ctx.copy_text(text.clone());
                            }
                            if text.trim_start().starts_with(['{', '['])
                                && ui.button("Format JSON").clicked()
                                && let Ok(v) = serde_json::from_str::<serde_json::Value>(text)
                            {
                                *text = serde_json::to_string_pretty(&v).unwrap_or_default();
                            }
                        });
                    });
                    egui::ScrollArea::both().max_height(h - 130.0).show(ui, |ui| {
                        let mut view = text.as_str();
                        let e = if target.is_some() { TextEdit::multiline(text) } else { TextEdit::multiline(&mut view) };
                        ui.add(e.font(mono()).desired_rows(14).desired_width(f32::INFINITY));
                    });
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        if let Some(at) = *target {
                            if primary(ui, true, "Apply").clicked() {
                                let v = text.clone();
                                next = Next::Then(Box::new(move |a| a.set_cell(at, Some(v))));
                            }
                            if ui.button("Set NULL").clicked() {
                                next = Next::Then(Box::new(move |a| a.set_cell(at, None)));
                            }
                        }
                        if ui.button("Close").clicked() {
                            next = Next::Close;
                        }
                    });
                }
                Dialog::History { filter } => self.show_history(ui, filter, h, &mut next),
                Dialog::Shortcuts => {
                    ui.set_width(430.0);
                    ui.heading("Shortcuts");
                    ui.add_space(4.0);
                    egui::Grid::new("keys").num_columns(2).spacing([26.0, 7.0]).show(ui, |ui| {
                        for (k, v) in [
                            ("Ctrl+Enter", "Run selection or current statement"),
                            ("Ctrl+Shift+Enter", "Run the whole console"),
                            ("Ctrl+Space", "Suggest names"),
                            ("Ctrl+Alt+L", "Format the selection or the whole console"),
                            ("Ctrl+/", "Comment or uncomment lines"),
                            ("Ctrl+T, Ctrl+W", "New console, close tab"),
                            ("Ctrl+Tab", "Next tab"),
                            ("F5", "Refresh table"),
                            ("Enter, F2 or typing", "Edit a cell"),
                            ("Delete", "Mark rows for deletion"),
                            ("Ctrl+S", "Save row changes"),
                            ("Ctrl+C, Ctrl+V", "Copy and paste cells"),
                            ("Ctrl+Plus, Ctrl+Minus", "Zoom"),
                        ] {
                            ui.label(RichText::new(k).font(mono()));
                            ui.label(v);
                            ui.end_row();
                        }
                    });
                    ui.add_space(8.0);
                    if ui.button("Close").clicked() {
                        next = Next::Close;
                    }
                }
            });
        });
        // Clicking outside must not throw away what was typed.
        let outside = m.backdrop_response.clicked();
        let esc = m.should_close() && !outside;
        let light = outside && matches!(dlg, Dialog::History { .. } | Dialog::Shortcuts | Dialog::Value { target: None, .. });
        match next {
            Next::Keep if !esc && !light => {
                if self.dialog.is_none() {
                    self.dialog = Some(dlg);
                }
            }
            Next::Then(f) => f(self),
            _ => {}
        }
    }

    fn connection(&mut self, ui: &mut Ui, e: &mut Edit, next: &mut Next) {
        let p = palette(ui);
        ui.set_width(520.0);
        ui.heading(if e.new { "New connection" } else { "Edit connection" });
        ui.add_space(4.0);
        let w = 330.0;
        let c = &mut e.c;
        egui::Grid::new("conn").num_columns(2).spacing([14.0, 8.0]).show(ui, |ui| {
            field(ui, "Database", |ui| {
                ui.horizontal(|ui| {
                    for (d, t, port, user) in [(Dialect::Postgres, "PostgreSQL", 5432, "postgres"), (Dialect::MySql, "MySQL / MariaDB", 3306, "root"), (Dialect::Sqlite, "SQLite", 0, "")] {
                        if ui.selectable_label(c.dialect == d, t).clicked() && c.dialect != d {
                            c.dialect = d;
                            e.test = Test::None;
                            if d == Dialect::Sqlite {
                                continue; // keep the rest for when the user changes their mind
                            }
                            e.port = port.to_string();
                            if ["postgres", "root", ""].contains(&c.user.as_str()) {
                                c.user = user.into();
                            }
                        }
                    }
                });
            });
            field(ui, "Name", |ui| drop(ui.add(TextEdit::singleline(&mut c.name).hint_text("Optional").desired_width(w))));
            if c.dialect == Dialect::Sqlite {
                field(ui, "File", |ui| {
                    ui.scope(|ui| {
                        ui.set_max_width(w + 8.0);
                        self.path_field(ui, &mut c.file, true, Pick::Open, SQLITE_FILES);
                    });
                });
                // A mistyped path must not end in an empty database, so a new one is asked for.
                let path = full_path(&c.file);
                let missing = path.is_absolute() && !path.exists();
                if missing && path.parent().is_some_and(Path::is_dir) && !c.file.ends_with('/') {
                    field(ui, "", |ui| {
                        ui.vertical(|ui| {
                            ui.colored_label(p.amber, "There is no such file");
                            ui.checkbox(&mut e.create, "Create it as a new, empty database");
                        });
                    });
                } else {
                    e.create = false;
                    if missing {
                        field(ui, "", |ui| drop(ui.colored_label(p.amber, "There is no such folder")));
                    }
                }
            field(ui, "", |ui| drop(ui.checkbox(&mut c.read_only, "Read-only: refuse changes")));
                return;
            }
            field(ui, "Host", |ui| {
                ui.horizontal(|ui| {
                    text(ui, &mut c.host, w - 90.0).on_hover_text("With SSH, this is the address as seen from the SSH server. A path such as /var/run/postgresql uses a local socket.");
                    ui.label("Port");
                    text(ui, &mut e.port, 46.0);
                });
            });
            field(ui, "User", |ui| drop(text(ui, &mut c.user, w)));
            field(ui, "Password", |ui| drop(ui.add(TextEdit::singleline(&mut e.s.db_password).password(true).desired_width(w))));
            field(ui, "", |ui| drop(ui.checkbox(&mut c.save_password, "Remember passwords in the system keyring")));
            field(ui, "Default database", |ui| {
                let hint = if c.dialect == Dialect::Postgres { "postgres" } else { "Optional" };
                ui.add(TextEdit::singleline(&mut c.database).hint_text(hint).desired_width(w));
            });
            field(ui, "Encryption", |ui| {
                let name = |m| match m {
                    TlsMode::Disable => "Off",
                    TlsMode::Prefer => "TLS when available",
                    TlsMode::Require => "TLS required",
                    TlsMode::Verify => "TLS required, verify certificate",
                };
                egui::ComboBox::from_id_salt("tls").width(w - 8.0).selected_text(name(c.tls)).show_ui(ui, |ui| {
                    for m in [TlsMode::Disable, TlsMode::Prefer, TlsMode::Require, TlsMode::Verify] {
                        ui.selectable_value(&mut c.tls, m, name(m));
                    }
                });
            });
            if c.tls == TlsMode::Verify {
                field(ui, "CA certificate", |ui| drop(ui.add(TextEdit::singleline(&mut c.ca_path).hint_text("System certificates").desired_width(w))));
            }
            field(ui, "", |ui| drop(ui.checkbox(&mut c.read_only, "Read-only: refuse changes")));
            field(ui, "", |ui| drop(ui.checkbox(&mut c.ssh.enabled, "Connect through an SSH tunnel")));
            if c.ssh.enabled {
                field(ui, "SSH host", |ui| {
                    ui.horizontal(|ui| {
                        text(ui, &mut c.ssh.host, w - 90.0);
                        ui.label("Port");
                        text(ui, &mut e.ssh_port, 46.0);
                    });
                });
                field(ui, "SSH user", |ui| drop(text(ui, &mut c.ssh.user, w)));
                field(ui, "SSH login", |ui| {
                    ui.horizontal(|ui| {
                        ui.selectable_value(&mut c.ssh.auth, SshAuth::Key, "Private key");
                        ui.selectable_value(&mut c.ssh.auth, SshAuth::Password, "Password");
                        ui.selectable_value(&mut c.ssh.auth, SshAuth::Agent, "SSH agent");
                    });
                });
                if c.ssh.auth == SshAuth::Key {
                    field(ui, "Key file", |ui| drop(text(ui, &mut c.ssh.key_path, w)));
                }
                if c.ssh.auth != SshAuth::Agent {
                    let l = if c.ssh.auth == SshAuth::Key { "Key passphrase" } else { "SSH password" };
                    field(ui, l, |ui| {
                        let hint = if c.ssh.auth == SshAuth::Key { "Only if the key has one" } else { "" };
                        ui.add(TextEdit::singleline(&mut e.s.ssh_secret).password(true).hint_text(hint).desired_width(w));
                    });
                }
            }
        });
        ui.add_space(6.0);
        match &e.test {
            Test::Ok(v) => {
                let (v, warning) = v.split_once('\n').unwrap_or((v, ""));
                ui.colored_label(p.green, format!("Connected. {}", v.split(" on ").next().unwrap_or(v)));
                if !warning.is_empty() {
                    ui.colored_label(p.amber, warning);
                }
            }
            Test::Err(m) => drop(ui.colored_label(p.red, m.as_str())),
            _ => {}
        }
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            let ports = e.port.trim().parse::<u16>().ok().zip(e.ssh_port.trim().parse::<u16>().ok());
            let lite = e.c.dialect == Dialect::Sqlite;
            let ready = if lite { full_path(&e.c.file).is_absolute() } else { ports.is_some() && !e.c.host.trim().is_empty() && !e.c.user.trim().is_empty() };
            let complete = |e: &Edit| {
                let mut c = e.c.clone();
                if lite {
                    // Nothing of a server may be left behind, least of all its tunnel.
                    let d = ConnConfig { id: c.id, name: c.name, dialect: c.dialect, read_only: c.read_only, ..Default::default() };
                    return ConnConfig { file: full_path(&c.file).display().to_string(), user: String::new(), host: String::new(), ..d };
                }
                c.file.clear();
                (c.port, c.ssh.port) = ports.unwrap_or_default();
                c
            };
            if primary(ui, ready, "Save and connect").clicked() {
                let (c, s) = (complete(e), if lite { Secrets::default() } else { e.s.clone() });
                let made = if e.create { std::fs::File::create_new(&c.file).map(drop) } else { Ok(()) };
                match made {
                    Ok(()) => *next = Next::Then(Box::new(move |a| a.save_conn(c, s))),
                    Err(x) => e.test = Test::Err(format!("Cannot create {}: {x}", c.file)),
                }
            }
            if ui.add_enabled(ready && !e.create && !matches!(e.test, Test::Running), egui::Button::new("Test")).clicked() {
                e.run += 1;
                e.test = Test::Running;
                self.start_test(complete(e), e.s.clone(), e.run);
            }
            if ui.button("Cancel").clicked() {
                *next = Next::Close;
            }
            if matches!(e.test, Test::Running) {
                ui.spinner();
            }
            if ports.is_none() && !lite {
                ui.colored_label(p.red, "Ports must be numbers");
            }
        });
    }

    fn start_test(&self, c: ConnConfig, s: Secrets, run: u64) {
        self.spawn(async move {
            let r = test_connection(c.clone(), s.clone()).await;
            Box::new(move |a: &mut App| {
                // The answer may arrive after the dialog was closed or tested again.
                let Some(Dialog::Connection(e)) = &mut a.dialog else { return };
                if e.run != run || e.c.id != c.id {
                    return;
                }
                match r {
                    Ok(v) => e.test = Test::Ok(v),
                    Err(Error::UnknownHostKey(prompt)) => {
                        e.test = Test::None;
                        let back = a.dialog.take();
                        a.dialog = Some(Dialog::HostKey {
                            prompt,
                            then: Some(Box::new(move |a| {
                                a.dialog = back;
                                if let Some(Dialog::Connection(e)) = &mut a.dialog {
                                    e.test = Test::Running;
                                }
                                a.start_test(c, s, run);
                            })),
                        });
                    }
                    Err(x) => e.test = Test::Err(x.to_string()),
                }
            }) as Later
        });
    }

    #[allow(clippy::too_many_arguments)]
    fn password(&mut self, ui: &mut Ui, id: &str, s: &mut Secrets, why: &Option<String>, then: &mut Option<Later>, focus: &mut bool, next: &mut Next) {
        let Some(c) = self.conn(id) else {
            *next = Next::Close;
            return;
        };
        ui.set_width(420.0);
        ui.heading(format!("Log in to {}", c.title()));
        if let Some(w) = why {
            ui.colored_label(palette(ui).red, w);
        }
        ui.add_space(4.0);
        egui::Grid::new("pw").num_columns(2).spacing([14.0, 8.0]).show(ui, |ui| {
            field(ui, &format!("Password for {}", c.user), |ui| {
                let r = ui.add(TextEdit::singleline(&mut s.db_password).password(true).desired_width(220.0));
                if std::mem::take(focus) {
                    r.request_focus();
                }
            });
            if c.ssh.enabled && c.ssh.auth != SshAuth::Agent {
                let l = if c.ssh.auth == SshAuth::Key { "Key passphrase" } else { "SSH password" };
                field(ui, l, |ui| drop(ui.add(TextEdit::singleline(&mut s.ssh_secret).password(true).desired_width(220.0))));
            }
        });
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            let enter = ui.input(|i| i.key_pressed(Key::Enter));
            if (primary(ui, true, "Connect").clicked() || enter)
                && let Some(f) = then.take()
            {
                let (c, s) = (c.clone(), s.clone());
                *next = Next::Then(Box::new(move |a| {
                    // Sessions hold the old password.
                    a.meta.retain(|k, _| k.0 != c.id);
                    a.set_secrets(&c, s);
                    f(a);
                }));
            }
            if ui.button("Cancel").clicked() {
                let id = id.to_string();
                *next = Next::Then(Box::new(move |a| {
                    if matches!(a.databases.get(&id), Some(super::Load::Loading)) {
                        a.databases.remove(&id);
                    }
                }));
            }
        });
    }

    fn run_dialog_sql(&mut self, conn: &str, db: &str, sql: &str, close_db: Option<&str>) {
        if let Some(d) = close_db {
            // A database cannot be dropped while we are connected to it.
            self.meta.retain(|k, _| !(k.0 == conn && k.1 == d));
            for t in &mut self.tabs {
                t.drop_session(conn, Some(d));
            }
        }
        let Some(s) = self.meta_session(conn, db) else { return };
        let (conn, db, sql, gone) = (conn.to_string(), db.to_string(), sql.to_string(), close_db.map(String::from));
        self.spawn(async move {
            // MySQL shares one browsing session, so unqualified names need the right default.
            let mut err = None;
            if s.dialect() == Dialect::MySql && !db.is_empty() {
                err = s.run(&format!("USE {}", quote_ident(&db, Dialect::MySql)), 1).await.into_iter().find_map(|o| o.result.err());
            }
            if err.is_none() {
                err = s.run(&sql, 100).await.into_iter().find_map(|o| o.result.err());
            }
            Box::new(move |a: &mut App| match err {
                None => {
                    if matches!(a.dialog, Some(Dialog::RunSql { .. } | Dialog::NewTable(_))) {
                        a.dialog = None;
                    }
                    a.toast("Done");
                    if let Some(g) = gone {
                        a.schemas.remove(&(conn.clone(), g.clone()));
                        a.tables.retain(|k, _| !(k.0 == conn && k.1 == g));
                    }
                    a.load_databases(&conn);
                    if !db.is_empty() {
                        a.tree.open(&format!("{conn}/{db}"));
                        a.refresh_db(&conn, &db);
                    }
                }
                Some(e) => match &mut a.dialog {
                    Some(Dialog::RunSql { running, error, .. }) => {
                        *running = false;
                        *error = Some(e.to_string());
                    }
                    _ => a.toast_err(e.to_string()),
                },
            }) as Later
        });
    }

    /// A path that can be typed or picked with the desktop's file window.
    fn path_field(&self, ui: &mut Ui, path: &mut String, enabled: bool, pick: Pick, ext: &[&str]) {
        ui.add_enabled_ui(enabled, |ui| {
            ui.horizontal(|ui| {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.button("Browse…").clicked() {
                        self.browse(&full_path(path), pick, ext);
                    }
                    ui.add(TextEdit::singleline(path).desired_width(f32::INFINITY));
                });
            });
        });
    }

    pub(crate) fn browse(&self, now: &Path, pick: Pick, ext: &[&str]) {
        let save = pick == Pick::Save;
        let (title, what, usual) = match pick {
            Pick::Save => ("Export to", "", crate::config::downloads as fn() -> _),
            Pick::Import => ("Import from", "Database dumps", crate::config::downloads as _),
            Pick::Open => ("Open a SQLite database", "SQLite databases", crate::config::home as _),
        };
        let mut d = rfd::AsyncFileDialog::new().set_title(title);
        if let Some(dir) = now.parent().filter(|d| d.is_dir()).map(Path::to_path_buf).or_else(usual) {
            d = d.set_directory(dir);
        }
        if save {
            d = d.set_file_name(now.file_name().unwrap_or_default().to_string_lossy());
        } else {
            d = d.add_filter(what, ext).add_filter("All files", &["*"]);
        }
        self.spawn(async move {
            let picked = if save { d.save_file().await } else { d.pick_file().await };
            Box::new(move |a: &mut App| {
                let Some(f) = picked else { return };
                let path = f.path().display().to_string();
                match &mut a.dialog {
                    Some(Dialog::Connection(e)) if pick == Pick::Open => {
                        e.c.file = path;
                        e.test = Test::None;
                    }
                    Some(Dialog::Export(e)) if !e.running => e.path = path,
                    Some(Dialog::Dump(e)) if e.running.is_none() => {
                        // The name decides: x.dump means that format.
                        for k in [dump::Kind::Sql, dump::Kind::Dump] {
                            if f.path().extension().is_some_and(|x| x.eq_ignore_ascii_case(k.ext())) {
                                e.options.kind = k;
                            }
                        }
                        e.path = path;
                        e.error = None;
                    }
                    _ => {}
                }
            }) as Later
        });
    }

    fn dump(&mut self, ui: &mut Ui, e: &mut Dump, next: &mut Next) {
        let p = palette(ui);
        let (pg, lite) = (e.dialect == Dialect::Postgres, e.dialect == Dialect::Sqlite);
        let idle = e.running.is_none();
        ui.set_width(560.0);
        ui.heading(format!("{} {}", if e.import { "Import into" } else { "Export" }, e.name));
        ui.add_space(4.0);
        if !e.import {
            ui.add_enabled_ui(idle, |ui| {
                egui::Grid::new("dump").num_columns(2).spacing([14.0, 8.0]).show(ui, |ui| {
                    if !lite {
                        field(ui, "Format", |ui| {
                            ui.horizontal(|ui| {
                                for (k, t) in [(dump::Kind::Sql, "SQL script (.sql)"), (dump::Kind::Dump, "Dump (.dump)")] {
                                    if ui.selectable_label(e.options.kind == k, t).clicked() && e.options.kind != k {
                                        with_ext(&mut e.path, e.options.kind.ext(), k.ext());
                                        e.options.kind = k;
                                    }
                                }
                            });
                        });
                    }
                    field(ui, "Include", |ui| {
                        ui.horizontal(|ui| {
                            for (k, t) in [(dump::Parts::All, "Everything"), (dump::Parts::Structure, "Structure only"), (dump::Parts::Data, "Data only")] {
                                ui.selectable_value(&mut e.options.parts, k, t);
                            }
                        });
                    });
                    if pg {
                        field(ui, "", |ui| {
                            ui.checkbox(&mut e.options.owners, "Owners and permissions")
                                .on_hover_text("Needs the same users on the server you import into");
                        });
                    }
                });
            });
            let note = match (e.options.kind, pg) {
                _ if lite => "A SQL script, which the sqlite3 program can read too.",
                (dump::Kind::Sql, _) => "Readable SQL. Works with every tool.",
                (dump::Kind::Dump, true) => "Compressed PostgreSQL archive, for pg_restore or Import here.",
                (dump::Kind::Dump, false) => "MySQL dumps are SQL text, so this holds the same as .sql.",
            };
            ui.label(RichText::new(note).color(p.dim));
        }
        ui.add_space(4.0);
        ui.label(if e.import && lite { "File (.sql)" } else if e.import { "File (.sql or .dump)" } else { "Save as" });
        let ext: &[&str] = if lite { &["sql"] } else if e.import { &["sql", "dump", "backup", "tar"] } else { &["sql", "dump"] };
        self.path_field(ui, &mut e.path, idle, if e.import { Pick::Import } else { Pick::Save }, ext);
        let path = full_path(&e.path);
        let exists = path.is_file();
        if idle && e.import {
            let note = if lite {
                "Tables that already exist are not replaced. If the import fails, nothing is changed."
            } else if pg {
                "Best into an empty database. If the import fails it is undone, unless the file has its own COMMIT."
            } else {
                "Tables with the same names are usually replaced. If it fails, what ran before the error stays."
            };
            ui.colored_label(p.amber, note);
            ui.label(RichText::new("Only import files you trust: they can run any SQL.").color(p.dim));
        } else if idle && exists {
            ui.colored_label(p.amber, "This file exists and will be replaced");
        }
        if let Some(m) = &e.error {
            ui.colored_label(p.red, m);
        }
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            let Some(job) = &e.running else {
                let ok = path.is_absolute() && if e.import { exists } else { path.file_name().is_some() && !path.is_dir() };
                let label = if e.import { "Import" } else if exists { "Replace file" } else { "Export" };
                if primary(ui, ok, label).clicked() {
                    self.start_dump(e, path);
                }
                if ui.button("Cancel").clicked() {
                    *next = Next::Close;
                }
                return;
            };
            if ui.button("Stop").clicked() {
                job.stop();
            }
            if ui.button("Continue in background").clicked() {
                *next = Next::Close;
            }
            ui.spinner();
            let (done, total) = (job.done.load(Relaxed), job.total.load(Relaxed));
            ui.label(match (e.import, total) {
                (true, 1..) if done >= total => "Finishing…".to_string(),
                (true, 1..) => format!("{} of {}", bytes(done), bytes(total)),
                _ => bytes(done),
            });
            ui.ctx().request_repaint_after(Duration::from_millis(200));
        });
    }

    fn start_dump(&mut self, e: &mut Dump, path: PathBuf) {
        let Some(s) = self.session(&e.conn, &e.db, false) else { return };
        let job = Arc::new(dump::Progress::default());
        e.running = Some(job.clone());
        e.error = None;
        let (import, options, conn, db, name) = (e.import, e.options, e.conn.clone(), e.db.clone(), e.name.clone());
        self.jobs.push((format!("{} {name}", if import { "Import into" } else { "Export of" }), job.clone()));
        self.spawn(async move {
            let r = if import { s.restore(&path, &job).await.map(|()| 0) } else { s.dump(&path, options, &job).await };
            Box::new(move |a: &mut App| {
                a.jobs.retain(|(_, j)| !Arc::ptr_eq(j, &job));
                if import {
                    // Even a failed import may have changed something in MySQL.
                    a.refresh_db(&conn, &db);
                }
                let mine = matches!(&a.dialog, Some(Dialog::Dump(e)) if e.running.as_ref().is_some_and(|j| Arc::ptr_eq(j, &job)));
                match (r, &mut a.dialog) {
                    (Ok(n), _) => {
                        if mine {
                            a.dialog = None;
                        }
                        a.toast(if import { format!("Imported {} into {name}", path.display()) } else { format!("Exported {name} to {} ({})", path.display(), bytes(n)) });
                    }
                    (Err(x), Some(Dialog::Dump(e))) if mine => {
                        e.running = None;
                        e.error = Some(if matches!(x, Error::Cancelled) { "Stopped".into() } else { x.to_string() });
                    }
                    (Err(x), _) => a.toast_err(format!("{} {name}: {x}", if import { "Import into" } else { "Export of" })),
                }
            }) as Later
        });
    }

    fn export(&mut self, ui: &mut Ui, e: &mut Export, next: &mut Next) {
        ui.set_width(520.0);
        ui.heading("Export all rows");
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            for (f, t) in [(Format::Csv, "CSV"), (Format::Json, "JSON"), (Format::Sql, "SQL inserts")] {
                if ui.selectable_label(e.format == f, t).clicked() && e.format != f {
                    with_ext(&mut e.path, e.format.ext(), f.ext());
                    e.format = f;
                }
            }
        });
        self.path_field(ui, &mut e.path, !e.running, Pick::Save, &[e.format.ext()]);
        let path = full_path(&e.path);
        let exists = path.exists();
        if exists && !e.running {
            ui.colored_label(palette(ui).amber, "This file exists and will be replaced");
        }
        if let Some(m) = &e.error {
            ui.colored_label(palette(ui).red, m);
        }
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            let ok = !e.running && path.is_absolute() && !path.is_dir();
            if primary(ui, ok, if exists { "Replace file" } else { "Export" }).clicked()
                && let Some(s) = self.session(&e.conn, &e.db, false)
            {
                e.running = true;
                e.error = None;
                let (q, f, t) = (e.sql.clone(), e.format, e.table.clone());
                self.spawn(async move {
                    let r = export::to_file(&s, &q, &path, f, t).await;
                    Box::new(move |a: &mut App| match r {
                        Ok(n) => {
                            if matches!(a.dialog, Some(Dialog::Export(_))) {
                                a.dialog = None;
                            }
                            a.toast(format!("Exported {n} rows to {}", path.display()));
                        }
                        Err(x) => match &mut a.dialog {
                            Some(Dialog::Export(e)) => {
                                e.running = false;
                                e.error = Some(x.to_string());
                            }
                            _ => a.toast_err(x.to_string()),
                        },
                    }) as Later
                });
            }
            if ui.button(if e.running { "Continue in background" } else { "Cancel" }).clicked() {
                *next = Next::Close;
            }
            if e.running {
                ui.spinner();
            }
        });
    }

    fn show_history(&mut self, ui: &mut Ui, filter: &mut String, h: f32, next: &mut Next) {
        let p = palette(ui);
        ui.set_width(720.0);
        ui.heading("History");
        ui.add(TextEdit::singleline(filter).hint_text("Search").desired_width(f32::INFINITY));
        let f = filter.to_lowercase();
        let items: Vec<_> = self.history.iter().filter(|i| f.is_empty() || i.sql.to_lowercase().contains(&f)).collect();
        if items.is_empty() {
            ui.colored_label(p.dim, "Queries you run appear here.");
        }
        let mut open = None;
        egui::ScrollArea::vertical().max_height(h - 130.0).auto_shrink([false, true]).show_rows(ui, 24.0, items.len(), |ui, r| {
            for i in &items[r] {
                let line: String = i.sql.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(95).collect();
                let conn = self.conns.iter().find(|c| c.id == i.conn).map(|c| c.title()).unwrap_or_default();
                let t = RichText::new(line).font(mono()).color(if i.ok { p.text } else { p.red });
                let r = ui.add_sized([ui.available_width(), 22.0], egui::Button::new(t).truncate().frame(false).right_text(RichText::new(&conn).small().color(p.dim)));
                if r.on_hover_text(format!("{}\n\n{conn} / {}  {} ms", i.sql.chars().take(2000).collect::<String>(), i.database, i.ms)).clicked() {
                    open = Some((i.conn.clone(), i.database.clone(), i.sql.clone()));
                }
            }
        });
        ui.add_space(6.0);
        if ui.button("Close").clicked() {
            *next = Next::Close;
        }
        if let Some((c, d, s)) = open {
            *next = Next::Then(Box::new(move |a| {
                if a.conn(&c).is_some() {
                    a.open_console(&c, &d, None, s);
                } else {
                    a.toast_err("That connection no longer exists");
                }
            }));
        }
    }
}

fn host_key(ui: &mut Ui, p: &HostKeyPrompt, then: &mut Option<Later>, next: &mut Next) {
    ui.set_width(520.0);
    ui.heading("First connection to this SSH server");
    ui.add_space(4.0);
    ui.label(format!("{}:{} is not in your known_hosts file. Check that its key matches before you trust it.", p.host, p.port));
    if p.other_type_known {
        ui.colored_label(palette(ui).amber, "A different type of key is already known for this server. Continue only if you expected a new one.");
    }
    ui.add_space(4.0);
    ui.label(RichText::new(format!("{}\n{}", p.algorithm, p.fingerprint)).font(mono()));
    ui.add_space(10.0);
    ui.horizontal(|ui| {
        if primary(ui, true, "Trust and connect").clicked()
            && let Some(f) = then.take()
        {
            let p = p.clone();
            *next = Next::Then(Box::new(move |a| match trust_host(&p) {
                Ok(()) => f(a),
                Err(e) => a.toast_err(format!("Could not update known_hosts: {e}")),
            }));
        }
        if ui.button("Cancel").clicked() {
            *next = Next::Close;
        }
    });
}

fn new_table(ui: &mut Ui, t: &mut NewTable, next: &mut Next) {
    ui.set_width(700.0);
    ui.heading(format!("New table in {}", t.schema));
    ui.horizontal(|ui| {
        ui.label("Name");
        let mut out = TextEdit::singleline(&mut t.name).desired_width(260.0).show(ui);
        if std::mem::take(&mut t.focus) {
            use egui::text::{CCursor, CCursorRange};
            out.state.cursor.set_char_range(Some(CCursorRange::two(CCursor::new(0), CCursor::new(t.name.chars().count()))));
            out.state.store(ui.ctx(), out.response.response.id);
            out.response.response.request_focus();
        }
    });
    ui.add_space(4.0);
    let mut remove = None;
    egui::Grid::new("cols").num_columns(6).spacing([8.0, 6.0]).show(ui, |ui| {
        for h in ["Column", "Type", "Not null", "Primary key", "Default", ""] {
            ui.label(RichText::new(h).color(palette(ui).dim));
        }
        ui.end_row();
        for (i, c) in t.columns.iter_mut().enumerate() {
            ui.add_sized([140.0, 24.0], TextEdit::singleline(&mut c.name));
            ui.horizontal(|ui| {
                text(ui, &mut c.ty, 170.0);
                let types: &[&str] = match t.dialect {
                    Dialect::Postgres => &["integer", "bigint", "bigint GENERATED ALWAYS AS IDENTITY", "text", "varchar(255)", "boolean", "numeric(12,2)", "double precision", "date", "timestamptz", "uuid", "jsonb", "bytea"],
                    Dialect::MySql => &["int", "bigint", "bigint AUTO_INCREMENT", "varchar(255)", "text", "boolean", "decimal(12,2)", "double", "date", "datetime", "timestamp", "json", "blob"],
                    Dialect::Sqlite => &["INTEGER", "TEXT", "REAL", "NUMERIC", "BLOB"],
                };
                ui.menu_button("Types", |ui| {
                    for x in types {
                        if ui.button(*x).clicked() {
                            c.ty = x.to_string();
                            ui.close();
                        }
                    }
                });
            });
            ui.checkbox(&mut c.not_null, "");
            ui.checkbox(&mut c.pk, "");
            ui.add_sized([90.0, 24.0], TextEdit::singleline(&mut c.default));
            if ui.button("Remove").clicked() {
                remove = Some(i);
            }
            ui.end_row();
        }
    });
    if let Some(i) = remove {
        t.columns.remove(i);
    }
    if ui.button("Add column").clicked() {
        t.columns.push(NewColumn { name: String::new(), ty: "text".into(), not_null: false, pk: false, default: String::new() });
    }
    ui.add_space(6.0);
    let sql = t.sql();
    ui.label(RichText::new(&sql).font(mono()).color(palette(ui).dim));
    ui.add_space(8.0);
    ui.horizontal(|ui| {
        let ok = !t.name.trim().is_empty() && t.columns.iter().any(|c| !c.name.trim().is_empty());
        if primary(ui, ok, "Create table").clicked() {
            // Hand over to the SQL dialog, which shows errors and lets the statement be fixed.
            let (conn, db, title) = (t.conn.clone(), t.db.clone(), format!("Create table {}", t.name));
            *next = Next::Then(Box::new(move |a| {
                a.run_dialog_sql(&conn, &db, &sql, None);
                a.dialog = Some(Dialog::RunSql { title, conn, db, sql, danger: false, close_db: None, running: true, error: None, focus: false });
            }));
        }
        if ui.button("Cancel").clicked() {
            *next = Next::Close;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The statement must do in SQLite what the form promises: number new rows by itself.
    #[test]
    fn create_table_sqlite() {
        let db = rusqlite::Connection::open_in_memory().unwrap();
        db.execute_batch(&NewTable::new("c".into(), "main".into(), "main".into(), Dialect::Sqlite).sql()).unwrap();
        db.execute_batch("insert into new_table(name) values ('a'), ('b')").unwrap();
        assert_eq!(db.query_row("select max(id) from new_table", [], |r| r.get::<_, i64>(0)).unwrap(), 2);
    }

    #[test]
    fn create_table_sql() {
        let t = NewTable::new("c".into(), "d".into(), "public".into(), Dialect::Postgres);
        assert_eq!(
            t.sql(),
            "CREATE TABLE \"public\".\"new_table\" (\n    \"id\" bigint GENERATED ALWAYS AS IDENTITY NOT NULL,\n    \"name\" varchar(255),\n    PRIMARY KEY (\"id\")\n)"
        );
    }
}
