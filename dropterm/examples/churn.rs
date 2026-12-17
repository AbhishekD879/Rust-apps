//! Leak check for the terminal back end alone (no window): opens and closes shells the way tabs do, and prints this
//! process's private memory as it goes. `cargo run --release --example churn`
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use alacritty_terminal::event::{Event, EventListener, WindowSize};
use alacritty_terminal::event_loop::{EventLoop, Msg};
use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::sync::FairMutex;
use alacritty_terminal::term::{self, Term};
use alacritty_terminal::tty;

#[derive(Clone)]
struct Quiet;
impl EventListener for Quiet {
    fn send_event(&self, _: Event) {}
}

struct Size;
impl Dimensions for Size {
    fn total_lines(&self) -> usize {
        26
    }
    fn screen_lines(&self) -> usize {
        26
    }
    fn columns(&self) -> usize {
        210
    }
}

#[repr(C)]
#[derive(Default)]
struct Counters {
    cb: u32,
    page_faults: u32,
    peak_ws: usize,
    ws: usize,
    q1: usize,
    q2: usize,
    q3: usize,
    q4: usize,
    pagefile: usize,
    peak_pagefile: usize,
    private: usize,
}
#[link(name = "kernel32")]
unsafe extern "system" {
    fn K32GetProcessMemoryInfo(process: isize, counters: *mut Counters, cb: u32) -> i32;
    fn GetCurrentProcess() -> isize;
}
fn private_mb() -> f64 {
    let mut c = Counters { cb: std::mem::size_of::<Counters>() as u32, ..Default::default() };
    unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut c, c.cb) };
    c.private as f64 / 1_048_576.0
}

fn main() {
    tty::setup_env();
    let only_pty = std::env::args().any(|a| a == "--pty-only");
    let pwsh = std::env::args().any(|a| a == "--pwsh");
    let (n, wait) = if pwsh { (60, 1200) } else { (150, 150) };
    for i in 0..=n {
        let shell = if pwsh {
            tty::Shell::new("powershell.exe".into(), vec![])
        } else {
            tty::Shell::new("cmd.exe".into(), vec!["/k".into(), "echo hello".into()])
        };
        let options = tty::Options {
            shell: Some(shell),
            working_directory: None,
            drain_on_exit: false,
            env: HashMap::new(),
            escape_args: true,
        };
        let ws = WindowSize { num_lines: 26, num_cols: 210, cell_width: 9, cell_height: 18 };
        let pty = tty::new(&options, ws, i).unwrap();
        if only_pty {
            std::thread::sleep(Duration::from_millis(150));
            drop(pty);
        } else {
            let cfg = term::Config { scrolling_history: 10_000, ..Default::default() };
            let term = Arc::new(FairMutex::new(Term::new(cfg, &Size, Quiet)));
            let el = EventLoop::new(term.clone(), Quiet, pty, false, false).unwrap();
            let tx = el.channel();
            let handle = el.spawn();
            std::thread::sleep(Duration::from_millis(wait));
            let _ = tx.send(Msg::Shutdown);
            let _ = handle.join();
            drop(term);
        }
        if i % (n / 6) == 0 {
            println!("{i:>4} shells: {:.1} MB", private_mb());
        }
    }
}

