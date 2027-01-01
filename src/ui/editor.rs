//! SQL editor: highlighting, line numbers, current-statement marker and completion popup.

use super::complete::{self, Item, ItemKind};
use super::theme::{Icon, icon, mono, palette};
use crate::db::meta::{Schema, TableInfo};
use crate::sql::{self, Dialect, Stmt, Tok};
use eframe::egui::{
    self, Align2, Color32, Id, Key, Modifiers, Rect, Sense, Stroke, TextBuffer, TextFormat, Ui, pos2,
    text::{CCursor, CCursorRange, LayoutJob},
    text_edit::TextEditState,
    vec2,
};
use std::{
    hash::{DefaultHasher, Hash, Hasher},
    ops::Range,
    sync::Arc,
};

#[derive(Default)]
struct Popup {
    items: Vec<Item>,
    index: usize,
    start: usize,
    cursor: usize,
}

#[derive(Default)]
pub struct EditorState {
    /// Byte range of the selection, sorted. Empty when nothing is selected.
    pub selection: Range<usize>,
    pub cursor: usize,
    /// Underlined in red until the text changes.
    pub error: Option<Range<usize>>,
    /// Move the cursor here (bytes) and focus the editor.
    pub goto: Option<Range<usize>>,
    popup: Option<Popup>,
    refresh: bool,
    job: Option<(u64, LayoutJob)>,
    current: Option<(u64, usize, Option<Stmt>)>,
}

impl EditorState {
    /// Look the suggestions up again, because the catalog has just loaded.
    pub fn catalog_changed(&mut self) {
        self.refresh = self.popup.is_some();
    }
}

fn hash(t: impl Hash) -> u64 {
    let mut h = DefaultHasher::new();
    t.hash(&mut h);
    h.finish()
}

fn to_char(s: &str, byte: usize) -> usize {
    s.char_indices().take_while(|(i, _)| *i < byte).count()
}
fn to_byte(s: &str, ch: usize) -> usize {
    s.char_indices().nth(ch).map_or(s.len(), |(i, _)| i)
}

fn highlight(text: &str, d: Dialect, dark: bool, error: Option<&Range<usize>>) -> LayoutJob {
    let p = if dark { &super::theme::DARK } else { &super::theme::LIGHT };
    let mut job = LayoutJob::default();
    let mut put = |r: Range<usize>, color: Color32| {
        // Split where the error marker begins and ends.
        let mut cuts = vec![r.start, r.end];
        if let Some(e) = error {
            cuts.extend([e.start, e.end].into_iter().filter(|c| r.contains(c)));
            cuts.sort_unstable();
        }
        for w in cuts.windows(2).filter(|w| w[0] < w[1]) {
            let mut f = TextFormat::simple(mono(), color);
            if error.is_some_and(|e| e.start <= w[0] && w[1] <= e.end) {
                f.underline = Stroke::new(1.5, p.red);
                f.background = p.red.gamma_multiply(0.18);
            }
            job.append(&text[w[0]..w[1]], 0.0, f);
        }
    };
    let mut last = 0;
    for t in sql::tokenize(text, d) {
        put(last..t.start, p.text);
        let color = match t.kind {
            Tok::Word if sql::is_keyword(t.text(text), d) => p.keyword,
            Tok::Str => p.string,
            Tok::Number => p.number,
            Tok::Comment => p.dim,
            Tok::QuotedIdent => p.ident,
            _ => p.text,
        };
        put(t.start..t.end, color);
        last = t.end;
    }
    put(last..text.len(), p.text);
    job
}

/// Tidy up the statements in the selection, or all of them. Ctrl+Z takes it back in one step.
pub fn format(ctx: &egui::Context, id: Id, text: &mut String, d: Dialect, st: &mut EditorState) -> bool {
    let new = crate::format::format(text, d, st.selection.clone());
    st.popup = None;
    if new == *text {
        st.goto = Some(st.selection.clone());
        return false;
    }
    let at = |p| crate::format::moved(text, &new, p);
    let to = if st.selection.is_empty() { at(st.cursor)..at(st.cursor) } else { at(st.selection.start)..at(st.selection.end) };
    let mut state = TextEditState::load(ctx, id).unwrap_or_default();
    let mut undo = state.undoer();
    undo.add_undo(&(state.cursor.char_range().unwrap_or_default(), text.clone()));
    // What is typed next is a step of its own.
    let after = CCursorRange::two(CCursor::new(to_char(&new, to.start)), CCursor::new(to_char(&new, to.end)));
    undo.add_undo(&(after, new.clone()));
    state.set_undoer(undo);
    state.store(ctx, id);
    *text = new;
    st.error = None;
    st.goto = Some(to);
    true
}

/// Comment or uncomment every line touched by `sel`.
pub fn toggle_comment(text: &mut String, sel: Range<usize>) -> Range<usize> {
    let start = text[..sel.start].rfind('\n').map_or(0, |i| i + 1);
    let last = if sel.end > sel.start && text[..sel.end].ends_with('\n') { sel.end - 1 } else { sel.end };
    let end = text[last..].find('\n').map_or(text.len(), |i| last + i);
    let lines: Vec<&str> = text[start..end].split('\n').collect();
    let all = lines.iter().filter(|l| !l.trim().is_empty()).all(|l| l.trim_start().starts_with("--"));
    let new: Vec<String> = lines
        .iter()
        .map(|l| {
            if l.trim().is_empty() {
                l.to_string()
            } else if all {
                let r = l.replacen("--", "", 1);
                let at = l.find("--").unwrap_or(0);
                if r[at..].starts_with(' ') { format!("{}{}", &r[..at], &r[at + 1..]) } else { r }
            } else {
                format!("-- {l}")
            }
        })
        .collect();
    let new = new.join("\n");
    let e = start + new.len();
    text.replace_range(start..end, &new);
    if sel.is_empty() { e..e } else { start..e }
}

pub fn show(
    ui: &mut Ui,
    id: Id,
    text: &mut String,
    d: Dialect,
    st: &mut EditorState,
    schemas: &[Schema],
    columns: impl FnMut(&str, &str) -> Option<Arc<TableInfo>>,
) -> bool {
    let p = palette(ui);
    let dark = ui.visuals().dark_mode;
    let mut changed = false;

    // A click elsewhere in this frame, such as on a menu, would take the focus right back.
    let settled = !ui.input(|i| i.pointer.any_click());
    if !settled && st.goto.is_some() {
        ui.ctx().request_repaint();
    }
    if settled && let Some(g) = st.goto.take() {
        let g = g.start.min(text.len())..g.end.min(text.len());
        let mut s = TextEditState::load(ui.ctx(), id).unwrap_or_default();
        s.cursor.set_char_range(Some(CCursorRange::two(CCursor::new(to_char(text, g.start)), CCursor::new(to_char(text, g.end)))));
        s.store(ui.ctx(), id);
        ui.memory_mut(|m| m.request_focus(id));
    }
    let focused = ui.memory(|m| m.has_focus(id));
    let mut force = false;
    if focused {
        if ui.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::Slash)) {
            let r = toggle_comment(text, st.selection.clone());
            st.goto = Some(r);
            changed = true;
        }
        force = ui.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::Space));
        // The popup takes these keys before the text box sees them.
        if let Some(pop) = &mut st.popup {
            let n = pop.items.len();
            let (down, up, accept, close) = ui.input_mut(|i| {
                (
                    i.consume_key(Modifiers::NONE, Key::ArrowDown),
                    i.consume_key(Modifiers::NONE, Key::ArrowUp),
                    i.consume_key(Modifiers::NONE, Key::Tab) || i.consume_key(Modifiers::NONE, Key::Enter),
                    i.consume_key(Modifiers::NONE, Key::Escape),
                )
            });
            if down {
                pop.index = (pop.index + 1) % n;
            }
            if up {
                pop.index = (pop.index + n - 1) % n;
            }
            if accept {
                accept_item(text, st);
                changed = true;
            } else if close {
                st.popup = None;
            }
        }
        if settled && let Some(g) = st.goto.take() {
            let mut s = TextEditState::load(ui.ctx(), id).unwrap_or_default();
            s.cursor.set_char_range(Some(CCursorRange::two(CCursor::new(to_char(text, g.start)), CCursor::new(to_char(text, g.end)))));
            s.store(ui.ctx(), id);
        }
    }

    let lines = text.bytes().filter(|&b| b == b'\n').count() + 1;
    let gutter = 22.0 + 7.6 * (lines.to_string().len().max(2) as f32);
    let full = ui.available_rect_before_wrap();
    ui.painter().rect_filled(full, 0.0, p.bg);
    let out = egui::ScrollArea::both()
        .id_salt(id.with("scroll"))
        .auto_shrink([false, false])
        .show(ui, |ui| {
            let error = st.error.clone();
            let cache = &mut st.job;
            let mut layouter = |ui: &Ui, buf: &dyn TextBuffer, _wrap: f32| {
                let s = buf.as_str();
                let key = hash((s, dark, &error));
                if cache.as_ref().is_none_or(|c| c.0 != key) {
                    *cache = Some((key, highlight(s, d, dark, error.as_ref())));
                }
                let job = cache.as_ref().unwrap().1.clone();
                ui.fonts_mut(|f| f.layout_job(job))
            };
            egui::TextEdit::multiline(text)
                .id(id)
                .code_editor()
                .frame(egui::Frame::NONE.inner_margin(egui::Margin { left: gutter as i8, right: 20, top: 6, bottom: 60 }))
                .event_filter(egui::EventFilter { tab: true, horizontal_arrows: true, vertical_arrows: true, escape: true })
                .desired_width(f32::INFINITY)
                .min_size(vec2(full.width() - 4.0, full.height() - 4.0))
                .layouter(&mut layouter)
                .show(ui)
        })
        .inner;

    if out.response.response.changed() {
        changed = true;
    }
    if changed {
        st.error = None;
    }
    if let Some(r) = out.cursor_range {
        let c = r.as_sorted_char_range();
        st.selection = to_byte(text, c.start.0)..to_byte(text, c.end.0);
        st.cursor = to_byte(text, r.primary.index.0);
    }
    st.cursor = st.cursor.min(text.len());
    st.selection = st.selection.start.min(text.len())..st.selection.end.min(text.len());

    // Current statement and line numbers
    let key = hash(&*text);
    if st.current.as_ref().is_none_or(|c| (c.0, c.1) != (key, st.cursor)) {
        st.current = Some((key, st.cursor, sql::statement_at(text, d, st.cursor)));
    }
    let g = &out.galley;
    let origin = out.galley_pos;
    let painter = ui.painter_at(full);
    let char_y = |byte: usize| g.pos_from_cursor(CCursor::new(to_char(text, byte)));
    if let Some((_, _, Some(s))) = st.current {
        let (a, b) = (char_y(s.start), char_y(s.end));
        let bar = Rect::from_min_max(pos2(origin.x - 8.0, origin.y + a.min.y), pos2(origin.x - 6.0, origin.y + b.max.y));
        painter.rect_filled(bar, 1.0, p.accent.gamma_multiply(0.8));
    }
    let current_line = text[..st.cursor].bytes().filter(|&b| b == b'\n').count();
    let mut n = 0;
    let mut new_line = true;
    for row in &g.rows {
        let y = origin.y + row.pos.y;
        if new_line {
            if y > full.min.y - 20.0 && y < full.max.y {
                let col = if n == current_line { p.text } else { p.dim.gamma_multiply(0.8) };
                painter.text(pos2(origin.x - 14.0, y + 1.0), Align2::RIGHT_TOP, n + 1, egui::FontId::monospace(11.5), col);
            }
            n += 1;
        }
        new_line = row.ends_with_newline;
    }

    // Completion
    let typed = out.response.response.changed()
        && ui.input(|i| i.events.iter().any(|e| matches!(e, egui::Event::Text(_)) || matches!(e, egui::Event::Key { key: Key::Backspace, pressed: true, .. })));
    let moved = st.popup.as_ref().is_some_and(|x| x.cursor != st.cursor);
    if !focused || !st.selection.is_empty() {
        st.popup = None;
    } else if force || typed || std::mem::take(&mut st.refresh) {
        let had = st.popup.is_some();
        st.popup = complete::context(text, d, st.cursor)
            .filter(|c| force || had || !c.prefix.is_empty() || c.qualifier.is_some())
            .filter(|c| !c.prefix.is_empty() || c.qualifier.is_some() || force || c.wants_table)
            .and_then(|c| {
                let items = complete::suggest(&c, d, schemas, columns);
                let done = items.len() == 1 && items[0].insert == c.prefix;
                (!items.is_empty() && !done).then_some(Popup { items, index: 0, start: c.start, cursor: st.cursor })
            });
    } else if moved {
        st.popup = None;
    }
    if let Some(pop) = &mut st.popup {
        let at = char_y(pop.start.min(text.len()));
        let pos = origin + vec2(at.min.x - 26.0, at.max.y + 3.0);
        let mut clicked = false;
        egui::Area::new(id.with("popup")).order(egui::Order::Foreground).fixed_pos(pos).constrain(true).show(ui.ctx(), |ui| {
            egui::Frame::popup(ui.style()).inner_margin(3.0).show(ui, |ui| {
                ui.set_width(390.0);
                ui.spacing_mut().item_spacing.y = 0.0;
                let h = (pop.items.len() as f32 * 22.0).min(230.0);
                egui::ScrollArea::vertical().max_height(h).min_scrolled_height(h).show(ui, |ui| {
                    for (i, it) in pop.items.iter().enumerate() {
                        let (r, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 22.0), Sense::click());
                        if i == pop.index {
                            ui.painter().rect_filled(r, 3.0, p.select);
                            ui.scroll_to_rect(r, None);
                        } else if resp.hovered() {
                            ui.painter().rect_filled(r, 3.0, p.raised);
                        }
                        let (ic, col) = match it.kind {
                            ItemKind::Column => (Icon::Column, p.ident),
                            ItemKind::Table => (Icon::Table, p.accent),
                            ItemKind::Schema => (Icon::Schema, p.amber),
                            ItemKind::Function => (Icon::Function, p.keyword),
                            ItemKind::Keyword => (Icon::Console, p.dim),
                        };
                        icon(ui.painter(), pos2(r.min.x + 13.0, r.center().y), ic, col);
                        let w = ui.painter().text(pos2(r.min.x + 27.0, r.center().y), Align2::LEFT_CENTER, &it.label, mono(), p.text);
                        let clip = Rect::from_min_max(pos2(w.max.x + 10.0, r.min.y), r.max);
                        ui.painter_at(clip).text(pos2(r.max.x - 6.0, r.center().y), Align2::RIGHT_CENTER, &it.detail, egui::FontId::proportional(11.5), p.dim);
                        if resp.clicked() {
                            pop.index = i;
                            clicked = true;
                        }
                    }
                });
            });
        });
        if clicked {
            accept_item(text, st);
            changed = true;
        }
    }
    changed
}

fn accept_item(text: &mut String, st: &mut EditorState) {
    if let Some(p) = st.popup.take()
        && let Some(it) = p.items.get(p.index)
        && p.start <= p.cursor
        && text.is_char_boundary(p.start)
        && p.cursor <= text.len()
    {
        text.replace_range(p.start..p.cursor, &it.insert);
        let e = p.start + it.insert.len();
        st.goto = Some(e..e);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn comments_toggle() {
        let mut s = "select 1\nfrom é\nwhere 2".to_string();
        let r = toggle_comment(&mut s, 3..12);
        assert_eq!(s, "-- select 1\n-- from é\nwhere 2");
        toggle_comment(&mut s, r);
        assert_eq!(s, "select 1\nfrom é\nwhere 2");
    }

    #[test]
    fn highlight_keeps_every_byte() {
        for s in ["", "select 'é', nope from t -- x", "\n\n  ", "'unterminated"] {
            for e in [None, Some(3..7), Some(0..1000)] {
                let e = e.map(|e: Range<usize>| e.start.min(s.len())..e.end.min(s.len()));
                assert_eq!(highlight(s, Dialect::Postgres, true, e.as_ref()).text, s);
            }
        }
    }
}
