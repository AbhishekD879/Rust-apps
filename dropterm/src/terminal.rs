//! One terminal session: a ConPTY child process + an alacritty_terminal `Term`.

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::mpsc::Sender;

use alacritty_terminal::event::{Event, EventListener, WindowSize};
use alacritty_terminal::event_loop::{EventLoop, EventLoopSender, Msg};
use alacritty_terminal::grid::{Dimensions, Scroll};
use alacritty_terminal::sync::FairMutex;
use alacritty_terminal::term::{self, Term};
use alacritty_terminal::tty;
use alacritty_terminal::vte::ansi::{CursorShape, CursorStyle};

use crate::config::Config;

/// Events from a session's PTY thread to the UI thread, tagged with the session id.
pub type SessionEvent = (u64, Event);

#[derive(Clone)]
pub struct EventProxy {
    id: u64,
    tx: Sender<SessionEvent>,
    ctx: eframe::egui::Context,
}

impl EventListener for EventProxy {
    fn send_event(&self, event: Event) {
        let _ = self.tx.send((self.id, event));
        self.ctx.request_repaint();
    }
}

/// Grid dimensions in cells.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GridSize {
    pub cols: usize,
    pub rows: usize,
}

impl Dimensions for GridSize {
    fn total_lines(&self) -> usize {
        self.rows
    }
    fn screen_lines(&self) -> usize {
        self.rows
    }
    fn columns(&self) -> usize {
        self.cols
    }
}

pub struct Session {
    pub id: u64,
    pub term: Arc<FairMutex<Term<EventProxy>>>,
    sender: EventLoopSender,
    pub title: String,
    pub size: GridSize,
    pub cell_px: (u16, u16),
    pub exited: bool,
}

impl Session {
    pub fn spawn(
        id: u64,
        cfg: &Config,
        size: GridSize,
        cell_px: (u16, u16),
        tx: Sender<SessionEvent>,
        ctx: eframe::egui::Context,
    ) -> std::io::Result<Session> {
        let (program, args) = cfg.shell();
        let options = tty::Options {
            shell: Some(tty::Shell::new(program.clone(), args)),
            working_directory: cfg.working_directory(),
            drain_on_exit: false,
            env: HashMap::new(),
            escape_args: true,
        };

        let window_size = WindowSize {
            num_lines: size.rows as u16,
            num_cols: size.cols as u16,
            cell_width: cell_px.0,
            cell_height: cell_px.1,
        };

        let pty = tty::new(&options, window_size, id)?;

        let shape = match cfg.terminal.cursor_style.to_ascii_lowercase().as_str() {
            "beam" | "bar" | "ibeam" => CursorShape::Beam,
            "underline" => CursorShape::Underline,
            _ => CursorShape::Block,
        };
        let term_cfg = term::Config {
            scrolling_history: cfg.terminal.scrollback,
            default_cursor_style: CursorStyle { shape, blinking: cfg.terminal.cursor_blink },
            ..Default::default()
        };

        let proxy = EventProxy { id, tx, ctx };
        let term = Arc::new(FairMutex::new(Term::new(term_cfg, &size, proxy.clone())));

        let event_loop = EventLoop::new(term.clone(), proxy, pty, false, false)?;
        let sender = event_loop.channel();
        event_loop.spawn();

        let title = program
            .rsplit(['\\', '/'])
            .next()
            .unwrap_or(&program)
            .trim_end_matches(".exe")
            .to_string();

        Ok(Session { id, term, sender, title, size, cell_px, exited: false })
    }

    /// Send raw bytes to the shell.
    pub fn write(&self, bytes: impl Into<Cow<'static, [u8]>>) {
        let _ = self.sender.send(Msg::Input(bytes.into()));
    }

    /// Typing snaps the view back to the bottom and clears any selection, like most terminals.
    pub fn write_user_input(&self, bytes: impl Into<Cow<'static, [u8]>>) {
        {
            let mut term = self.term.lock();
            term.scroll_display(Scroll::Bottom);
            term.selection = None;
        }
        self.write(bytes);
    }

    pub fn resize(&mut self, size: GridSize, cell_px: (u16, u16)) {
        if size == self.size && cell_px == self.cell_px {
            return;
        }
        self.size = size;
        self.cell_px = cell_px;
        self.term.lock().resize(size);
        let _ = self.sender.send(Msg::Resize(WindowSize {
            num_lines: size.rows as u16,
            num_cols: size.cols as u16,
            cell_width: cell_px.0,
            cell_height: cell_px.1,
        }));
    }

    pub fn paste(&self, text: &str) {
        let bracketed = self.term.lock().mode().contains(term::TermMode::BRACKETED_PASTE);
        // Normalise newlines to CR, which is what a real keyboard Enter sends.
        let text = text.replace("\r\n", "\r").replace('\n', "\r");
        if bracketed {
            // Strip any embedded paste terminators so pasted text can't escape the bracket.
            let clean = text.replace("\x1b[201~", "");
            self.write_user_input(format!("\x1b[200~{clean}\x1b[201~").into_bytes());
        } else {
            self.write_user_input(text.into_bytes());
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.sender.send(Msg::Shutdown);
    }
}
