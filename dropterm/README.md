# dropterm

A **ddterm / Guake / Quake-style drop-down terminal for Windows**, written in Rust.

Press **F12** anywhere and a terminal slides down from the top of the screen; press it again
(or click another window) and it slides away. Your shells keep running in the background.

## How it's built

| Piece | Crate / API |
|---|---|
| VT/xterm emulation, scrollback, selection | [`alacritty_terminal`](https://crates.io/crates/alacritty_terminal) (Alacritty's engine) |
| Pseudo-console | Windows **ConPTY** (via `alacritty_terminal::tty`) |
| GPU rendering + input | `eframe` / `egui` (OpenGL) |
| Global hotkey, slide animation, focus, opacity, clipboard | Win32 via `windows-sys` |

Source layout:

- `src/main.rs`: app, tabs, keyboard and mouse handling, tab bar
- `src/terminal.rs`: one session (ConPTY + `Term`)
- `src/render.rs`: draws the grid (colors, cursor, selection, wide chars)
- `src/input.rs`: key to xterm escape sequence mapping
- `src/window.rs`: hotkey thread, monitor geometry, clipped slide animation
- `src/config.rs`: TOML config

## Build

```powershell
.\build.ps1
```

The binary is `target\release\dropterm.exe` (a single exe that needs only system DLLs).

## Start with Windows

Press Win+R, type `shell:startup`, and put a shortcut to `dropterm.exe` in that folder.

## Keys

| Key | Action |
|---|---|
| F12 (configurable) | Show / hide |
| Ctrl+Shift+T / Ctrl+Shift+W | New tab / close tab |
| Ctrl+Tab, Ctrl+PgDn / Ctrl+Shift+Tab, Ctrl+PgUp | Next / previous tab |
| Alt+1 … Alt+9 | Jump to tab |
| Ctrl+C (with selection), Ctrl+Shift+C, Ctrl+Insert | Copy |
| Ctrl+V, Ctrl+Shift+V, Shift+Insert, right-click, middle-click | Paste |
| Shift+PgUp / PgDn / Home / End, Ctrl+Shift+Up/Down, mouse wheel | Scrollback |
| Ctrl+= / Ctrl+- / Ctrl+0, Ctrl+wheel | Font size |
| Ctrl+Shift+Enter | Toggle full-height |
| Ctrl+Shift+, | Open config |
| Ctrl+Shift+Q | Quit |

Mouse: drag to select, double-click selects a word, triple-click selects a line, Alt+drag makes a block
selection. Drag the thin bar at the bottom edge to resize (the new height is remembered).
Hold Shift to select text inside mouse-aware apps (vim, htop…).

## Config

`%APPDATA%\dropterm\config.toml` is created on first run. Edit it and restart dropterm.
Options include hotkey, height and width, top or bottom position, monitor, opacity, animation speed,
hide-on-focus-loss, shell and arguments, font, colors and the 16-color palette.

Debugging: set `DROPTERM_DEBUG=1` to log to `%TEMP%\dropterm-debug.log`.
