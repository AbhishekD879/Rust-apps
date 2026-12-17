//! User configuration, stored as TOML in `%APPDATA%\dropterm\config.toml`.
//!
//! Every field has a default, so a partial (or missing) config file is fine.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub window: WindowConfig,
    pub terminal: TerminalConfig,
    pub colors: ColorConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct WindowConfig {
    /// Global hotkey that toggles the terminal, e.g. "F12", "Ctrl+`", "Alt+Space", "Win+Enter".
    pub hotkey: String,
    /// Height as a fraction of the monitor's work area (0.1 - 1.0).
    pub height: f32,
    /// Width as a fraction of the monitor's work area (0.1 - 1.0).
    pub width: f32,
    /// Horizontal alignment when width < 1.0: "left", "center" or "right".
    pub align: String,
    /// Which screen edge the terminal drops from: "top" or "bottom".
    pub position: String,
    /// Which monitor to open on: "cursor" (the one with the mouse) or "primary".
    pub monitor: String,
    /// Background opacity (0.0 - 1.0).
    pub opacity: f32,
    /// Slide animation duration in milliseconds (0 disables the animation).
    pub animation_ms: u64,
    /// Hide the terminal when it loses keyboard focus (like ddterm / Guake).
    pub hide_on_focus_loss: bool,
    /// Show the terminal immediately when the app starts.
    pub show_on_startup: bool,
    /// Show the tab bar even when only one tab is open.
    pub always_show_tabs: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct TerminalConfig {
    /// Shell program. Empty = auto (pwsh.exe if installed, else powershell.exe).
    pub shell: String,
    pub args: Vec<String>,
    /// Start directory. Empty = user profile directory.
    pub working_directory: String,
    /// Path to a monospace TTF/OTF font. Empty = auto (Cascadia Mono, then Consolas).
    pub font_path: String,
    pub font_size: f32,
    /// Extra vertical space between lines, in points.
    pub line_spacing: f32,
    /// Padding around the terminal grid, in points.
    pub padding: f32,
    pub scrollback: usize,
    /// "block", "beam" or "underline".
    pub cursor_style: String,
    pub cursor_blink: bool,
    /// Copy text to the clipboard as soon as it is selected.
    pub copy_on_select: bool,
    /// Lines scrolled per mouse-wheel notch.
    pub scroll_multiplier: f32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ColorConfig {
    pub foreground: String,
    pub background: String,
    pub cursor: String,
    pub selection: String,
    pub tab_bar: String,
    pub tab_active: String,
    pub accent: String,
    /// The 16 ANSI colors: black, red, green, yellow, blue, magenta, cyan, white, then bright variants.
    pub palette: Vec<String>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            window: WindowConfig::default(),
            terminal: TerminalConfig::default(),
            colors: ColorConfig::default(),
        }
    }
}

impl Default for WindowConfig {
    fn default() -> Self {
        Self {
            hotkey: "F12".into(),
            height: 0.45,
            width: 1.0,
            align: "center".into(),
            position: "top".into(),
            monitor: "cursor".into(),
            opacity: 0.94,
            animation_ms: 170,
            hide_on_focus_loss: true,
            show_on_startup: true,
            always_show_tabs: true,
        }
    }
}

impl Default for TerminalConfig {
    fn default() -> Self {
        Self {
            shell: String::new(),
            args: vec!["-NoLogo".into()],
            working_directory: String::new(),
            font_path: String::new(),
            font_size: 15.0,
            line_spacing: 2.0,
            padding: 6.0,
            scrollback: 10_000,
            cursor_style: "block".into(),
            cursor_blink: true,
            copy_on_select: false,
            scroll_multiplier: 3.0,
        }
    }
}

impl Default for ColorConfig {
    fn default() -> Self {
        // A calm dark theme (One Dark inspired).
        Self {
            foreground: "#d4d8df".into(),
            background: "#16181d".into(),
            cursor: "#e5c07b".into(),
            selection: "#3e4451".into(),
            tab_bar: "#101216".into(),
            tab_active: "#262a33".into(),
            accent: "#61afef".into(),
            palette: [
                "#1e2127", "#e06c75", "#98c379", "#e5c07b", "#61afef", "#c678dd", "#56b6c2", "#abb2bf",
                "#5c6370", "#ef7b85", "#a9d68a", "#f0cd8c", "#74bdf7", "#d68eeb", "#69c9d5", "#ffffff",
            ]
            .iter()
            .map(|s| s.to_string())
            .collect(),
        }
    }
}

pub fn config_dir() -> PathBuf {
    let base = std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    base.join("dropterm")
}

pub fn config_path() -> PathBuf {
    config_dir().join("config.toml")
}

const HEADER: &str = "\
# dropterm configuration
# Edit and restart dropterm (Ctrl+Shift+Q to quit) for changes to take effect.
# Delete this file to regenerate the defaults.

";

impl Config {
    /// Load the config, writing a default one if none exists.
    /// Returns the config plus an optional error message to show the user.
    pub fn load() -> (Config, Option<String>) {
        let path = config_path();
        match std::fs::read_to_string(&path) {
            Ok(text) => match toml::from_str::<Config>(&text) {
                Ok(cfg) => (cfg.sanitized(), None),
                Err(e) => (
                    Config::default(),
                    Some(format!("Config error in {}: {e}", path.display())),
                ),
            },
            Err(_) => {
                let cfg = Config::default();
                if let Ok(text) = toml::to_string_pretty(&cfg) {
                    let _ = std::fs::create_dir_all(config_dir());
                    let _ = std::fs::write(&path, format!("{HEADER}{text}"));
                }
                (cfg, None)
            }
        }
    }

    fn sanitized(mut self) -> Self {
        let w = &mut self.window;
        w.height = w.height.clamp(0.1, 1.0);
        w.width = w.width.clamp(0.1, 1.0);
        w.opacity = w.opacity.clamp(0.1, 1.0);
        let t = &mut self.terminal;
        t.font_size = t.font_size.clamp(6.0, 72.0);
        t.line_spacing = t.line_spacing.clamp(0.0, 20.0);
        t.padding = t.padding.clamp(0.0, 64.0);
        t.scroll_multiplier = t.scroll_multiplier.clamp(0.1, 50.0);
        if self.colors.palette.len() < 16 {
            let def = ColorConfig::default().palette;
            let n = self.colors.palette.len();
            self.colors.palette.extend(def.into_iter().skip(n));
        }
        self
    }

    /// The shell program and arguments to launch.
    pub fn shell(&self) -> (String, Vec<String>) {
        let t = &self.terminal;
        if !t.shell.trim().is_empty() {
            return (t.shell.clone(), t.args.clone());
        }
        let prog = if find_in_path("pwsh.exe").is_some() { "pwsh.exe" } else { "powershell.exe" };
        (prog.to_string(), t.args.clone())
    }

    pub fn working_directory(&self) -> Option<PathBuf> {
        let wd = self.terminal.working_directory.trim();
        if wd.is_empty() || wd == "~" {
            std::env::var_os("USERPROFILE").map(PathBuf::from)
        } else {
            Some(PathBuf::from(wd))
        }
    }
}

/// Height chosen by dragging the resize handle; remembered across restarts.
pub fn load_saved_height() -> Option<f32> {
    let text = std::fs::read_to_string(config_dir().join("state.txt")).ok()?;
    let h: f32 = text.trim().parse().ok()?;
    (0.1..=1.0).contains(&h).then_some(h)
}

pub fn save_height(h: f32) {
    let _ = std::fs::create_dir_all(config_dir());
    let _ = std::fs::write(config_dir().join("state.txt"), format!("{h:.3}"));
}

pub fn find_in_path(exe: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(exe))
        .find(|p| p.is_file())
}

/// Parse "#rrggbb" (or "rrggbb") into RGB.
pub fn parse_hex(s: &str) -> Option<[u8; 3]> {
    let s = s.trim().trim_start_matches('#');
    if s.len() != 6 {
        return None;
    }
    let v = u32::from_str_radix(s, 16).ok()?;
    Some([(v >> 16) as u8, (v >> 8) as u8, v as u8])
}
