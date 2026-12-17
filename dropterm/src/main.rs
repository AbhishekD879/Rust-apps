//! dropterm — a ddterm / Quake-style drop-down terminal for Windows.
//!
//! * Terminal emulation: `alacritty_terminal` (the VT engine of Alacritty) over Windows ConPTY.
//! * Rendering: egui / eframe (OpenGL).
//! * Drop-down behaviour: a Win32 thread with a global hotkey and a clipped slide animation.

#![windows_subsystem = "windows"]

mod config;
mod input;
mod render;
mod terminal;
mod window;

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant};

use alacritty_terminal::event::{Event as TermEvent, WindowSize};
use alacritty_terminal::grid::Scroll;
use alacritty_terminal::index::{Column, Line, Point, Side};
use alacritty_terminal::selection::{Selection, SelectionType};
use alacritty_terminal::term::TermMode;
use alacritty_terminal::vte::ansi::Rgb;
use eframe::egui::{
    self, Align2, Color32, CursorIcon, Event, FontData, FontDefinitions, FontFamily, FontId, Id, Key,
    Modifiers, MouseWheelUnit, PointerButton, Pos2, Rect, Sense, pos2, vec2,
};

use config::Config;
use render::{DrawParams, Metrics, Theme};
use terminal::{GridSize, Session, SessionEvent};
use window::Controller;

const TAB_BAR_H: f32 = 28.0;
const HANDLE_H: f32 = 5.0;

struct ClickState {
    at: Instant,
    cell: (usize, usize),
    count: u8,
}

struct App {
    cfg: Config,
    theme: Theme,
    font_size: f32,
    sessions: Vec<Session>,
    active: usize,
    next_id: u64,
    tx: Sender<SessionEvent>,
    rx: Receiver<SessionEvent>,
    controller: Option<Controller>,
    frames: u64,
    was_focused: bool,
    error: Option<String>,
    blink_epoch: Instant,
    grid: GridSize,
    cell_px: (u16, u16),
    metrics: Metrics,
    term_origin: Pos2,
    selecting: bool,
    mouse_reporting_button: Option<u8>,
    last_click: Option<ClickState>,
    resize_drag: Option<f32>,
    scroll_acc: f32,
}

fn load_fonts(ctx: &egui::Context, cfg: &Config) {
    let mut fonts = FontDefinitions::default();
    let windir = std::env::var("WINDIR").unwrap_or_else(|_| "C:\\Windows".into());
    let fonts_dir = std::path::Path::new(&windir).join("Fonts");

    let mut candidates: Vec<std::path::PathBuf> = Vec::new();
    if !cfg.terminal.font_path.trim().is_empty() {
        candidates.push(cfg.terminal.font_path.trim().into());
    }
    for f in ["CascadiaMono.ttf", "CascadiaCode.ttf", "consola.ttf", "lucon.ttf"] {
        candidates.push(fonts_dir.join(f));
    }

    for path in candidates {
        if let Ok(bytes) = std::fs::read(&path) {
            fonts.font_data.insert("term".into(), Arc::new(FontData::from_owned(bytes)));
            fonts.families.entry(FontFamily::Monospace).or_default().insert(0, "term".into());
            break;
        }
    }
    // Fallbacks for symbols, box drawing and CJK.
    for (name, file) in [("seguisym", "seguisym.ttf"), ("msgothic", "msgothic.ttc")] {
        if let Ok(bytes) = std::fs::read(fonts_dir.join(file)) {
            fonts.font_data.insert(name.into(), Arc::new(FontData::from_owned(bytes)));
            fonts.families.entry(FontFamily::Monospace).or_default().push(name.into());
            fonts.families.entry(FontFamily::Proportional).or_default().push(name.into());
        }
    }
    ctx.set_fonts(fonts);
}

impl App {
    fn new(cc: &eframe::CreationContext<'_>, cfg: Config, error: Option<String>) -> App {
        let ctx = &cc.egui_ctx;
        load_fonts(ctx, &cfg);
        ctx.options_mut(|o| o.zoom_with_keyboard = false);
        ctx.set_visuals(egui::Visuals::dark());

        let hwnd = {
            use raw_window_handle::{HasWindowHandle, RawWindowHandle};
            cc.window_handle().ok().and_then(|h| match h.as_raw() {
                RawWindowHandle::Win32(w) => Some(w.hwnd.get()),
                _ => None,
            })
        };
        let controller = hwnd.map(|h| Controller::start(h, cfg.window.clone(), ctx.clone()));
        if let (Some(c), Some(h)) = (&controller, config::load_saved_height()) {
            c.shared.set_height(h);
        }

        let (tx, rx) = channel();
        let theme = Theme::from_config(&cfg.colors);
        let font_size = cfg.terminal.font_size;
        let mut app = App {
            theme,
            font_size,
            sessions: Vec::new(),
            active: 0,
            next_id: 1,
            tx,
            rx,
            controller,
            frames: 0,
            was_focused: false,
            error,
            blink_epoch: Instant::now(),
            grid: GridSize { cols: 120, rows: 30 },
            cell_px: (9, 18),
            metrics: Metrics { cell_w: 9.0, cell_h: 18.0, text_dy: 1.0 },
            term_origin: Pos2::ZERO,
            selecting: false,
            mouse_reporting_button: None,
            last_click: None,
            resize_drag: None,
            scroll_acc: 0.0,
            cfg,
        };
        app.update_metrics(ctx);
        app.new_tab(ctx);
        app
    }

    fn font(&self) -> FontId {
        FontId::monospace(self.font_size)
    }

    fn update_metrics(&mut self, ctx: &egui::Context) {
        let font = self.font();
        let (w, h) = ctx.fonts_mut(|f| (f.glyph_width(&font, 'M'), f.row_height(&font)));
        let spacing = self.cfg.terminal.line_spacing;
        let ppp = ctx.pixels_per_point();
        // Snap cells to whole physical pixels so the grid stays crisp.
        let cell_w = (w * ppp).round().max(1.0) / ppp;
        let cell_h = ((h + spacing) * ppp).round().max(1.0) / ppp;
        self.metrics = Metrics { cell_w, cell_h, text_dy: (cell_h - h) / 2.0 };
        self.cell_px = ((cell_w * ppp) as u16, (cell_h * ppp) as u16);
    }

    fn new_tab(&mut self, ctx: &egui::Context) {
        let id = self.next_id;
        self.next_id += 1;
        match Session::spawn(id, &self.cfg, self.grid, self.cell_px, self.tx.clone(), ctx.clone()) {
            Ok(s) => {
                self.sessions.push(s);
                self.active = self.sessions.len() - 1;
            }
            Err(e) => self.error = Some(format!("Failed to start shell: {e}")),
        }
    }

    fn close_tab(&mut self, idx: usize, ctx: &egui::Context) {
        if idx >= self.sessions.len() {
            return;
        }
        self.sessions.remove(idx);
        if self.sessions.is_empty() {
            // Windows closed our shells because it is shutting down: quit instead of starting a
            // new shell, which would fail and show a "powershell.exe - Application Error" popup.
            if window::system_shutting_down() {
                window::debug_log("last shell ended during shutdown: quitting");
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                self.active = 0;
                return;
            }
            // Like ddterm: closing the last tab hides the terminal and starts a fresh shell.
            self.new_tab(ctx);
            if let Some(c) = &self.controller {
                c.hide();
            }
        }
        if self.active >= self.sessions.len() {
            self.active = self.sessions.len().saturating_sub(1);
        } else if idx < self.active {
            self.active -= 1;
        }
    }

    fn session(&self) -> Option<&Session> {
        self.sessions.get(self.active)
    }

    fn process_term_events(&mut self, ctx: &egui::Context) {
        let mut to_close = Vec::new();
        while let Ok((id, ev)) = self.rx.try_recv() {
            let Some(idx) = self.sessions.iter().position(|s| s.id == id) else { continue };
            let theme = &self.theme;
            let s = &mut self.sessions[idx];
            match ev {
                TermEvent::Title(t) => s.title = clean_title(&t),
                TermEvent::ResetTitle => s.title = "shell".into(),
                TermEvent::PtyWrite(text) => s.write(text.into_bytes()),
                TermEvent::ClipboardStore(_, text) => ctx.copy_text(text),
                TermEvent::ClipboardLoad(_, fmt) => {
                    if let Some(text) = window::clipboard_text() {
                        s.write(fmt(&text).into_bytes());
                    }
                }
                TermEvent::ColorRequest(index, fmt) => {
                    let color = s.term.lock().colors()[index].unwrap_or_else(|| {
                        let c = match index {
                            256 => theme.fg,
                            257 => theme.bg,
                            258 => theme.cursor,
                            i if i < 16 => theme.ansi[i],
                            _ => theme.fg,
                        };
                        Rgb { r: c.r(), g: c.g(), b: c.b() }
                    });
                    s.write(fmt(color).into_bytes());
                }
                TermEvent::TextAreaSizeRequest(fmt) => {
                    let ws = WindowSize {
                        num_lines: s.size.rows as u16,
                        num_cols: s.size.cols as u16,
                        cell_width: s.cell_px.0,
                        cell_height: s.cell_px.1,
                    };
                    s.write(fmt(ws).into_bytes());
                }
                TermEvent::Exit | TermEvent::ChildExit(_) => {
                    if !s.exited {
                        s.exited = true;
                        to_close.push(id);
                    }
                }
                _ => {}
            }
        }
        for id in to_close {
            if let Some(idx) = self.sessions.iter().position(|s| s.id == id) {
                self.close_tab(idx, ctx);
            }
        }
    }

    fn copy_selection(&self, ctx: &egui::Context) -> bool {
        if let Some(s) = self.session() {
            if let Some(text) = s.term.lock().selection_to_string() {
                if !text.is_empty() {
                    ctx.copy_text(text);
                    return true;
                }
            }
        }
        false
    }

    fn paste_clipboard(&self) {
        if let (Some(s), Some(text)) = (self.session(), window::clipboard_text()) {
            s.paste(&text);
        }
    }

    fn has_selection(&self) -> bool {
        self.session()
            .is_some_and(|s| s.term.lock().selection.as_ref().is_some_and(|sel| !sel.is_empty()))
    }

    fn clear_selection(&self) {
        if let Some(s) = self.session() {
            s.term.lock().selection = None;
        }
    }

    fn scroll(&self, scroll: Scroll) {
        if let Some(s) = self.session() {
            s.term.lock().scroll_display(scroll);
        }
    }

    fn zoom(&mut self, ctx: &egui::Context, size: f32) {
        self.font_size = size.clamp(6.0, 72.0);
        self.update_metrics(ctx);
    }

    /// Application shortcuts. Returns true if the key was consumed.
    fn handle_shortcut(&mut self, ctx: &egui::Context, key: Key, m: Modifiers) -> bool {
        let ctrl_shift = m.ctrl && m.shift && !m.alt;
        let ctrl_only = m.ctrl && !m.shift && !m.alt;
        let n = self.sessions.len();
        if window::hotkey_matches(&self.cfg.window.hotkey, key, m) {
            if let Some(c) = &self.controller {
                c.toggle();
            }
            return true;
        }
        match key {
            Key::T if ctrl_shift => self.new_tab(ctx),
            Key::W if ctrl_shift => {
                let a = self.active;
                self.close_tab(a, ctx);
            }
            Key::Q if ctrl_shift => ctx.send_viewport_cmd(egui::ViewportCommand::Close),
            Key::Comma if ctrl_shift => open_config(),
            Key::Tab if m.ctrl && n > 0 => {
                self.active = if m.shift { (self.active + n - 1) % n } else { (self.active + 1) % n };
            }
            Key::PageDown if ctrl_only && n > 0 => self.active = (self.active + 1) % n,
            Key::PageUp if ctrl_only && n > 0 => self.active = (self.active + n - 1) % n,
            Key::PageUp if m.shift && !m.ctrl => self.scroll(Scroll::PageUp),
            Key::PageDown if m.shift && !m.ctrl => self.scroll(Scroll::PageDown),
            Key::Home if m.shift && !m.ctrl => self.scroll(Scroll::Top),
            Key::End if m.shift && !m.ctrl => self.scroll(Scroll::Bottom),
            Key::ArrowUp if ctrl_shift => self.scroll(Scroll::Delta(1)),
            Key::ArrowDown if ctrl_shift => self.scroll(Scroll::Delta(-1)),
            Key::Enter if ctrl_shift => {
                if let Some(c) = &self.controller {
                    let max = !c.shared.maximized.load(Ordering::Relaxed);
                    c.shared.maximized.store(max, Ordering::Relaxed);
                    c.relayout();
                }
            }
            Key::C if ctrl_shift => {
                self.copy_selection(ctx);
            }
            Key::C if ctrl_only && self.has_selection() => {
                // Windows Terminal style: Ctrl+C copies when there is a selection, otherwise sends ^C.
                self.copy_selection(ctx);
                self.clear_selection();
            }
            Key::V if ctrl_shift || ctrl_only => self.paste_clipboard(),
            Key::Insert if m.shift && !m.ctrl => self.paste_clipboard(),
            Key::Insert if ctrl_only => {
                self.copy_selection(ctx);
            }
            Key::Equals | Key::Plus if m.ctrl => {
                let s = self.font_size + 1.0;
                self.zoom(ctx, s);
            }
            Key::Minus if m.ctrl && !m.shift => {
                let s = self.font_size - 1.0;
                self.zoom(ctx, s);
            }
            Key::Num0 if ctrl_only => {
                let s = self.cfg.terminal.font_size;
                self.zoom(ctx, s);
            }
            k if m.alt && !m.ctrl && !m.shift => {
                let idx = match k {
                    Key::Num1 => 0,
                    Key::Num2 => 1,
                    Key::Num3 => 2,
                    Key::Num4 => 3,
                    Key::Num5 => 4,
                    Key::Num6 => 5,
                    Key::Num7 => 6,
                    Key::Num8 => 7,
                    Key::Num9 => n.saturating_sub(1),
                    _ => return false,
                };
                if idx < n {
                    self.active = idx;
                }
            }
            _ => return false,
        }
        true
    }

    fn handle_keyboard(&mut self, ctx: &egui::Context, events: &[Event]) {
        for ev in events {
            match ev {
                Event::Key { key, pressed: true, modifiers, .. } => {
                    self.blink_epoch = Instant::now();
                    if self.handle_shortcut(ctx, *key, *modifiers) {
                        continue;
                    }
                    let Some(s) = self.session() else { continue };
                    let app_cursor = s.term.lock().mode().contains(TermMode::APP_CURSOR);
                    if let Some(bytes) = input::key_to_bytes(*key, modifiers, app_cursor) {
                        s.write_user_input(bytes);
                    }
                }
                Event::Text(text) => {
                    let Some(s) = self.session() else { continue };
                    let m = ctx.input(|i| i.modifiers);
                    let mut bytes = Vec::with_capacity(text.len() + 1);
                    // Alt+char → ESC prefix (but not AltGr, which Windows reports as Ctrl+Alt).
                    if m.alt && !m.ctrl {
                        bytes.push(0x1b);
                    }
                    bytes.extend_from_slice(text.as_bytes());
                    s.write_user_input(bytes);
                }
                Event::Ime(egui::ImeEvent::Commit(text)) => {
                    if let Some(s) = self.session() {
                        s.write_user_input(text.clone().into_bytes());
                    }
                }
                Event::Paste(text) => {
                    if let Some(s) = self.session() {
                        s.paste(text);
                    }
                }
                _ => {}
            }
        }
    }

    /// Map a screen position to (viewport row, column, side).
    fn cell_at(&self, pos: Pos2) -> (usize, usize, Side) {
        let m = self.metrics;
        let x = ((pos.x - self.term_origin.x) / m.cell_w).max(0.0);
        let y = ((pos.y - self.term_origin.y) / m.cell_h).max(0.0);
        let col = (x as usize).min(self.grid.cols.saturating_sub(1));
        let row = (y as usize).min(self.grid.rows.saturating_sub(1));
        let side = if x.fract() < 0.5 { Side::Left } else { Side::Right };
        (row, col, side)
    }

    fn send_mouse_report(&self, button: u8, pressed: bool, row: usize, col: usize, m: Modifiers) {
        let Some(s) = self.session() else { return };
        let mode = *s.term.lock().mode();
        let mods = (m.shift as u8) * 4 + (m.alt as u8) * 8 + (m.ctrl as u8) * 16;
        let b = button + mods;
        if mode.contains(TermMode::SGR_MOUSE) {
            let c = if pressed { 'M' } else { 'm' };
            s.write(format!("\x1b[<{b};{};{}{c}", col + 1, row + 1).into_bytes());
        } else if col < 223 && row < 223 {
            let b = if pressed { b } else { 3 + mods };
            s.write(vec![0x1b, b'[', b'M', 32 + b, 33 + col as u8, 33 + row as u8]);
        }
    }

    fn handle_mouse(&mut self, ctx: &egui::Context, resp: &egui::Response, events: &[Event]) {
        let Some(s) = self.session() else { return };
        let (mode, display_offset) = {
            let t = s.term.lock();
            (*t.mode(), t.grid().display_offset() as i32)
        };
        let reporting = mode.intersects(TermMode::MOUSE_MODE);
        let to_point = |row: usize, col: usize| Point::new(Line(row as i32 - display_offset), Column(col));

        for ev in events {
            match ev {
                Event::MouseWheel { unit, delta, modifiers, .. } => {
                    if !resp.contains_pointer() {
                        continue;
                    }
                    if modifiers.ctrl {
                        let s = self.font_size + delta.y.signum();
                        self.zoom(ctx, s);
                        continue;
                    }
                    let lines = match unit {
                        MouseWheelUnit::Line => delta.y * self.cfg.terminal.scroll_multiplier,
                        MouseWheelUnit::Point => delta.y / self.metrics.cell_h,
                        MouseWheelUnit::Page => delta.y * self.grid.rows as f32,
                    };
                    self.scroll_acc += lines;
                    let whole = self.scroll_acc.trunc() as i32;
                    self.scroll_acc -= whole as f32;
                    if whole == 0 {
                        continue;
                    }
                    let Some(s) = self.session() else { continue };
                    if reporting && !modifiers.shift {
                        if let Some(pos) = ctx.pointer_latest_pos() {
                            let (row, col, _) = self.cell_at(pos);
                            let button = if whole > 0 { 64 } else { 65 };
                            for _ in 0..whole.unsigned_abs() {
                                self.send_mouse_report(button, true, row, col, *modifiers);
                            }
                        }
                    } else if mode.contains(TermMode::ALT_SCREEN) && mode.contains(TermMode::ALTERNATE_SCROLL) {
                        let seq: &[u8] = match (whole > 0, mode.contains(TermMode::APP_CURSOR)) {
                            (true, true) => b"\x1bOA",
                            (true, false) => b"\x1b[A",
                            (false, true) => b"\x1bOB",
                            (false, false) => b"\x1b[B",
                        };
                        let mut bytes = Vec::new();
                        for _ in 0..whole.unsigned_abs() {
                            bytes.extend_from_slice(seq);
                        }
                        s.write(bytes);
                    } else {
                        s.term.lock().scroll_display(Scroll::Delta(whole));
                    }
                }
                Event::PointerButton { pos, button, pressed, modifiers } => {
                    let inside = resp.rect.contains(*pos);
                    let (row, col, side) = self.cell_at(*pos);
                    let btn_code = match button {
                        PointerButton::Primary => 0,
                        PointerButton::Middle => 1,
                        PointerButton::Secondary => 2,
                        _ => continue,
                    };

                    // Forward to the application (vim, htop, ...) unless Shift is held.
                    if reporting && !modifiers.shift {
                        if *pressed && inside {
                            self.mouse_reporting_button = Some(btn_code);
                            self.send_mouse_report(btn_code, true, row, col, *modifiers);
                        } else if !*pressed && self.mouse_reporting_button == Some(btn_code) {
                            self.mouse_reporting_button = None;
                            self.send_mouse_report(btn_code, false, row, col, *modifiers);
                        }
                        continue;
                    }

                    match (button, *pressed) {
                        (PointerButton::Primary, true) if inside => {
                            let now = Instant::now();
                            let count = match &self.last_click {
                                Some(c) if now - c.at < Duration::from_millis(450) && c.cell == (row, col) => {
                                    c.count % 3 + 1
                                }
                                _ => 1,
                            };
                            self.last_click = Some(ClickState { at: now, cell: (row, col), count });
                            let ty = match count {
                                2 => SelectionType::Semantic,
                                3 => SelectionType::Lines,
                                _ if modifiers.alt => SelectionType::Block,
                                _ => SelectionType::Simple,
                            };
                            let Some(s) = self.session() else { continue };
                            let mut sel = Selection::new(ty, to_point(row, col), side);
                            if count > 1 {
                                sel.update(to_point(row, col), side);
                            }
                            s.term.lock().selection = Some(sel);
                            self.selecting = true;
                        }
                        (PointerButton::Primary, false) => {
                            if self.selecting {
                                self.selecting = false;
                                if self.cfg.terminal.copy_on_select {
                                    self.copy_selection(ctx);
                                }
                            }
                        }
                        (PointerButton::Secondary, true) if inside => {
                            if self.has_selection() {
                                self.copy_selection(ctx);
                                self.clear_selection();
                            } else {
                                self.paste_clipboard();
                            }
                        }
                        (PointerButton::Middle, true) if inside => self.paste_clipboard(),
                        _ => {}
                    }
                }
                Event::PointerMoved(pos) => {
                    if self.selecting {
                        let (row, col, side) = self.cell_at(*pos);
                        if let Some(s) = self.session() {
                            let mut term = s.term.lock();
                            if let Some(sel) = term.selection.as_mut() {
                                sel.update(to_point(row, col), side);
                            }
                        }
                    } else if let Some(b) = self.mouse_reporting_button {
                        if mode.intersects(TermMode::MOUSE_DRAG | TermMode::MOUSE_MOTION) {
                            let (row, col, _) = self.cell_at(*pos);
                            let m = ctx.input(|i| i.modifiers);
                            self.send_mouse_report(b + 32, true, row, col, m);
                        }
                    }
                }
                _ => {}
            }
        }
    }

    fn draw_tab_bar(&mut self, ui: &mut egui::Ui, rect: Rect) {
        let ctx = ui.ctx().clone();
        let painter = ui.painter_at(rect);
        let alpha = 255u8; // opacity is applied to the whole window by window.rs
        let bar = self.theme.tab_bar;
        painter.rect_filled(rect, 0.0, Color32::from_rgba_unmultiplied(bar.r(), bar.g(), bar.b(), alpha));

        let font = FontId::proportional(13.0);
        let n = self.sessions.len();
        let right_w = 260.0;
        let avail = (rect.width() - right_w - 36.0).max(80.0);
        let tab_w = (avail / n.max(1) as f32).clamp(60.0, 220.0);
        let mut x = rect.min.x + 4.0;
        let mut clicked: Option<usize> = None;
        let mut close: Option<usize> = None;

        for i in 0..n {
            let r = Rect::from_min_size(pos2(x, rect.min.y + 3.0), vec2(tab_w - 4.0, rect.height() - 6.0));
            let resp = ui.interact(r, Id::unique(("tab", i)), Sense::click());
            let active = i == self.active;
            let bg = if active {
                self.theme.tab_active
            } else if resp.hovered() {
                self.theme.tab_active.gamma_multiply(0.6)
            } else {
                Color32::TRANSPARENT
            };
            painter.rect_filled(r, 5.0, bg);
            if active {
                painter.rect_filled(
                    Rect::from_min_size(pos2(r.min.x + 6.0, r.max.y - 2.0), vec2(r.width() - 12.0, 2.0)),
                    1.0,
                    self.theme.accent,
                );
            }
            // Close button.
            let cr = Rect::from_center_size(pos2(r.max.x - 12.0, r.center().y), vec2(16.0, 16.0));
            let cresp = ui.interact(cr, Id::unique(("tabclose", i)), Sense::click());
            if resp.hovered() || cresp.hovered() || active {
                let c = if cresp.hovered() { self.theme.fg } else { self.theme.fg.gamma_multiply(0.5) };
                painter.text(cr.center(), Align2::CENTER_CENTER, "×", FontId::proportional(15.0), c);
            }
            let title = format!("{}  {}", i + 1, self.sessions[i].title);
            let max_chars = ((r.width() - 34.0) / 7.0).max(3.0) as usize;
            let title = if title.chars().count() > max_chars {
                let t: String = title.chars().take(max_chars.saturating_sub(1)).collect();
                format!("{t}…")
            } else {
                title
            };
            let tc = if active { self.theme.fg } else { self.theme.fg.gamma_multiply(0.6) };
            painter.text(pos2(r.min.x + 10.0, r.center().y), Align2::LEFT_CENTER, title, font.clone(), tc);

            if cresp.clicked() || resp.middle_clicked() {
                close = Some(i);
            } else if resp.clicked() {
                clicked = Some(i);
            }
            x += tab_w;
        }

        // New-tab button.
        let pr = Rect::from_min_size(pos2(x, rect.min.y + 3.0), vec2(26.0, rect.height() - 6.0));
        let presp = ui.interact(pr, Id::unique("newtab"), Sense::click()).on_hover_text("New tab (Ctrl+Shift+T)");
        if presp.hovered() {
            painter.rect_filled(pr, 5.0, self.theme.tab_active);
        }
        painter.text(pr.center(), Align2::CENTER_CENTER, "+", FontId::proportional(18.0), self.theme.fg);

        // Right side: status + settings.
        let gear = Rect::from_min_size(pos2(rect.max.x - 30.0, rect.min.y + 3.0), vec2(26.0, rect.height() - 6.0));
        let gresp = ui
            .interact(gear, Id::unique("settings"), Sense::click())
            .on_hover_text("Open config.toml (Ctrl+Shift+,)");
        if gresp.hovered() {
            painter.rect_filled(gear, 5.0, self.theme.tab_active);
        }
        painter.text(gear.center(), Align2::CENTER_CENTER, "⚙", FontId::proportional(15.0), self.theme.fg);

        let hotkey_ok = self.controller.as_ref().is_some_and(|c| c.shared.hotkey_ok.load(Ordering::Relaxed));
        let (status, color) = if let Some(e) = &self.error {
            (e.clone(), Color32::from_rgb(0xe0, 0x6c, 0x75))
        } else if !hotkey_ok && self.frames > 5 {
            (
                format!("Hotkey {} unavailable (in use?)", self.cfg.window.hotkey),
                Color32::from_rgb(0xe5, 0xc0, 0x7b),
            )
        } else {
            (format!("{} to toggle", self.cfg.window.hotkey), self.theme.fg.gamma_multiply(0.4))
        };
        painter.text(
            pos2(gear.min.x - 8.0, rect.center().y),
            Align2::RIGHT_CENTER,
            status,
            FontId::proportional(12.0),
            color,
        );

        if gresp.clicked() {
            open_config();
        }
        if presp.clicked() {
            self.new_tab(&ctx);
        }
        if let Some(i) = close {
            self.close_tab(i, &ctx);
        } else if let Some(i) = clicked {
            self.active = i;
        }
    }

    fn draw_resize_handle(&mut self, ui: &mut egui::Ui, rect: Rect, full: Rect) {
        let resp = ui.interact(rect, Id::unique("resize-handle"), Sense::drag());
        if resp.hovered() || resp.dragged() {
            ui.ctx().set_cursor_icon(CursorIcon::ResizeVertical);
            ui.painter().rect_filled(rect, 0.0, self.theme.accent.gamma_multiply(0.6));
        }
        let Some(c) = &self.controller else { return };
        if resp.drag_started() {
            self.resize_drag = Some(c.shared.height());
            c.shared.maximized.store(false, Ordering::Relaxed);
        }
        if let Some(start_h) = self.resize_drag {
            if resp.dragged() {
                // Convert the total drag distance (points) into a fraction of the monitor height.
                let total = resp.total_drag_delta().unwrap_or_default().y;
                let from_top = !self.cfg.window.position.eq_ignore_ascii_case("bottom");
                let sign = if from_top { 1.0 } else { -1.0 };
                let per_point = c.shared.height() / full.height().max(1.0);
                let new_h = (start_h + sign * total * per_point).clamp(0.15, 1.0);
                if (new_h - c.shared.height()).abs() > 0.002 {
                    c.shared.set_height(new_h);
                    c.relayout();
                }
            }
            if resp.drag_stopped() {
                self.resize_drag = None;
                config::save_height(c.shared.height());
            }
        }
    }
}

/// Shells often set the title to their full executable path; show just the program name.
fn clean_title(t: &str) -> String {
    let t = t.trim();
    if t.contains('\\') && t.to_ascii_lowercase().ends_with(".exe") {
        let base = t.rsplit('\\').next().unwrap_or(t);
        return base[..base.len() - 4].to_string();
    }
    if t.is_empty() { "shell".into() } else { t.to_string() }
}

fn open_config() {
    let path = config::config_path();
    let _ = std::process::Command::new("notepad.exe").arg(path).spawn();
}

impl eframe::App for App {
    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        [0.0, 0.0, 0.0, 0.0]
    }

    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.frames += 1;
        if self.frames == 3 {
            if let Some(c) = &self.controller {
                c.startup();
            }
        }
        self.process_term_events(ctx);

        // Hide when focus moves to another window (ddterm's "hide when focus is lost").
        let focused = ctx.input(|i| i.focused);
        if let Some(c) = &self.controller {
            if self.was_focused
                && !focused
                && self.cfg.window.hide_on_focus_loss
                && c.is_visible()
                && !c.is_animating()
                && !c.shared.recently_shown()
                && self.resize_drag.is_none()
            {
                c.hide();
            }
        }
        if focused != self.was_focused {
            self.blink_epoch = Instant::now();
        }
        self.was_focused = focused;
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        let full = ctx.content_rect();
        if std::env::var_os("DROPTERM_DEBUG").is_some() {
            let line = format!(
                "frame={} content={:?} ppp={} viewport_inner={:?}\n",
                self.frames,
                full,
                ctx.pixels_per_point(),
                ctx.input(|i| i.viewport().inner_rect)
            );
            let p = std::env::temp_dir().join("dropterm-debug.log");
            if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(p) {
                use std::io::Write;
                let _ = f.write_all(line.as_bytes());
            }
        }
        let from_top = !self.cfg.window.position.eq_ignore_ascii_case("bottom");
        let show_tabs = self.cfg.window.always_show_tabs || self.sessions.len() > 1;

        // Background.
        let alpha = 255u8; // opacity is applied to the whole window by window.rs
        let bg = self.theme.bg;
        ui.painter()
            .rect_filled(full, 0.0, Color32::from_rgba_unmultiplied(bg.r(), bg.g(), bg.b(), alpha));

        // Layout: [terminal][tabs][handle] when dropping from the top; mirrored for bottom.
        let mut area = full;
        let handle_rect;
        if from_top {
            handle_rect = Rect::from_min_max(pos2(full.min.x, full.max.y - HANDLE_H), full.max);
            area.max.y -= HANDLE_H;
        } else {
            handle_rect = Rect::from_min_max(full.min, pos2(full.max.x, full.min.y + HANDLE_H));
            area.min.y += HANDLE_H;
        }
        let tab_rect = if show_tabs {
            let r = Rect::from_min_max(pos2(area.min.x, area.max.y - TAB_BAR_H), area.max);
            area.max.y -= TAB_BAR_H;
            Some(r)
        } else {
            None
        };

        let pad = self.cfg.terminal.padding;
        let term_rect = area.shrink(pad);

        // Grid size follows the window size (and DPI changes).
        let ppp = ctx.pixels_per_point();
        if (self.cell_px.0 as f32 - self.metrics.cell_w * ppp).abs() > 0.5 {
            self.update_metrics(&ctx);
        }
        let cols = ((term_rect.width() / self.metrics.cell_w).floor() as usize).max(2);
        let rows = ((term_rect.height() / self.metrics.cell_h).floor() as usize).max(1);
        self.grid = GridSize { cols, rows };
        self.term_origin = term_rect.min;
        let (grid, cell_px) = (self.grid, self.cell_px);
        for s in &mut self.sessions {
            s.resize(grid, cell_px);
        }

        // Input.
        let resp = ui.interact(term_rect.expand(pad), Id::unique("terminal"), Sense::click_and_drag());
        if resp.hovered() {
            ctx.set_cursor_icon(CursorIcon::Text);
        }
        let events = ctx.input(|i| i.events.clone());
        let focused = ctx.input(|i| i.focused);
        if focused {
            self.handle_keyboard(&ctx, &events);
        }
        self.handle_mouse(&ctx, &resp, &events);

        // Cursor blink.
        let blink = self.cfg.terminal.cursor_blink;
        let since = self.blink_epoch.elapsed().as_millis() as u64;
        let cursor_on = !blink || !focused || (since / 530) % 2 == 0;
        if blink && focused {
            let next = 530 - since % 530;
            ctx.request_repaint_after(Duration::from_millis(next));
        }

        // Terminal content.
        if let Some(s) = self.sessions.get(self.active) {
            let term = s.term.lock();
            let font = self.font();
            let params = DrawParams {
                origin: term_rect.min,
                metrics: self.metrics,
                font: &font,
                theme: &self.theme,
                bg_alpha: alpha,
                focused,
                cursor_on,
            };
            render::draw_terminal(&ui.painter_at(area), &term, &params);

            // Scrollback indicator.
            let offset = term.grid().display_offset();
            if offset > 0 {
                let text = format!("↑ {offset} lines (Shift+End)");
                ui.painter().text(
                    pos2(term_rect.max.x - 4.0, term_rect.min.y + 2.0),
                    Align2::RIGHT_TOP,
                    text,
                    FontId::proportional(12.0),
                    self.theme.accent,
                );
            }
        }

        if let Some(r) = tab_rect {
            self.draw_tab_bar(ui, r);
        }
        self.draw_resize_handle(ui, handle_rect, full);
    }
}

fn already_running() -> bool {
    use windows_sys::Win32::Foundation::{ERROR_ALREADY_EXISTS, GetLastError};
    use windows_sys::Win32::System::Threading::CreateMutexW;
    let name: Vec<u16> = "Local\\dropterm-single-instance\0".encode_utf16().collect();
    unsafe {
        let h = CreateMutexW(std::ptr::null(), 0, name.as_ptr());
        // The handle is intentionally never closed: it must live as long as the process.
        !h.is_null() && GetLastError() == ERROR_ALREADY_EXISTS
    }
}

fn main() -> eframe::Result<()> {
    if already_running() {
        return Ok(());
    }
    let (mut cfg, error) = Config::load();
    // `--background` (used by the sign-in start): wait hidden for the hotkey instead of dropping down over the desktop.
    if std::env::args().any(|a| a == "--background") {
        cfg.window.show_on_startup = false;
    }
    alacritty_terminal::tty::setup_env();

    let viewport = egui::ViewportBuilder::default()
        .with_title("dropterm")
        .with_decorations(false)
        .with_transparent(false)
        .with_always_on_top()
        .with_taskbar(false)
        .with_resizable(false)
        .with_inner_size([1200.0, 480.0])
        .with_position([-20000.0, -20000.0]);

    let options = eframe::NativeOptions {
        viewport,
        renderer: eframe::Renderer::Glow,
        clipboard_shortcuts: false,
        ..Default::default()
    };

    eframe::run_native(
        "dropterm",
        options,
        Box::new(move |cc| Ok(Box::new(App::new(cc, cfg, error)))),
    )
}
