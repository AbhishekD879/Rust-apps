//! Win32 side of the drop-down behaviour: global hotkey, monitor geometry,
//! slide-in / slide-out animation and focus handling.
//!
//! All of it runs on a dedicated thread with its own Win32 message loop, so the
//! hotkey keeps working while the egui window is hidden. The UI thread talks to
//! it with `PostThreadMessageW`.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::time::Instant;

use windows_sys::Win32::Foundation::{HWND, POINT, RECT};
use windows_sys::Win32::Graphics::Gdi::{
    CreateRectRgn, GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITOR_DEFAULTTOPRIMARY, MONITORINFO,
    MonitorFromPoint, SetWindowRgn,
};
use windows_sys::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT, MOD_WIN, RegisterHotKey, UnregisterHotKey,
};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use crate::config::WindowConfig;

const CMD_TOGGLE: u32 = WM_APP + 1;
const CMD_SHOW: u32 = WM_APP + 2;
const CMD_HIDE: u32 = WM_APP + 3;
const CMD_STARTUP: u32 = WM_APP + 4;
const CMD_RELAYOUT: u32 = WM_APP + 5;
const CMD_QUIT: u32 = WM_APP + 6;

const HOTKEY_ID: i32 = 0xD70;

pub fn debug_log(msg: &str) {
    if std::env::var_os("DROPTERM_DEBUG").is_none() {
        return;
    }
    let p = std::env::temp_dir().join("dropterm-debug.log");
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(p) {
        use std::io::Write;
        let _ = writeln!(f, "[win] {msg}");
    }
}

// State for the low-level keyboard hook fallback (hook procs can't capture context).
static HOOK_VK: AtomicU32 = AtomicU32::new(0);
static HOOK_MODS: AtomicU32 = AtomicU32::new(0);
static HOOK_THREAD: AtomicU32 = AtomicU32::new(0);
static HOOK_KEY_DOWN: AtomicBool = AtomicBool::new(false);
static HOOK_LAST_DOWN: AtomicU32 = AtomicU32::new(0);

fn key_down(vk: u16) -> bool {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
    unsafe { (GetAsyncKeyState(vk as i32) as u16 & 0x8000) != 0 }
}

fn current_mods() -> u32 {
    let mut m = 0;
    if key_down(0x11) {
        m |= MOD_CONTROL;
    }
    if key_down(0x12) {
        m |= MOD_ALT;
    }
    if key_down(0x10) {
        m |= MOD_SHIFT;
    }
    if key_down(0x5B) || key_down(0x5C) {
        m |= MOD_WIN;
    }
    m
}

/// Fallback for keys `RegisterHotKey` refuses (notably F12, which Windows reserves for debuggers).
unsafe extern "system" fn keyboard_hook(code: i32, wparam: usize, lparam: isize) -> isize {
    unsafe {
        if code == HC_ACTION as i32 {
            let kb = &*(lparam as *const KBDLLHOOKSTRUCT);
            if kb.vkCode == HOOK_VK.load(Ordering::Relaxed) {
                let down = wparam == WM_KEYDOWN as usize || wparam == WM_SYSKEYDOWN as usize;
                let up = wparam == WM_KEYUP as usize || wparam == WM_SYSKEYUP as usize;
                if up {
                    // Swallow the release only if we swallowed the press.
                    if HOOK_KEY_DOWN.swap(false, Ordering::Relaxed) {
                        return 1;
                    }
                } else if down && current_mods() == HOOK_MODS.load(Ordering::Relaxed) {
                    // Auto-repeat = another "down" shortly after the last one without a release.
                    let last = HOOK_LAST_DOWN.swap(kb.time, Ordering::Relaxed);
                    let repeat = HOOK_KEY_DOWN.swap(true, Ordering::Relaxed) && kb.time.wrapping_sub(last) < 700;
                    if !repeat {
                        debug_log("hotkey pressed (hook)");
                        PostThreadMessageW(HOOK_THREAD.load(Ordering::Relaxed), CMD_TOGGLE, 0, 0);
                    }
                    return 1;
                }
            }
        }
        CallNextHookEx(std::ptr::null_mut(), code, wparam, lparam)
    }
}

/// Install the low-level keyboard hook on its own message-pumping thread.
fn spawn_hook_thread() -> bool {
    let (tx, rx) = std::sync::mpsc::channel();
    let spawned = std::thread::Builder::new().name("dropterm-hotkey".into()).spawn(move || unsafe {
        use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
        let hook = SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_hook), GetModuleHandleW(std::ptr::null()), 0);
        let _ = tx.send(!hook.is_null());
        if hook.is_null() {
            return;
        }
        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        UnhookWindowsHookEx(hook);
    });
    spawned.is_ok() && rx.recv().unwrap_or(false)
}

#[derive(Default)]
pub struct Shared {
    pub visible: AtomicBool,
    pub animating: AtomicBool,
    pub hotkey_ok: AtomicBool,
    pub maximized: AtomicBool,
    /// Height fraction * 1000.
    height_milli: AtomicU32,
    /// Tick (ms) when the window last finished sliding in.
    shown_at: AtomicU64,
}

fn now_ms() -> u64 {
    use windows_sys::Win32::System::SystemInformation::GetTickCount64;
    unsafe { GetTickCount64() }
}

impl Shared {
    /// True for a short grace period after showing, while focus may still be settling.
    pub fn recently_shown(&self) -> bool {
        now_ms().saturating_sub(self.shown_at.load(Ordering::Relaxed)) < 600
    }
    pub fn height(&self) -> f32 {
        self.height_milli.load(Ordering::Relaxed) as f32 / 1000.0
    }
    pub fn set_height(&self, h: f32) {
        self.height_milli.store((h.clamp(0.1, 1.0) * 1000.0) as u32, Ordering::Relaxed);
    }
}

pub struct Controller {
    thread_id: u32,
    pub shared: Arc<Shared>,
}

impl Controller {
    pub fn start(hwnd: isize, cfg: WindowConfig, ctx: eframe::egui::Context) -> Controller {
        let shared = Arc::new(Shared::default());
        shared.set_height(cfg.height);
        let (tx, rx) = std::sync::mpsc::channel();
        let sh = shared.clone();
        std::thread::Builder::new()
            .name("dropterm-window".into())
            .spawn(move || {
                let mut ctl = WinThread { hwnd: hwnd as HWND, cfg, shared: sh, ctx, prev_fg: std::ptr::null_mut() };
                ctl.run(tx);
            })
            .expect("spawn window thread");
        let thread_id = rx.recv().unwrap_or(0);
        Controller { thread_id, shared }
    }

    fn post(&self, cmd: u32) {
        unsafe {
            PostThreadMessageW(self.thread_id, cmd, 0, 0);
        }
    }

    pub fn toggle(&self) {
        self.post(CMD_TOGGLE)
    }
    pub fn hide(&self) {
        self.post(CMD_HIDE)
    }
    pub fn startup(&self) {
        self.post(CMD_STARTUP)
    }
    pub fn relayout(&self) {
        self.post(CMD_RELAYOUT)
    }
    pub fn is_visible(&self) -> bool {
        self.shared.visible.load(Ordering::Relaxed)
    }
    pub fn is_animating(&self) -> bool {
        self.shared.animating.load(Ordering::Relaxed)
    }
}

impl Drop for Controller {
    fn drop(&mut self) {
        self.post(CMD_QUIT);
    }
}

/// True while Windows is signing out, restarting or shutting down. Windows ends console programs
/// (our shells) first; starting a new one then fails with 0xc0000142 and an error popup.
pub fn system_shutting_down() -> bool {
    unsafe { GetSystemMetrics(SM_SHUTTINGDOWN) != 0 }
}

/// Parse a hotkey string like "Ctrl+Shift+`" or "F12" into (modifiers, virtual key).
pub fn parse_hotkey(s: &str) -> Option<(u32, u32)> {
    let mut mods = 0u32;
    let mut vk = None;
    for part in s.split('+').map(|p| p.trim()).filter(|p| !p.is_empty()) {
        match part.to_ascii_lowercase().as_str() {
            "ctrl" | "control" => mods |= MOD_CONTROL,
            "alt" => mods |= MOD_ALT,
            "shift" => mods |= MOD_SHIFT,
            "win" | "super" | "meta" => mods |= MOD_WIN,
            key => vk = Some(parse_vk(key)?),
        }
    }
    // A bare "+" key (e.g. "Ctrl++") is split away above; support it explicitly.
    if vk.is_none() && s.trim_end().ends_with("++") {
        vk = Some(0xBB);
    }
    Some((mods, vk?))
}

/// Does this egui key event match the configured hotkey? Used when dropterm itself has focus,
/// so toggling works even if the global hook doesn't see the key.
pub fn hotkey_matches(hotkey: &str, key: eframe::egui::Key, m: eframe::egui::Modifiers) -> bool {
    use eframe::egui::Key;
    let Some((mods, vk)) = parse_hotkey(hotkey) else { return false };
    let want = (mods & MOD_CONTROL != 0, mods & MOD_ALT != 0, mods & MOD_SHIFT != 0);
    if want != (m.ctrl, m.alt, m.shift) {
        return false;
    }
    let fkeys = [
        Key::F1, Key::F2, Key::F3, Key::F4, Key::F5, Key::F6, Key::F7, Key::F8, Key::F9, Key::F10,
        Key::F11, Key::F12, Key::F13, Key::F14, Key::F15, Key::F16, Key::F17, Key::F18, Key::F19,
        Key::F20, Key::F21, Key::F22, Key::F23, Key::F24,
    ];
    let key_vk = if let Some(i) = fkeys.iter().position(|k| *k == key) {
        0x70 + i as u32
    } else {
        let name = key.name();
        if name.len() == 1 && name.chars().all(|c| c.is_ascii_alphanumeric()) {
            name.to_ascii_uppercase().chars().next().unwrap() as u32
        } else {
            match key {
                Key::Backtick => 0xC0,
                Key::Space => 0x20,
                Key::Enter => 0x0D,
                Key::Tab => 0x09,
                Key::Escape => 0x1B,
                Key::Insert => 0x2D,
                Key::Home => 0x24,
                Key::End => 0x23,
                Key::PageUp => 0x21,
                Key::PageDown => 0x22,
                _ => return false,
            }
        }
    };
    key_vk == vk
}

fn parse_vk(key: &str) -> Option<u32> {
    if let Some(n) = key.strip_prefix('f').and_then(|n| n.parse::<u32>().ok()) {
        if (1..=24).contains(&n) {
            return Some(0x70 + n - 1);
        }
    }
    if key.len() == 1 {
        let c = key.chars().next()?.to_ascii_uppercase();
        if c.is_ascii_alphanumeric() {
            return Some(c as u32);
        }
        return Some(match c {
            '`' | '~' => 0xC0,
            '-' => 0xBD,
            '=' => 0xBB,
            '[' => 0xDB,
            ']' => 0xDD,
            '\\' => 0xDC,
            ';' => 0xBA,
            '\'' => 0xDE,
            ',' => 0xBC,
            '.' => 0xBE,
            '/' => 0xBF,
            _ => return None,
        });
    }
    Some(match key {
        "space" => 0x20,
        "enter" | "return" => 0x0D,
        "tab" => 0x09,
        "esc" | "escape" => 0x1B,
        "backquote" | "grave" | "tilde" => 0xC0,
        "insert" | "ins" => 0x2D,
        "delete" | "del" => 0x2E,
        "home" => 0x24,
        "end" => 0x23,
        "pageup" | "pgup" => 0x21,
        "pagedown" | "pgdn" => 0x22,
        "pause" => 0x13,
        "scrolllock" => 0x91,
        "capslock" => 0x14,
        "printscreen" | "print" => 0x2C,
        "up" => 0x26,
        "down" => 0x28,
        "left" => 0x25,
        "right" => 0x27,
        _ => return None,
    })
}

struct Geometry {
    x: i32,
    y_shown: i32,
    w: i32,
    h: i32,
    from_top: bool,
    /// Clip during the slide (another monitor is beyond the edge we slide from).
    clip: bool,
}

struct WinThread {
    hwnd: HWND,
    cfg: WindowConfig,
    shared: Arc<Shared>,
    ctx: eframe::egui::Context,
    /// The window that had focus before we dropped down.
    prev_fg: HWND,
}

impl WinThread {
    fn run(&mut self, ready: std::sync::mpsc::Sender<u32>) {
        unsafe {
            let mut msg: MSG = std::mem::zeroed();
            // Force creation of this thread's message queue before anyone posts to it.
            PeekMessageW(&mut msg, std::ptr::null_mut(), WM_USER, WM_USER, PM_NOREMOVE);
            let _ = ready.send(GetCurrentThreadId());

            self.make_tool_window();
            self.style_window();

            match parse_hotkey(&self.cfg.hotkey) {
                Some((mods, vk)) => {
                    // Bare F12 is reserved for debuggers: RegisterHotKey may "succeed" yet never fire.
                    let reserved = vk == 0x7B && mods == 0;
                    let mut ok = !reserved
                        && RegisterHotKey(std::ptr::null_mut(), HOTKEY_ID, mods | MOD_NOREPEAT, vk) != 0;
                    if !ok {
                        // Watch the keyboard directly instead, from a thread that never blocks
                        // (Windows silently drops low-level hooks whose thread is slow to respond).
                        HOOK_VK.store(vk, Ordering::Relaxed);
                        HOOK_MODS.store(mods, Ordering::Relaxed);
                        HOOK_THREAD.store(GetCurrentThreadId(), Ordering::Relaxed);
                        ok = spawn_hook_thread();
                        debug_log(&format!("using keyboard hook for vk={vk:#x} mods={mods:#x}: ok={ok}"));
                    } else {
                        debug_log(&format!("RegisterHotKey vk={vk:#x} mods={mods:#x}: ok={ok}"));
                    }
                    self.shared.hotkey_ok.store(ok, Ordering::Relaxed);
                }
                None => self.shared.hotkey_ok.store(false, Ordering::Relaxed),
            }

            while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
                if msg.message >= WM_APP {
                    debug_log(&format!("cmd {:#x}", msg.message - WM_APP));
                }
                match msg.message {
                    WM_HOTKEY if msg.wParam == HOTKEY_ID as usize => self.toggle(),
                    CMD_TOGGLE => self.toggle(),
                    CMD_SHOW => self.show(),
                    CMD_HIDE => self.hide(),
                    CMD_STARTUP => {
                        // eframe made the window visible after its first frame; take over from here.
                        ShowWindow(self.hwnd, SW_HIDE);
                        self.shared.visible.store(false, Ordering::Relaxed);
                        if self.cfg.show_on_startup {
                            self.show();
                        }
                    }
                    CMD_RELAYOUT => {
                        if self.shared.visible.load(Ordering::Relaxed) {
                            let g = self.geometry();
                            SetWindowPos(self.hwnd, HWND_TOPMOST, g.x, g.y_shown, g.w, g.h, SWP_NOACTIVATE);
                            self.ctx.request_repaint();
                        }
                    }
                    CMD_QUIT => break,
                    _ => {
                        TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                }
            }
            UnregisterHotKey(std::ptr::null_mut(), HOTKEY_ID);
        }
    }

    /// Square corners, no Windows 11 accent border, and whole-window opacity.
    unsafe fn style_window(&self) {
        use windows_sys::Win32::Graphics::Dwm::{
            DWMWA_BORDER_COLOR, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_DONOTROUND, DwmSetWindowAttribute,
        };
        unsafe {
            let corner = DWMWCP_DONOTROUND;
            DwmSetWindowAttribute(
                self.hwnd,
                DWMWA_WINDOW_CORNER_PREFERENCE as u32,
                &corner as *const _ as *const _,
                std::mem::size_of_val(&corner) as u32,
            );
            let no_border: u32 = 0xFFFF_FFFE; // DWMWA_COLOR_NONE
            DwmSetWindowAttribute(
                self.hwnd,
                DWMWA_BORDER_COLOR as u32,
                &no_border as *const _ as *const _,
                4,
            );
            if self.cfg.opacity < 0.999 {
                let ex = GetWindowLongPtrW(self.hwnd, GWL_EXSTYLE);
                SetWindowLongPtrW(self.hwnd, GWL_EXSTYLE, ex | WS_EX_LAYERED as isize);
                let alpha = (self.cfg.opacity.clamp(0.1, 1.0) * 255.0).round() as u8;
                SetLayeredWindowAttributes(self.hwnd, 0, alpha, LWA_ALPHA);
            }
        }
    }

    /// Keep the drop-down out of the taskbar and Alt+Tab, like a real Quake console.
    unsafe fn make_tool_window(&self) {
        unsafe {
            let ex = GetWindowLongPtrW(self.hwnd, GWL_EXSTYLE);
            let ex = (ex | WS_EX_TOOLWINDOW as isize) & !(WS_EX_APPWINDOW as isize);
            SetWindowLongPtrW(self.hwnd, GWL_EXSTYLE, ex);
        }
    }

    fn geometry(&self) -> Geometry {
        unsafe {
            let monitor = if self.cfg.monitor.eq_ignore_ascii_case("primary") {
                MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY)
            } else {
                let mut pt = POINT { x: 0, y: 0 };
                GetCursorPos(&mut pt);
                MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST)
            };
            let mut mi: MONITORINFO = std::mem::zeroed();
            mi.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
            GetMonitorInfoW(monitor, &mut mi);
            let work: RECT = mi.rcWork;
            let ww = work.right - work.left;
            let wh = work.bottom - work.top;

            let hfrac = if self.shared.maximized.load(Ordering::Relaxed) { 1.0 } else { self.shared.height() };
            let w = ((ww as f32) * self.cfg.width).round().max(200.0) as i32;
            let h = ((wh as f32) * hfrac).round().max(120.0) as i32;
            let x = match self.cfg.align.to_ascii_lowercase().as_str() {
                "left" => work.left,
                "right" => work.right - w,
                _ => work.left + (ww - w) / 2,
            };
            let from_top = !self.cfg.position.eq_ignore_ascii_case("bottom");
            let y_shown = if from_top { work.top } else { work.bottom - h };
            let mut g = Geometry { x, y_shown, w, h, from_top, clip: false };
            g.clip = self.needs_clip(&g);
            g
        }
    }

    fn is_foreground(&self) -> bool {
        unsafe { GetForegroundWindow() == self.hwnd }
    }

    fn toggle(&mut self) {
        debug_log(&format!(
            "toggle: hwnd={:?} fg={:?} visible={} animating={} foreground={}",
            self.hwnd,
            unsafe { GetForegroundWindow() },
            self.shared.visible.load(Ordering::Relaxed),
            self.shared.animating.load(Ordering::Relaxed),
            self.is_foreground()
        ));
        if self.shared.animating.load(Ordering::Relaxed) {
            return;
        }
        if self.shared.visible.load(Ordering::Relaxed) {
            if self.is_foreground() {
                self.hide();
            } else {
                // Visible but behind something: just bring it to the front.
                self.focus();
            }
        } else {
            self.show();
        }
    }

    /// Place the window for a slide position. `visible` = how many pixels are on screen.
    /// When another monitor sits beyond the edge we slide from, the off-screen part is
    /// clipped with a window region so it never shows up on that monitor.
    unsafe fn place(&self, g: &Geometry, visible: i32) {
        unsafe {
            let visible = visible.clamp(0, g.h);
            let hidden = g.h - visible;
            let y = if g.from_top { g.y_shown - hidden } else { g.y_shown + hidden };
            if g.clip {
                let (top, bottom) = if g.from_top { (hidden, g.h) } else { (0, visible) };
                // The system owns the region after this call. Don't redraw: DWM just recomposes.
                SetWindowRgn(self.hwnd, CreateRectRgn(0, top, g.w, bottom), 0);
            }
            SetWindowPos(
                self.hwnd,
                std::ptr::null_mut(),
                g.x,
                y,
                0,
                0,
                SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOREDRAW | SWP_NOCOPYBITS,
            );
        }
    }

    /// Slide, one step per display refresh (DwmFlush waits for the next compositor frame),
    /// with progress taken from the real clock so a dropped frame never slows it down.
    fn animate(&self, g: &Geometry, showing: bool) {
        use windows_sys::Win32::Graphics::Dwm::DwmFlush;
        let dur = self.cfg.animation_ms as f32 / 1000.0;
        if dur <= 0.0 {
            return;
        }
        let start = Instant::now();
        let mut frames = 0u32;
        loop {
            frames += 1;
            let t = (start.elapsed().as_secs_f32() / dur).min(1.0);
            // Ease-out when dropping in, ease-in when leaving (like ddterm).
            let frac = if showing { 1.0 - (1.0 - t).powi(3) } else { 1.0 - t * t * t };
            unsafe { self.place(g, (g.h as f32 * frac).round() as i32) };
            if t >= 1.0 {
                debug_log(&format!(
                    "animation: {frames} frames in {} ms, clip={}",
                    start.elapsed().as_millis(),
                    g.clip
                ));
                break;
            }
            unsafe {
                if DwmFlush() < 0 {
                    std::thread::sleep(std::time::Duration::from_millis(4));
                }
            }
        }
    }

    fn show(&mut self) {
        if self.shared.visible.load(Ordering::Relaxed) {
            self.focus();
            return;
        }
        self.shared.animating.store(true, Ordering::Relaxed);
        // Remember who had focus, to hand it back when we hide.
        let fg = unsafe { GetForegroundWindow() };
        if fg != self.hwnd {
            self.prev_fg = fg;
        }
        let g = self.geometry();
        unsafe {
            // Size it while fully off-screen, then show and grab focus before sliding,
            // so keys typed during the animation already land in the terminal.
            if g.clip {
                SetWindowRgn(self.hwnd, CreateRectRgn(0, 0, 0, 0), 0);
            }
            let hidden_y = if self.cfg.animation_ms == 0 {
                g.y_shown
            } else if g.from_top {
                g.y_shown - g.h
            } else {
                g.y_shown + g.h
            };
            SetWindowPos(self.hwnd, HWND_TOPMOST, g.x, hidden_y, g.w, g.h, SWP_NOACTIVATE);
            ShowWindow(self.hwnd, SW_SHOWNA);
        }
        self.shared.visible.store(true, Ordering::Relaxed);
        self.focus();
        self.ctx.request_repaint();
        self.animate(&g, true);
        unsafe {
            SetWindowRgn(self.hwnd, std::ptr::null_mut(), 1);
            SetWindowPos(self.hwnd, HWND_TOPMOST, g.x, g.y_shown, g.w, g.h, SWP_NOACTIVATE);
        }
        // Focus can be lost to a race while sliding; make sure we end up in front.
        if !self.is_foreground() {
            self.focus();
        }
        self.shared.shown_at.store(now_ms(), Ordering::Relaxed);
        self.shared.animating.store(false, Ordering::Relaxed);
        self.ctx.request_repaint();
        debug_log(&format!("show done, foreground={}", self.is_foreground()));
    }

    fn hide(&mut self) {
        if !self.shared.visible.load(Ordering::Relaxed) || self.shared.animating.load(Ordering::Relaxed) {
            return;
        }
        self.shared.animating.store(true, Ordering::Relaxed);
        // Only give focus back if we still have it (when hiding because the user clicked
        // another window, that window already has focus and must keep it).
        let had_focus = self.is_foreground();
        let mut g = self.geometry_current();
        g.clip = self.needs_clip(&g);
        self.animate(&g, false);
        unsafe {
            ShowWindow(self.hwnd, SW_HIDE);
            SetWindowRgn(self.hwnd, std::ptr::null_mut(), 0);
            let prev = self.prev_fg;
            if had_focus && !prev.is_null() && IsWindow(prev) != 0 && IsWindowVisible(prev) != 0 {
                SetForegroundWindow(prev);
            }
        }
        self.shared.visible.store(false, Ordering::Relaxed);
        self.shared.animating.store(false, Ordering::Relaxed);
        self.ctx.request_repaint();
        debug_log("hide done");
    }

    /// Geometry of the window where it currently is (it may be on another monitor than the cursor).
    fn geometry_current(&self) -> Geometry {
        let mut g = self.geometry();
        unsafe {
            let mut r: RECT = std::mem::zeroed();
            if GetWindowRect(self.hwnd, &mut r) != 0 {
                g.x = r.left;
                g.y_shown = r.top;
                g.w = r.right - r.left;
                g.h = r.bottom - r.top;
            }
        }
        g
    }

    /// Is there another monitor just beyond the edge the window slides out of?
    fn needs_clip(&self, g: &Geometry) -> bool {
        use windows_sys::Win32::Graphics::Gdi::{MONITOR_DEFAULTTONULL, MonitorFromRect};
        let r = if g.from_top {
            RECT { left: g.x, top: g.y_shown - g.h, right: g.x + g.w, bottom: g.y_shown - 1 }
        } else {
            RECT { left: g.x, top: g.y_shown + g.h + 1, right: g.x + g.w, bottom: g.y_shown + 2 * g.h }
        };
        unsafe { !MonitorFromRect(&r, MONITOR_DEFAULTTONULL).is_null() }
    }

    /// Bring the window to the foreground.
    ///
    /// Windows only lets the process that received the last input event take focus, and we
    /// swallow the hotkey, so first send a harmless no-op key event from this process (the
    /// same trick PowerToys uses). Fall back to attaching to the foreground thread's input.
    fn focus(&self) {
        use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
            INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP, SendInput,
        };
        unsafe {
            if self.is_foreground() {
                return;
            }
            // VK 0xE8 is unassigned: no application reacts to it.
            let key = |flags| INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT { wVk: 0xE8, wScan: 0, dwFlags: flags, time: 0, dwExtraInfo: 0 },
                },
            };
            let inputs = [key(0), key(KEYEVENTF_KEYUP)];
            SendInput(2, inputs.as_ptr(), std::mem::size_of::<INPUT>() as i32);

            if SetForegroundWindow(self.hwnd) != 0 && self.is_foreground() {
                return;
            }
            let fg = GetForegroundWindow();
            let fg_thread = GetWindowThreadProcessId(fg, std::ptr::null_mut());
            let me = GetCurrentThreadId();
            if fg_thread != 0 && fg_thread != me {
                AttachThreadInput(me, fg_thread, 1);
                BringWindowToTop(self.hwnd);
                SetForegroundWindow(self.hwnd);
                AttachThreadInput(me, fg_thread, 0);
            } else {
                BringWindowToTop(self.hwnd);
                SetForegroundWindow(self.hwnd);
            }
            debug_log(&format!("focus fallback, foreground={}", self.is_foreground()));
        }
    }
}

/// Read Unicode text from the Windows clipboard.
pub fn clipboard_text() -> Option<String> {
    use windows_sys::Win32::System::DataExchange::{CloseClipboard, GetClipboardData, OpenClipboard};
    use windows_sys::Win32::System::Memory::{GlobalLock, GlobalUnlock};
    use windows_sys::Win32::System::Ole::CF_UNICODETEXT;
    unsafe {
        if OpenClipboard(std::ptr::null_mut()) == 0 {
            return None;
        }
        let mut out = None;
        let h = GetClipboardData(CF_UNICODETEXT as u32);
        if !h.is_null() {
            let p = GlobalLock(h) as *const u16;
            if !p.is_null() {
                let mut len = 0;
                while *p.add(len) != 0 {
                    len += 1;
                }
                out = Some(String::from_utf16_lossy(std::slice::from_raw_parts(p, len)));
                GlobalUnlock(h);
            }
        }
        CloseClipboard();
        out
    }
}
