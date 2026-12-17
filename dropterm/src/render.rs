//! Draw an alacritty_terminal grid with the egui painter.

use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::term::Term;
use alacritty_terminal::term::cell::Flags;
use alacritty_terminal::term::color::Colors;
use alacritty_terminal::vte::ansi::{Color, CursorShape, NamedColor, Rgb};
use eframe::egui::{Align2, Color32, FontId, Painter, Pos2, Rect, Stroke, StrokeKind, pos2, vec2};

use crate::config::{ColorConfig, parse_hex};
use crate::terminal::EventProxy;

#[derive(Clone)]
pub struct Theme {
    pub fg: Color32,
    pub bg: Color32,
    pub cursor: Color32,
    pub selection: Color32,
    pub tab_bar: Color32,
    pub tab_active: Color32,
    pub accent: Color32,
    pub ansi: [Color32; 16],
}

fn hex(s: &str, fallback: Color32) -> Color32 {
    parse_hex(s).map(|[r, g, b]| Color32::from_rgb(r, g, b)).unwrap_or(fallback)
}

impl Theme {
    pub fn from_config(c: &ColorConfig) -> Theme {
        let def = ColorConfig::default();
        let mut ansi = [Color32::WHITE; 16];
        for (i, slot) in ansi.iter_mut().enumerate() {
            let fallback = hex(&def.palette[i], Color32::WHITE);
            *slot = c.palette.get(i).map(|s| hex(s, fallback)).unwrap_or(fallback);
        }
        Theme {
            fg: hex(&c.foreground, Color32::from_gray(220)),
            bg: hex(&c.background, Color32::from_gray(20)),
            cursor: hex(&c.cursor, Color32::from_gray(220)),
            selection: hex(&c.selection, Color32::from_gray(70)),
            tab_bar: hex(&c.tab_bar, Color32::from_gray(15)),
            tab_active: hex(&c.tab_active, Color32::from_gray(40)),
            accent: hex(&c.accent, Color32::LIGHT_BLUE),
            ansi,
        }
    }

    fn indexed(&self, idx: usize) -> Color32 {
        match idx {
            0..=15 => self.ansi[idx],
            16..=231 => {
                // 6x6x6 color cube.
                let i = idx - 16;
                let level = |v: usize| if v == 0 { 0 } else { (v * 40 + 55) as u8 };
                Color32::from_rgb(level(i / 36), level((i / 6) % 6), level(i % 6))
            }
            232..=255 => {
                let v = (8 + (idx - 232) * 10) as u8;
                Color32::from_rgb(v, v, v)
            }
            _ => self.fg,
        }
    }
}

fn rgb(c: Rgb) -> Color32 {
    Color32::from_rgb(c.r, c.g, c.b)
}

fn dim(c: Color32) -> Color32 {
    Color32::from_rgb(
        (c.r() as f32 * 0.66) as u8,
        (c.g() as f32 * 0.66) as u8,
        (c.b() as f32 * 0.66) as u8,
    )
}

/// Resolve a terminal color, honouring palette changes the application made via OSC 4/10/11.
fn resolve(color: Color, colors: &Colors, theme: &Theme, bold: bool) -> Color32 {
    match color {
        Color::Spec(c) => rgb(c),
        Color::Indexed(i) => {
            let mut idx = i as usize;
            if bold && idx < 8 {
                idx += 8;
            }
            colors[idx].map(rgb).unwrap_or_else(|| theme.indexed(idx))
        }
        Color::Named(n) => {
            let mut idx = n as usize;
            if bold && idx < 8 {
                idx += 8;
            }
            if let Some(c) = colors[idx] {
                return rgb(c);
            }
            match idx {
                0..=15 => theme.ansi[idx],
                _ => match n {
                    NamedColor::Background => theme.bg,
                    NamedColor::Cursor => theme.cursor,
                    NamedColor::DimForeground => dim(theme.fg),
                    NamedColor::DimBlack
                    | NamedColor::DimRed
                    | NamedColor::DimGreen
                    | NamedColor::DimYellow
                    | NamedColor::DimBlue
                    | NamedColor::DimMagenta
                    | NamedColor::DimCyan
                    | NamedColor::DimWhite => {
                        let base = n as usize - NamedColor::DimBlack as usize;
                        dim(theme.ansi[base])
                    }
                    _ => theme.fg,
                },
            }
        }
    }
}

/// Cell geometry in points.
#[derive(Clone, Copy, Debug)]
pub struct Metrics {
    pub cell_w: f32,
    pub cell_h: f32,
    /// Vertical offset of the glyph inside the cell (half the extra line spacing).
    pub text_dy: f32,
}

struct Run {
    row: usize,
    col: usize,
    fg: Color32,
    text: String,
}

pub struct DrawParams<'a> {
    pub origin: Pos2,
    pub metrics: Metrics,
    pub font: &'a FontId,
    pub theme: &'a Theme,
    pub bg_alpha: u8,
    pub focused: bool,
    pub cursor_on: bool,
}

pub fn draw_terminal(painter: &Painter, term: &Term<EventProxy>, p: &DrawParams) {
    let content = term.renderable_content();
    let m = p.metrics;
    let theme = p.theme;
    let colors = content.colors;
    let offset = content.display_offset as i32;
    let screen_lines = term.screen_lines();
    let selection = content.selection;

    let cell_rect = |row: usize, col: usize, width: usize| {
        Rect::from_min_size(
            pos2(p.origin.x + col as f32 * m.cell_w, p.origin.y + row as f32 * m.cell_h),
            vec2(m.cell_w * width as f32, m.cell_h),
        )
    };

    // Background color for the default background (drawn by the caller) — compare in opaque form.
    let default_bg = theme.bg;

    let mut bg_rects: Vec<(Rect, Color32)> = Vec::new();
    let mut lines: Vec<(Rect, Color32)> = Vec::new();
    let mut runs: Vec<Run> = Vec::new();
    let mut cursor_glyph: Option<(char, Color32, Color32, usize)> = None;

    let cursor = content.cursor;
    let cursor_row = cursor.point.line.0 + offset;

    for indexed in content.display_iter {
        let cell = indexed.cell;
        let point = indexed.point;
        let row = (point.line.0 + offset) as usize;
        let col = point.column.0;
        if row >= screen_lines {
            continue;
        }
        let flags = cell.flags;
        if flags.intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER) {
            continue;
        }

        let bold = flags.contains(Flags::BOLD);
        let mut fg = resolve(cell.fg, colors, theme, bold);
        let mut bg = resolve(cell.bg, colors, theme, false);
        if flags.contains(Flags::DIM) {
            fg = dim(fg);
        }
        if flags.contains(Flags::INVERSE) {
            std::mem::swap(&mut fg, &mut bg);
        }
        let selected = selection.is_some_and(|s| s.contains_cell(&indexed, cursor.point, cursor.shape));
        if selected {
            bg = theme.selection;
        }
        if flags.contains(Flags::HIDDEN) {
            fg = bg;
        }

        let width = if flags.contains(Flags::WIDE_CHAR) { 2 } else { 1 };
        let rect = cell_rect(row, col, width);

        if bg != default_bg {
            let a = if selected { 255 } else { p.bg_alpha };
            let bgc = Color32::from_rgba_unmultiplied(bg.r(), bg.g(), bg.b(), a);
            match bg_rects.last_mut() {
                Some((r, c)) if *c == bgc && (r.max.x - rect.min.x).abs() < 0.5 && (r.min.y - rect.min.y).abs() < 0.5 => {
                    r.max.x = rect.max.x;
                }
                _ => bg_rects.push((rect, bgc)),
            }
        }

        if flags.intersects(Flags::ALL_UNDERLINES) {
            let y = rect.max.y - 2.0;
            lines.push((Rect::from_min_max(pos2(rect.min.x, y), pos2(rect.max.x, y + 1.0)), fg));
        }
        if flags.contains(Flags::STRIKEOUT) {
            let y = rect.center().y;
            lines.push((Rect::from_min_max(pos2(rect.min.x, y), pos2(rect.max.x, y + 1.0)), fg));
        }

        let is_cursor_cell = cursor_row as usize == row && cursor.point.column.0 == col;
        if is_cursor_cell {
            cursor_glyph = Some((cell.c, fg, bg, width));
        }

        let c = cell.c;
        if c == ' ' || c == '\t' || c == '\0' {
            continue;
        }
        let mut text = String::new();
        text.push(c);
        if let Some(zw) = cell.zerowidth() {
            text.extend(zw.iter());
        }

        // Extend the current run if this cell continues it exactly; wide chars always get their own run.
        if width == 1 {
            if let Some(run) = runs.last_mut() {
                let run_len = run.text.chars().count();
                if run.row == row && run.fg == fg && run.col + run_len == col && run.text.is_ascii() && c.is_ascii() {
                    run.text.push(c);
                    continue;
                }
            }
        }
        runs.push(Run { row, col, fg, text });
    }

    for (rect, color) in bg_rects {
        painter.rect_filled(rect, 0.0, color);
    }

    for run in &runs {
        let pos = pos2(
            p.origin.x + run.col as f32 * m.cell_w,
            p.origin.y + run.row as f32 * m.cell_h + m.text_dy,
        );
        if run.text.is_ascii() {
            painter.text(pos, Align2::LEFT_TOP, &run.text, p.font.clone(), run.fg);
        } else {
            // Non-ASCII: place each char on its own cell so fallback-font widths can't drift the grid.
            let mut x = pos.x;
            for ch in run.text.chars() {
                painter.text(pos2(x, pos.y), Align2::LEFT_TOP, ch.to_string(), p.font.clone(), run.fg);
                x += m.cell_w;
            }
        }
    }

    for (rect, color) in lines {
        painter.rect_filled(rect, 0.0, color);
    }

    // Cursor.
    if cursor.shape != CursorShape::Hidden && cursor_row >= 0 && (cursor_row as usize) < screen_lines && p.cursor_on {
        let row = cursor_row as usize;
        let col = cursor.point.column.0;
        let (ch, _fg, cell_bg, width) = cursor_glyph.unwrap_or((' ', theme.fg, theme.bg, 1));
        let rect = cell_rect(row, col, width);
        let ccolor = colors[NamedColor::Cursor].map(rgb).unwrap_or(theme.cursor);
        let shape = if p.focused { cursor.shape } else { CursorShape::HollowBlock };
        match shape {
            CursorShape::Block => {
                painter.rect_filled(rect, 0.0, ccolor);
                if ch != ' ' && ch != '\0' {
                    let pos = pos2(rect.min.x, rect.min.y + m.text_dy);
                    let text_color = if cell_bg == theme.bg { theme.bg } else { cell_bg };
                    painter.text(pos, Align2::LEFT_TOP, ch.to_string(), p.font.clone(), text_color);
                }
            }
            CursorShape::Beam => {
                painter.rect_filled(Rect::from_min_size(rect.min, vec2(2.0, m.cell_h)), 0.0, ccolor);
            }
            CursorShape::Underline => {
                painter.rect_filled(
                    Rect::from_min_max(pos2(rect.min.x, rect.max.y - 2.0), rect.max),
                    0.0,
                    ccolor,
                );
            }
            CursorShape::HollowBlock => {
                painter.rect_stroke(rect.shrink(0.5), 0.0, Stroke::new(1.0, ccolor), StrokeKind::Inside);
            }
            CursorShape::Hidden => {}
        }
    }
}
