use eframe::egui::{self, Color32, CornerRadius, FontFamily, FontId, Pos2, Rect, Stroke, TextStyle, Theme, Visuals, epaint::StrokeKind, vec2};

pub struct Palette {
    pub bg: Color32,
    pub panel: Color32,
    pub raised: Color32,
    pub line: Color32,
    pub text: Color32,
    pub dim: Color32,
    pub accent: Color32,
    pub select: Color32,
    pub green: Color32,
    pub red: Color32,
    pub amber: Color32,
    pub keyword: Color32,
    pub string: Color32,
    pub number: Color32,
    pub ident: Color32,
    pub row_new: Color32,
    pub row_deleted: Color32,
    pub cell_changed: Color32,
}

const fn c(hex: u32) -> Color32 {
    Color32::from_rgb((hex >> 16) as u8, (hex >> 8) as u8, hex as u8)
}

pub static DARK: Palette = Palette {
    bg: c(0x1e1f22), panel: c(0x2b2d30), raised: c(0x393b40), line: c(0x3c3f44), text: c(0xd5d8de), dim: c(0x8c919b),
    accent: c(0x4682fa), select: c(0x2e436e), green: c(0x5fad65), red: c(0xf26d6d), amber: c(0xe0a84e),
    keyword: c(0xcf8e6d), string: c(0x6aab73), number: c(0x2aacb8), ident: c(0xc77dbb),
    row_new: c(0x26382b), row_deleted: c(0x45282b), cell_changed: c(0x3a3f22),
};
pub static LIGHT: Palette = Palette {
    bg: c(0xffffff), panel: c(0xf4f5f7), raised: c(0xe6e8ec), line: c(0xd9dce1), text: c(0x1f2328), dim: c(0x6a707b),
    accent: c(0x2f6ae0), select: c(0xcfdffc), green: c(0x2f7d3b), red: c(0xc93434), amber: c(0x9a6700),
    keyword: c(0x0033b3), string: c(0x067d17), number: c(0x1750eb), ident: c(0x871094),
    row_new: c(0xe3f4e5), row_deleted: c(0xfbe3e4), cell_changed: c(0xfdf3cd),
};

pub fn palette(ui: &egui::Ui) -> &'static Palette {
    if ui.visuals().dark_mode { &DARK } else { &LIGHT }
}

pub fn mono() -> FontId {
    FontId::new(13.0, FontFamily::Monospace)
}

pub fn apply(ctx: &egui::Context) {
    for (theme, p, base) in [(Theme::Dark, &DARK, Visuals::dark()), (Theme::Light, &LIGHT, Visuals::light())] {
        ctx.style_mut_of(theme, |s| {
            let mut v = base.clone();
            v.panel_fill = p.panel;
            v.window_fill = p.panel;
            v.window_stroke = Stroke::new(1.0, p.line);
            v.extreme_bg_color = p.bg;
            v.faint_bg_color = p.raised;
            v.hyperlink_color = p.accent;
            v.selection.bg_fill = p.select;
            v.selection.stroke = Stroke::new(1.0, p.accent);
            v.error_fg_color = p.red;
            v.warn_fg_color = p.amber;
            v.window_corner_radius = CornerRadius::same(8);
            v.menu_corner_radius = CornerRadius::same(6);
            let w = &mut v.widgets;
            for (x, fill, line) in [
                (&mut w.noninteractive, p.panel, p.line),
                (&mut w.inactive, p.raised, p.line),
                (&mut w.hovered, p.raised, p.dim),
                (&mut w.active, p.select, p.accent),
                (&mut w.open, p.raised, p.line),
            ] {
                x.bg_fill = fill;
                x.weak_bg_fill = fill;
                x.bg_stroke = Stroke::new(1.0, line);
                x.fg_stroke = Stroke::new(1.0, p.text);
                x.corner_radius = CornerRadius::same(4);
            }
            s.visuals = v;
            s.spacing.item_spacing = vec2(6.0, 5.0);
            s.spacing.button_padding = vec2(9.0, 4.0);
            s.spacing.interact_size.y = 24.0;
            for (k, size) in [(TextStyle::Body, 13.5), (TextStyle::Button, 13.5), (TextStyle::Small, 11.5), (TextStyle::Heading, 17.0)] {
                s.text_styles.insert(k, FontId::new(size, FontFamily::Proportional));
            }
            s.text_styles.insert(TextStyle::Monospace, mono());
        });
    }
}

#[derive(Clone, Copy, PartialEq)]
pub enum Icon {
    Server,
    Database,
    Schema,
    Folder,
    Table,
    View,
    Function,
    Sequence,
    Column,
    Key,
    Index,
    Console,
}

/// Small line icons, drawn so no image or icon font has to be loaded.
pub fn icon(p: &egui::Painter, center: Pos2, i: Icon, col: Color32) {
    let s = Stroke::new(1.2, col);
    let r = Rect::from_center_size(center, vec2(12.0, 11.0));
    let at = |x: f32, y: f32| r.min + vec2(x, y);
    let line = |a: Pos2, b: Pos2| {
        p.line_segment([a, b], s);
    };
    match i {
        Icon::Server => {
            for y in [0.5, 6.0] {
                p.rect_stroke(Rect::from_min_size(at(0.0, y), vec2(12.0, 4.5)), 1.0, s, StrokeKind::Middle);
                p.circle_filled(at(2.8, y + 2.25), 0.9, col);
            }
        }
        Icon::Database => {
            for y in [2.0, 9.0] {
                p.add(egui::epaint::EllipseShape::stroke(at(6.0, y), vec2(4.6, 1.9), s));
            }
            line(at(1.4, 2.0), at(1.4, 9.0));
            line(at(10.6, 2.0), at(10.6, 9.0));
        }
        Icon::Schema => {
            p.rect_stroke(Rect::from_min_size(at(3.8, 0.0), vec2(4.4, 3.4)), 0.5, s, StrokeKind::Middle);
            for x in [0.0, 7.6] {
                p.rect_stroke(Rect::from_min_size(at(x, 7.4), vec2(4.4, 3.4)), 0.5, s, StrokeKind::Middle);
                line(at(x + 2.2, 7.4), at(x + 2.2, 5.4));
            }
            line(at(2.2, 5.4), at(9.8, 5.4));
            line(at(6.0, 3.4), at(6.0, 5.4));
        }
        Icon::Folder => {
            p.add(egui::Shape::closed_line(
                vec![at(0.0, 1.0), at(4.5, 1.0), at(6.0, 3.0), at(12.0, 3.0), at(12.0, 10.0), at(0.0, 10.0)],
                s,
            ));
        }
        Icon::Table | Icon::View => {
            p.rect_stroke(r, 1.0, s, StrokeKind::Middle);
            line(at(0.0, 3.6), at(12.0, 3.6));
            if i == Icon::Table {
                line(at(0.0, 7.3), at(12.0, 7.3));
                line(at(4.2, 3.6), at(4.2, 11.0));
            } else {
                p.circle_stroke(at(6.0, 7.3), 1.9, s);
            }
        }
        Icon::Function => {
            p.text(center, egui::Align2::CENTER_CENTER, "ƒ", FontId::proportional(14.0), col);
        }
        Icon::Sequence => {
            p.text(center, egui::Align2::CENTER_CENTER, "123", FontId::proportional(8.5), col);
        }
        Icon::Column => {
            p.rect_stroke(Rect::from_center_size(center, vec2(5.0, 11.0)), 1.0, s, StrokeKind::Middle);
        }
        Icon::Key => {
            p.circle_stroke(at(3.2, 5.5), 2.7, s);
            line(at(5.9, 5.5), at(12.0, 5.5));
            line(at(9.0, 5.5), at(9.0, 8.2));
            line(at(11.6, 5.5), at(11.6, 8.2));
        }
        Icon::Index => {
            for (k, w) in [12.0, 9.0, 6.0, 3.0].into_iter().enumerate() {
                line(at(0.0, 1.0 + 3.0 * k as f32), at(w, 1.0 + 3.0 * k as f32));
            }
        }
        Icon::Console => {
            p.rect_stroke(r, 1.0, s, StrokeKind::Middle);
            line(at(2.5, 3.2), at(5.0, 5.5));
            line(at(5.0, 5.5), at(2.5, 7.8));
            line(at(6.5, 8.0), at(9.5, 8.0));
        }
    }
}

pub fn chevron(p: &egui::Painter, c: Pos2, open: bool, col: Color32) {
    let pts = if open {
        vec![c + vec2(-3.5, -2.0), c + vec2(0.0, 1.8), c + vec2(3.5, -2.0)]
    } else {
        vec![c + vec2(-1.8, -3.5), c + vec2(2.0, 0.0), c + vec2(-1.8, 3.5)]
    };
    p.line(pts, Stroke::new(1.3, col));
}

/// The one emphasised action of a view.
pub fn primary(ui: &mut egui::Ui, enabled: bool, text: &str) -> egui::Response {
    let b = egui::Button::new(egui::RichText::new(text).color(Color32::WHITE)).fill(palette(ui).accent).stroke(Stroke::NONE);
    ui.add_enabled(enabled, b)
}

pub fn destructive(ui: &mut egui::Ui, enabled: bool, text: &str) -> egui::Response {
    let b = egui::Button::new(egui::RichText::new(text).color(Color32::WHITE)).fill(c(0xb83a3a)).stroke(Stroke::NONE);
    ui.add_enabled(enabled, b)
}
