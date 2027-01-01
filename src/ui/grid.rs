//! A result grid that only lays out the cells on screen, so its cost does not depend on the
//! number of rows or columns.

use super::theme::{mono, palette};
use crate::db::{Column, ResultSet, Stored, meta::Change};
use eframe::egui::{self, Align2, Event, EventFilter, Id, Key, Modifiers, Rect, Sense, Stroke, StrokeKind, Ui, UiBuilder, pos2, vec2};
use std::collections::{BTreeMap, BTreeSet};

const ROW_H: f32 = 23.0;
const HEAD_H: f32 = 27.0;
const PAD: f32 = 7.0;
/// Longest piece of a value drawn in a cell.
const PREVIEW: usize = 300;

/// Changes not yet sent to the server.
#[derive(Default, Clone)]
pub struct Edits {
    pub updates: BTreeMap<(usize, usize), Option<String>>,
    pub deleted: BTreeSet<usize>,
    /// New rows. Outer `None`: leave the column to its default.
    pub inserted: Vec<Vec<Option<Option<String>>>>,
}

pub enum Cell<'a> {
    Text(&'a str),
    Null,
    Default,
}

impl Edits {
    pub fn is_empty(&self) -> bool {
        self.updates.is_empty() && self.deleted.is_empty() && self.inserted.is_empty()
    }
    pub fn len(&self) -> usize {
        self.updates.keys().map(|k| k.0).collect::<BTreeSet<_>>().len() + self.deleted.len() + self.inserted.len()
    }
    pub fn rows(&self, rs: &ResultSet) -> usize {
        rs.rows() + self.inserted.len()
    }
    pub fn cell<'a>(&'a self, rs: &'a ResultSet, r: usize, c: usize) -> Cell<'a> {
        let v = if r >= rs.rows() {
            match &self.inserted[r - rs.rows()][c] {
                None => return Cell::Default,
                Some(v) => v.as_deref(),
            }
        } else if let Some(v) = self.updates.get(&(r, c)) {
            v.as_deref()
        } else {
            rs.get(r, c)
        };
        v.map_or(Cell::Null, Cell::Text)
    }
    pub fn set(&mut self, rs: &ResultSet, r: usize, c: usize, v: Option<String>) {
        if r >= rs.rows() {
            self.inserted[r - rs.rows()][c] = Some(v);
        } else if rs.get(r, c) == v.as_deref() {
            self.updates.remove(&(r, c));
        } else {
            self.updates.insert((r, c), v);
        }
    }
    pub fn delete(&mut self, rs: &ResultSet, rows: impl DoubleEndedIterator<Item = usize>) {
        for r in rows.rev() {
            if r >= rs.rows() {
                self.inserted.remove(r - rs.rows());
            } else if !self.deleted.remove(&r) {
                self.deleted.insert(r);
                self.updates.retain(|k, _| k.0 != r);
            }
        }
    }
    /// Deletes first so freed keys can be reused, then updates, then inserts.
    /// `cols` are the result's columns under their names in the table.
    pub fn changes(&self, cols: &[Column]) -> Vec<Change> {
        let name = |c: usize| cols[c].name.clone();
        let mut out: Vec<Change> = self.deleted.iter().map(|&row| Change::Delete { row }).collect();
        let mut by_row: BTreeMap<usize, Vec<(String, Option<String>)>> = BTreeMap::new();
        for ((r, c), v) in &self.updates {
            by_row.entry(*r).or_default().push((name(*c), v.clone()));
        }
        out.extend(by_row.into_iter().map(|(row, set)| Change::Update { row, set }));
        for row in &self.inserted {
            out.push(Change::Insert(row.iter().enumerate().filter_map(|(c, v)| v.clone().map(|v| (name(c), v))).collect()));
        }
        out
    }
}

struct Editing {
    row: usize,
    col: usize,
    text: String,
    fresh: bool,
}

#[derive(Default)]
pub struct GridState {
    widths: Vec<f32>,
    /// The user chose the widths, so keep them.
    resized: bool,
    /// Take the keyboard on the next frame.
    grab: bool,
    /// Anchor and moving end of the selection, (row, column).
    pub sel: Option<((usize, usize), (usize, usize))>,
    editing: Option<Editing>,
    reveal: bool,
    page: usize,
}

#[derive(Default)]
pub struct Output {
    pub sort: Option<usize>,
    pub commits: Vec<(usize, usize, Option<String>)>,
    /// Open the large value viewer for this cell.
    pub open: Option<(usize, usize)>,
    pub delete_rows: bool,
}

impl GridState {
    pub fn select(&mut self, r: usize, c: usize) {
        self.grab = true;
        self.sel = Some(((r, c), (r, c)));
        self.reveal = true;
    }
    /// New rows arrived: fit the columns again.
    pub fn refit(&mut self) {
        if !self.resized {
            self.widths.clear();
        }
    }
    pub fn is_editing(&self) -> bool {
        self.editing.is_some()
    }
    /// Selected rows and columns, inclusive.
    pub fn range(&self) -> Option<((usize, usize), (usize, usize))> {
        self.sel.map(|(a, b)| ((a.0.min(b.0), a.0.max(b.0)), (a.1.min(b.1), a.1.max(b.1))))
    }
    /// Take back an edit in progress, as if Enter had been pressed.
    pub fn finish_edit(&mut self) -> Option<(usize, usize, Option<String>)> {
        self.editing.take().map(|e| (e.row, e.col, Some(e.text)))
    }
}

pub fn selection_tsv(rs: &ResultSet, ed: &Edits, st: &GridState) -> Option<String> {
    let ((r0, r1), (c0, c1)) = st.range()?;
    let single = r0 == r1 && c0 == c1;
    let mut s = String::new();
    for r in r0..=r1.min(ed.rows(rs).checked_sub(1)?) {
        for c in c0..=c1 {
            if c > c0 {
                s.push('\t');
            }
            if let Cell::Text(t) = ed.cell(rs, r, c) {
                if !single && t.contains(['\t', '\n', '"']) {
                    s.push('"');
                    s.push_str(&t.replace('"', "\"\""));
                    s.push('"');
                } else {
                    s.push_str(t);
                }
            }
        }
        if r < r1 {
            s.push('\n');
        }
    }
    Some(s)
}

fn preview(t: &str) -> String {
    let cut = t.char_indices().nth(PREVIEW).map_or(t.len(), |(i, _)| i);
    let mut s: String = t[..cut].chars().map(|c| if c == '\n' { '⏎' } else if c.is_control() { ' ' } else { c }).collect();
    if cut < t.len() {
        s.push('…');
    }
    s
}

pub struct Grid<'a> {
    pub rs: &'a ResultSet,
    pub edits: &'a Edits,
    pub editable: bool,
    /// Columns that stay read-only in an editable grid. May be shorter than the columns.
    pub locked: &'a [bool],
    /// Number of the first row, for the row header.
    pub first_row: usize,
    /// Column and direction (descending) to mark as sorted.
    pub sort: Option<(&'a str, bool)>,
    pub sortable: bool,
}

impl Grid<'_> {
    pub fn show(&self, ui: &mut Ui, id: Id, st: &mut GridState) -> (egui::Response, Output) {
        let (rs, ed) = (self.rs, self.edits);
        let p = palette(ui);
        let mut out = Output::default();
        let rows = ed.rows(rs);
        let ncol = rs.columns.len();
        let font = mono();
        let char_w = ui.painter().layout_no_wrap("0".into(), font.clone(), p.text).size().x;

        if st.widths.len() != ncol {
            st.widths = (0..ncol)
                .map(|c| {
                    let head = rs.columns[c].name.chars().count() + 3;
                    let body = (0..rows).step_by(rows / 100 + 1).chain(rows.checked_sub(1)).map(|r| match ed.cell(rs, r, c) {
                        Cell::Text(t) => t.chars().take(60).count(),
                        _ => 7,
                    });
                    (body.max().unwrap_or(0).max(head).clamp(7, 45) as f32) * char_w + PAD * 2.0
                })
                .collect();
        }

        let full = ui.available_rect_before_wrap();
        let gutter = ((self.first_row + rows).max(1).to_string().len() as f32).max(2.0) * char_w + 14.0;
        let body = Rect::from_min_max(full.min + vec2(gutter, HEAD_H), full.max);
        ui.painter().rect_filled(full, 0.0, p.bg);
        let mut xs = Vec::with_capacity(ncol + 1);
        let mut x = 0.0;
        xs.push(0.0);
        for w in &st.widths {
            x += w;
            xs.push(x);
        }
        let total = vec2(x + 40.0, rows as f32 * ROW_H + 12.0);
        let col_at = |x: f32| xs.partition_point(|&v| v <= x).clamp(1, ncol.max(1)) - 1;

        let mut child = ui.new_child(UiBuilder::new().max_rect(body).id_salt(id));
        child.set_clip_rect(body.intersect(ui.clip_rect()));
        let scroll = egui::ScrollArea::both().id_salt(id.with("scroll")).auto_shrink([false, false]);
        let shown = scroll.show_viewport(&mut child, |ui, vp| {
            ui.set_min_size(total);
            let origin = ui.min_rect().min;
            let view = Rect::from_min_size(origin + vp.min.to_vec2(), vp.size());
            let resp = ui.interact(view, id, Sense::click_and_drag());
            if std::mem::take(&mut st.grab) {
                resp.request_focus();
            }
            let focused = resp.has_focus();
            st.page = (vp.height() / ROW_H) as usize;
            let cell_rect = |r: usize, c: usize| {
                Rect::from_min_max(
                    origin + vec2(xs[c], r as f32 * ROW_H),
                    origin + vec2(xs[c + 1], (r + 1) as f32 * ROW_H),
                )
            };
            let hit = |pos: egui::Pos2| {
                let v = pos - origin;
                (rows > 0 && ncol > 0).then(|| ((v.y.max(0.0) / ROW_H) as usize).min(rows - 1)).map(|r| (r, col_at(v.x)))
            };

            // Pointer
            if let Some(cell) = resp.interact_pointer_pos().and_then(hit) {
                let shift = ui.input(|i| i.modifiers.shift);
                let primary = ui.input(|i| i.pointer.primary_down() || i.pointer.primary_released());
                if resp.is_pointer_button_down_on() || resp.clicked() || resp.secondary_clicked() {
                    if st.editing.as_ref().is_some_and(|e| (e.row, e.col) != cell) {
                        out.commits.extend(st.finish_edit());
                    }
                    if st.editing.is_none() {
                        resp.request_focus();
                    }
                    let inside = st.range().is_some_and(|((r0, r1), (c0, c1))| (r0..=r1).contains(&cell.0) && (c0..=c1).contains(&cell.1));
                    match &mut st.sel {
                        // A right click inside the selection keeps it for the menu.
                        _ if !primary && inside => {}
                        Some(s) if primary && (shift || resp.dragged()) => s.1 = cell,
                        _ if resp.dragged() => {}
                        _ => st.sel = Some((cell, cell)),
                    }
                }
                if resp.double_clicked() && st.editing.is_none() {
                    self.begin(st, cell, None, &mut out);
                }
            }

            // Keyboard
            if focused && st.editing.is_none() && rows > 0 && ncol > 0 {
                ui.memory_mut(|m| {
                    m.set_focus_lock_filter(id, EventFilter { tab: true, horizontal_arrows: true, vertical_arrows: true, escape: false })
                });
                self.keys(ui, st, &mut out, rows, ncol);
            }

            // Cells
            let r0 = (vp.min.y / ROW_H).max(0.0) as usize;
            let r1 = ((vp.max.y / ROW_H).ceil() as usize).min(rows);
            let c0 = if ncol > 0 { col_at(vp.min.x) } else { 0 };
            let c1 = if ncol > 0 { (col_at(vp.max.x) + 1).min(ncol) } else { 0 };
            let range = st.range();
            let painter = ui.painter();
            for r in r0..r1 {
                let deleted = ed.deleted.contains(&r);
                let y = origin.y + r as f32 * ROW_H;
                let strip = Rect::from_min_max(pos2(view.min.x, y), pos2(origin.x + x, y + ROW_H));
                if deleted {
                    painter.rect_filled(strip, 0.0, p.row_deleted);
                } else if r >= rs.rows() {
                    painter.rect_filled(strip, 0.0, p.row_new);
                }
                for c in c0..c1 {
                    let rect = cell_rect(r, c);
                    if ed.updates.contains_key(&(r, c)) {
                        painter.rect_filled(rect, 0.0, p.cell_changed);
                    }
                    if range.is_some_and(|((a, b), (d, e))| (a..=b).contains(&r) && (d..=e).contains(&c)) {
                        painter.rect_filled(rect, 0.0, p.select);
                    }
                    let clip = rect.shrink2(vec2(PAD - 1.0, 0.0)).intersect(painter.clip_rect());
                    let (text, color) = match ed.cell(rs, r, c) {
                        Cell::Text(t) => (preview(t), p.text),
                        Cell::Null => ("NULL".into(), p.dim),
                        Cell::Default => ("default".into(), p.dim),
                    };
                    let right = match if r < rs.rows() { rs.stored(r, c) } else { Stored::Any } {
                        Stored::Any | Stored::Null => rs.columns[c].numeric,
                        k => matches!(k, Stored::Integer | Stored::Real),
                    };
                    let g = painter.layout_no_wrap(text, font.clone(), color);
                    let gx = if right && g.size().x < rect.width() - PAD * 2.0 { rect.max.x - PAD - g.size().x } else { rect.min.x + PAD };
                    let gp = pos2(gx, rect.center().y - g.size().y / 2.0);
                    if deleted {
                        painter.with_clip_rect(clip).hline(gx..=gx + g.size().x, rect.center().y, Stroke::new(1.0, p.red));
                    }
                    painter.with_clip_rect(clip).galley(gp, g, color);
                    painter.vline(rect.max.x, rect.y_range(), Stroke::new(1.0, p.line.gamma_multiply(0.55)));
                }
                painter.hline(strip.x_range(), y + ROW_H, Stroke::new(1.0, p.line.gamma_multiply(0.55)));
            }
            if let Some((_, cur)) = st.sel
                && cur.0 < rows
                && cur.1 < ncol
            {
                let rect = cell_rect(cur.0, cur.1);
                painter.rect_stroke(rect.shrink(0.5), 0.0, Stroke::new(if focused { 1.6 } else { 1.0 }, p.accent), StrokeKind::Inside);
                if std::mem::take(&mut st.reveal) {
                    ui.scroll_to_rect(rect, None);
                }
            }

            // In-place editor
            if let Some(e) = &mut st.editing {
                if e.row >= rows || e.col >= ncol {
                    st.editing = None;
                } else {
                    let rect = cell_rect(e.row, e.col);
                    let rect = Rect::from_min_size(rect.min, vec2(rect.width().max(160.0), rect.height()));
                    ui.painter().rect_filled(rect, 0.0, p.bg);
                    ui.painter().rect_stroke(rect, 0.0, Stroke::new(1.6, p.accent), StrokeKind::Inside);
                    let eid = id.with("cell-editor");
                    let (enter, tab, esc) = ui.input_mut(|i| {
                        (
                            i.consume_key(Modifiers::NONE, Key::Enter),
                            i.consume_key(Modifiers::NONE, Key::Tab),
                            i.consume_key(Modifiers::NONE, Key::Escape),
                        )
                    });
                    let te = egui::TextEdit::singleline(&mut e.text)
                        .id(eid)
                        .font(mono())
                        .frame(egui::Frame::NONE.inner_margin(egui::Margin::symmetric(PAD as i8, 3)))
                        .desired_width(rect.width())
                        .cursor_at_end(true);
                    let r = ui.put(rect, te);
                    if std::mem::take(&mut e.fresh) {
                        r.request_focus();
                    }
                    let (row, col) = (e.row, e.col);
                    if esc {
                        st.editing = None;
                        resp.request_focus();
                    } else if enter || tab {
                        out.commits.extend(st.finish_edit());
                        if enter {
                            st.select((row + 1).min(rows - 1), col);
                        } else {
                            st.select(row, (col + 1).min(ncol - 1));
                        }
                        resp.request_focus();
                    } else if r.lost_focus() {
                        out.commits.extend(st.finish_edit());
                    }
                }
            }
            resp
        });
        let resp = shown.inner;
        let off = shown.state.clamped_offset();

        // Header
        let head = Rect::from_min_max(full.min + vec2(gutter, 0.0), pos2(full.max.x, full.min.y + HEAD_H));
        let hp = ui.painter_at(head);
        hp.rect_filled(head, 0.0, p.panel);
        for c in 0..ncol {
            let r = Rect::from_min_max(
                pos2(head.min.x + xs[c] - off.x, head.min.y),
                pos2(head.min.x + xs[c + 1] - off.x, head.max.y),
            );
            if r.max.x < head.min.x || r.min.x > head.max.x {
                continue;
            }
            let vis = r.intersect(head);
            let h = ui.interact(vis, id.with(("head", c)), if self.sortable { Sense::click() } else { Sense::hover() });
            if h.hovered() {
                hp.rect_filled(vis, 0.0, p.raised);
            }
            let sorted = self.sort.filter(|s| s.0 == rs.columns[c].name);
            let clip = hp.with_clip_rect(vis.shrink2(vec2(PAD - 1.0, 0.0)));
            let g = clip.layout_no_wrap(rs.columns[c].name.replace('\n', " "), egui::FontId::proportional(13.0), p.text);
            let tx = r.min.x + PAD;
            let end = tx + g.size().x;
            clip.galley(pos2(tx, r.center().y - g.size().y / 2.0), g, p.text);
            if let Some((_, desc)) = sorted {
                clip.text(pos2(end + 5.0, r.center().y), Align2::LEFT_CENTER, if desc { "⏷" } else { "⏶" }, egui::FontId::proportional(11.0), p.accent);
            }
            hp.vline(r.max.x, r.y_range(), Stroke::new(1.0, p.line));
            if h.clicked() {
                out.sort = Some(c);
            }
            if !rs.columns[c].type_name.is_empty() {
                h.on_hover_text(format!("{}  {}", rs.columns[c].name, rs.columns[c].type_name));
            }
            let grip = Rect::from_center_size(pos2(r.max.x, r.center().y), vec2(8.0, HEAD_H)).intersect(head);
            let g = ui.interact(grip, id.with(("grip", c)), Sense::click_and_drag()).on_hover_and_drag_cursor(egui::CursorIcon::ResizeHorizontal);
            if g.dragged() {
                st.resized = true;
                st.widths[c] = (st.widths[c] + g.drag_delta().x).clamp(30.0, 2000.0);
            }
            if g.double_clicked() {
                st.resized = true;
                let longest = (0..rows.min(2000)).filter_map(|r| match ed.cell(rs, r, c) {
                    Cell::Text(t) => Some(t.chars().take(PREVIEW).count()),
                    _ => None,
                });
                st.widths[c] = (longest.max().unwrap_or(4).max(rs.columns[c].name.len() + 3) as f32 * char_w + PAD * 2.0).min(1200.0);
            }
        }
        ui.painter().hline(full.x_range(), head.max.y, Stroke::new(1.0, p.line));

        // Row numbers
        let left = Rect::from_min_max(pos2(full.min.x, body.min.y), pos2(body.min.x, full.max.y));
        let lp = ui.painter_at(left);
        lp.rect_filled(left, 0.0, p.panel);
        let r0 = (off.y / ROW_H).max(0.0) as usize;
        for r in r0..(r0 + (left.height() / ROW_H) as usize + 2).min(rows) {
            let y = left.min.y + (r as f32 + 0.5) * ROW_H - off.y;
            let on = st.range().is_some_and(|((a, b), _)| (a..=b).contains(&r));
            let label = if r >= rs.rows() { "+".to_string() } else { (self.first_row + r + 1).to_string() };
            lp.text(pos2(left.max.x - 7.0, y), Align2::RIGHT_CENTER, label, egui::FontId::monospace(11.0), if on { p.text } else { p.dim });
        }
        ui.painter().rect_filled(Rect::from_min_max(full.min, body.min), 0.0, p.panel);
        ui.painter().vline(body.min.x, full.y_range(), Stroke::new(1.0, p.line));
        let gut = ui.interact(left, id.with("gutter"), Sense::click_and_drag());
        if let Some(pos) = gut.interact_pointer_pos()
            && rows > 0
            && ncol > 0
        {
            let r = (((pos.y - left.min.y + off.y).max(0.0) / ROW_H) as usize).min(rows - 1);
            let from = if gut.dragged() && !gut.drag_started() || ui.input(|i| i.modifiers.shift) { st.sel.map_or(r, |s| s.0.0) } else { r };
            st.sel = Some(((from, 0), (r, ncol - 1)));
            resp.request_focus();
        }
        ui.advance_cursor_after_rect(full);
        (resp, out)
    }

    fn begin(&self, st: &mut GridState, (row, col): (usize, usize), typed: Option<String>, out: &mut Output) {
        let current = match self.edits.cell(self.rs, row, col) {
            Cell::Text(t) => t,
            _ => "",
        };
        let editable = self.editable && self.locked.get(col) != Some(&true);
        if !editable || (typed.is_none() && (current.contains('\n') || current.len() > 300)) {
            // Long or multi-line values get the large editor.
            if typed.is_none() {
                out.open = Some((row, col));
            }
            return;
        }
        if self.edits.deleted.contains(&row) {
            return;
        }
        st.editing = Some(Editing { row, col, text: typed.unwrap_or_else(|| current.to_string()), fresh: true });
    }

    fn keys(&self, ui: &Ui, st: &mut GridState, out: &mut Output, rows: usize, ncol: usize) {
        let events = ui.input(|i| i.filtered_events(&EventFilter { tab: true, horizontal_arrows: true, vertical_arrows: true, escape: false }));
        for ev in events {
            let (anchor, cur) = st.sel.unwrap_or(((0, 0), (0, 0)));
            match ev {
                Event::Copy => {
                    if let Some(t) = selection_tsv(self.rs, self.edits, st) {
                        ui.ctx().copy_text(t);
                    }
                }
                Event::Paste(t) if self.editable => {
                    if anchor == cur && !t.contains('\t') && t.trim_end_matches('\n').lines().count() <= 1 {
                        out.commits.push((cur.0, cur.1, Some(t.trim_end_matches(['\n', '\r']).to_string())));
                        continue;
                    }
                    let ((r0, _), (c0, _)) = st.range().unwrap_or_default();
                    for (dr, line) in t.trim_end_matches('\n').lines().enumerate() {
                        for (dc, v) in line.split('\t').enumerate() {
                            if r0 + dr < rows && c0 + dc < ncol {
                                out.commits.push((r0 + dr, c0 + dc, Some(v.to_string())));
                            }
                        }
                    }
                }
                Event::Text(t) if self.editable && !t.trim().is_empty() => {
                    self.begin(st, cur, Some(t), out);
                    return;
                }
                Event::Key { key, pressed: true, modifiers: m, .. } => {
                    let (r, c) = cur;
                    let to = match key {
                        Key::ArrowUp if m.command => (0, c),
                        Key::ArrowDown if m.command => (rows - 1, c),
                        Key::ArrowUp => (r.saturating_sub(1), c),
                        Key::ArrowDown => ((r + 1).min(rows - 1), c),
                        Key::ArrowLeft => (r, c.saturating_sub(1)),
                        Key::ArrowRight => (r, (c + 1).min(ncol - 1)),
                        Key::Tab if m.shift => (r, c.saturating_sub(1)),
                        Key::Tab => (r, (c + 1).min(ncol - 1)),
                        Key::Home if m.command => (0, 0),
                        Key::End if m.command => (rows - 1, ncol - 1),
                        Key::Home => (r, 0),
                        Key::End => (r, ncol - 1),
                        Key::PageUp => (r.saturating_sub(st.page), c),
                        Key::PageDown => ((r + st.page).min(rows - 1), c),
                        Key::A if m.command => {
                            st.sel = Some(((0, 0), (rows - 1, ncol - 1)));
                            continue;
                        }
                        Key::Enter | Key::F2 if !m.command => {
                            self.begin(st, cur, None, out);
                            return;
                        }
                        Key::Delete if self.editable => {
                            out.delete_rows = true;
                            continue;
                        }
                        _ => continue,
                    };
                    st.sel = Some((if m.shift && key != Key::Tab { anchor } else { to }, to));
                    st.reveal = true;
                }
                _ => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rs() -> ResultSet {
        let mut r = ResultSet::new(vec![Column { name: "id".into(), ..Default::default() }, Column { name: "v".into(), ..Default::default() }]);
        for i in 0..3 {
            r.push(Some(&i.to_string()));
            r.push(if i == 1 { None } else { Some("x\ty") });
        }
        r
    }

    #[test]
    fn edits_track_only_real_changes() {
        let r = rs();
        let mut e = Edits::default();
        e.set(&r, 0, 1, Some("new".into()));
        e.set(&r, 1, 1, None); // already NULL
        assert_eq!(e.len(), 1);
        e.set(&r, 0, 1, Some("x\ty".into())); // back to the original
        assert!(e.is_empty());
        e.set(&r, 1, 1, Some("".into())); // empty is not NULL
        e.inserted.push(vec![None; 2]);
        e.set(&r, 3, 1, None);
        e.delete(&r, [1, 2].into_iter());
        let c = e.changes(&r.columns);
        assert_eq!(c.len(), 3, "deleting a row drops its updates");
        assert!(matches!(&c[2], Change::Insert(v) if v == &[("v".to_string(), None)]));
        e.delete(&r, [1, 2, 3].into_iter());
        assert!(e.is_empty(), "deleting again restores, and removes new rows");
    }

    #[test]
    fn copies_ranges() {
        let r = rs();
        let mut st = GridState::default();
        st.sel = Some(((1, 1), (0, 0)));
        assert_eq!(selection_tsv(&r, &Edits::default(), &st).unwrap(), "0\t\"x\ty\"\n1\t");
        st.sel = Some(((0, 1), (0, 1)));
        assert_eq!(selection_tsv(&r, &Edits::default(), &st).unwrap(), "x\ty");
    }
}
