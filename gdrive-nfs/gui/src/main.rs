//! gdrive-nfs desktop app: add Google accounts, mount them as drive letters, watch uploads.
//!
//! The NFS server runs inside the app on a tokio runtime; the window is GPUI (gpui-kit).
//! Layout follows a Windows 11 file-manager style: accounts in a left sidebar, the selected
//! drive's details on the right, and the server log at the bottom.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

extern crate gpui_kit as gpui;

use std::collections::VecDeque;
use std::io::Write;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use gdrive_nfs::server::{Backend, DriveInfo, Server, DEFAULT_BIND};
use gdrive_nfs::{login, mounts};
use gpui_kit::component::button::*;
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::tag::Tag;
use gpui_kit::component::*;
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::*;

const LOG_LINES: usize = 200;
const REFRESH: Duration = Duration::from_secs(2);

// ---------- log capture: tracing output goes to the in-app log panel ----------

#[derive(Clone, Default)]
struct LogBuffer(Arc<Mutex<VecDeque<String>>>);

struct LogWriter(LogBuffer, Vec<u8>);

impl Write for LogWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.1.extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Drop for LogWriter {
    fn drop(&mut self) {
        let text = String::from_utf8_lossy(&self.1).trim_end().to_string();
        if text.is_empty() {
            return;
        }
        let mut q = self.0 .0.lock().unwrap();
        for line in text.lines() {
            if q.len() == LOG_LINES {
                q.pop_front();
            }
            q.push_back(line.to_string());
        }
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for LogBuffer {
    type Writer = LogWriter;
    fn make_writer(&'a self) -> Self::Writer {
        LogWriter(self.clone(), Vec::new())
    }
}

// ---------- app state ----------

/// One account row, as shown in the sidebar.
#[derive(Clone, Debug, PartialEq)]
struct Row {
    name: String,
    email: Option<String>,
    signed_in: Option<bool>,
    letter: Option<String>,
    known_files: usize,
    pending_uploads: usize,
    uploads: u64,
}

/// Everything the window shows that comes from outside (server, Windows, account files).
#[derive(Clone, Debug, Default, PartialEq)]
struct Snapshot {
    running: bool,
    rows: Vec<Row>,
    free_letters: Vec<String>,
    has_client: bool,
}

struct Shared {
    rt: tokio::runtime::Handle,
    server: Mutex<Option<Server>>,
    bind: String,
}

fn snapshot(shared: &Shared) -> Snapshot {
    let (running, drives): (bool, Vec<DriveInfo>) = match shared.server.lock().unwrap().as_ref() {
        Some(s) => (true, s.drives()),
        None => (false, Vec::new()),
    };
    let mounted = mounts::mounted();
    let mut rows: Vec<Row> = Vec::new();
    // Accounts on disk, merged with what the running server knows.
    for a in login::list_accounts().unwrap_or_default() {
        let d = drives.iter().find(|d| d.name == a.name);
        rows.push(Row {
            letter: mounted.iter().find(|(_, n)| n == &a.name).map(|(l, _)| l.clone()),
            email: a.creds.email.clone(),
            signed_in: d.and_then(|d| d.signed_in),
            known_files: d.map_or(0, |d| d.known_files),
            pending_uploads: d.map_or(0, |d| d.pending_uploads),
            uploads: d.map_or(0, |d| d.uploads),
            name: a.name,
        });
    }
    Snapshot {
        running,
        rows,
        free_letters: mounts::free_letters(),
        has_client: login::client_path().exists(),
    }
}

struct DrivesApp {
    shared: Arc<Shared>,
    logs: LogBuffer,
    snap: Snapshot,
    selected: Option<String>,
    letter: Option<String>,
    message: Option<(bool, String)>,
    busy: Option<String>,
    adding: bool,
    name_input: Entity<InputState>,
    client_input: Entity<InputState>,
}

impl DrivesApp {
    fn new(shared: Arc<Shared>, logs: LogBuffer, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let name_input = cx.new(|cx| InputState::new(window, cx).placeholder("Drive name, e.g. work"));
        let client_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("Path to client_secret.json (first account only)"));
        let mut app = DrivesApp {
            shared,
            logs,
            snap: Snapshot::default(),
            selected: None,
            letter: None,
            message: None,
            busy: None,
            adding: false,
            name_input,
            client_input,
        };
        app.start_server(cx);
        // Keep the window in step with the server and with Windows' drive letters.
        cx.spawn(async move |this, cx| {
            loop {
                let Ok(shared) = this.update(cx, |app, _| app.shared.clone()) else { break };
                let snap = cx.background_spawn(async move { snapshot(&shared) }).await;
                if this
                    .update(cx, |app, cx| {
                        if app.snap != snap {
                            app.snap = snap;
                            if app.selected.as_ref().is_none_or(|s| !app.snap.rows.iter().any(|r| &r.name == s)) {
                                app.selected = app.snap.rows.first().map(|r| r.name.clone());
                            }
                        }
                        cx.notify(); // the log panel changes too
                    })
                    .is_err()
                {
                    break;
                }
                cx.background_executor().timer(REFRESH).await;
            }
        })
        .detach();
        app
    }

    /// Run blocking or async work off the UI thread, then report the result in the status line.
    fn run(
        &mut self,
        label: &str,
        cx: &mut Context<Self>,
        work: impl Future<Output = anyhow::Result<String>> + Send + 'static,
    ) {
        if self.busy.is_some() {
            return;
        }
        self.busy = Some(label.to_string());
        self.message = None;
        cx.notify();
        let handle = self.shared.rt.spawn(work);
        cx.spawn(async move |this, cx| {
            let result = match handle.await {
                Ok(r) => r,
                Err(e) => Err(anyhow::anyhow!("task failed: {e}")),
            };
            let shared = this.update(cx, |app, _| app.shared.clone()).ok();
            let snap = match shared {
                Some(s) => Some(cx.background_spawn(async move { snapshot(&s) }).await),
                None => None,
            };
            this.update(cx, |app, cx| {
                app.busy = None;
                app.message = Some(match result {
                    Ok(m) => (true, m),
                    Err(e) => (false, format!("{e:#}")),
                });
                if let Some(s) = snap {
                    app.snap = s;
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// X: if it is free (the usual choice), else the first free letter.
    fn default_letter(&self) -> Option<String> {
        let free = &self.snap.free_letters;
        free.iter().find(|l| l.as_str() == "X:").or(free.first()).cloned()
    }

    fn start_server(&mut self, cx: &mut Context<Self>) {
        let shared = self.shared.clone();
        self.run("Starting server", cx, async move {
            if shared.server.lock().unwrap().is_some() {
                return Ok("Server is already running".into());
            }
            let s = Server::start(&shared.bind, Backend::Gdrive).await?;
            *shared.server.lock().unwrap() = Some(s);
            Ok(format!("Server running on {}", shared.bind))
        });
    }

    fn stop_server(&mut self, cx: &mut Context<Self>) {
        let shared = self.shared.clone();
        self.run("Uploading changes and stopping", cx, async move {
            // Drive letters only point at this app's server when it uses the standard port.
            let owns_mounts = shared.bind == DEFAULT_BIND;
            for (letter, _) in mounts::mounted().into_iter().filter(|_| owns_mounts) {
                let _ = tokio::task::spawn_blocking(move || mounts::unmount(&letter)).await;
            }
            let s = shared.server.lock().unwrap().take();
            if let Some(s) = s {
                s.stop().await;
            }
            Ok("Server stopped; all changes uploaded".into())
        });
    }

    fn mount(&mut self, name: String, cx: &mut Context<Self>) {
        let Some(letter) = self.letter.clone().or_else(|| self.default_letter()) else {
            self.message = Some((false, "No free drive letter".into()));
            return;
        };
        self.run(&format!("Mounting {name} as {letter}"), cx, async move {
            let (n, l) = (name.clone(), letter.clone());
            tokio::task::spawn_blocking(move || mounts::mount(&n, &l)).await??;
            Ok(format!("{name} is now drive {letter}"))
        });
    }

    fn unmount(&mut self, letter: String, cx: &mut Context<Self>) {
        self.run(&format!("Unmounting {letter}"), cx, async move {
            let l = letter.clone();
            tokio::task::spawn_blocking(move || mounts::unmount(&l)).await??;
            Ok(format!("{letter} unmounted"))
        });
    }

    fn sign_in(&mut self, name: String, client: Option<String>, cx: &mut Context<Self>) {
        self.run(&format!("Waiting for Google sign-in for '{name}' in your browser"), cx, async move {
            login::login(&name, client.as_deref().map(std::path::Path::new)).await?;
            Ok(format!("Signed in '{name}'. The drive is ready to mount."))
        });
    }

    fn sign_out(&mut self, name: String, letter: Option<String>, cx: &mut Context<Self>) {
        self.run(&format!("Signing out '{name}'"), cx, async move {
            if let Some(l) = letter {
                tokio::task::spawn_blocking(move || mounts::unmount(&l)).await??;
            }
            login::logout(&name).await?;
            Ok(format!("Signed out '{name}' and removed its access"))
        });
    }

    fn submit_new_account(&mut self, cx: &mut Context<Self>) {
        let name = self.name_input.read(cx).value().trim().to_string();
        let client = self.client_input.read(cx).value().trim().trim_matches('"').to_string();
        if let Err(e) = login::check_name(&name) {
            self.message = Some((false, format!("{e:#}")));
            cx.notify();
            return;
        }
        if !self.snap.has_client && client.is_empty() {
            self.message = Some((false, "The first account needs the path to your client_secret.json file".into()));
            cx.notify();
            return;
        }
        self.adding = false;
        self.selected = Some(name.clone());
        self.sign_in(name, (!client.is_empty()).then_some(client), cx);
    }

    // ---------- rendering ----------

    fn status_tag(row: &Row, running: bool) -> Tag {
        if !running {
            return Tag::secondary().small().child("Offline");
        }
        match row.signed_in {
            Some(true) => Tag::success().small().child("Signed in"),
            Some(false) => Tag::danger().small().child("Needs sign-in"),
            None => Tag::secondary().small().child("Checking"),
        }
    }

    fn render_sidebar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let rows = self.snap.rows.clone();
        v_flex()
            .w(px(260.))
            .h_full()
            .flex_shrink_0()
            .bg(theme.sidebar)
            .border_r_1()
            .border_color(theme.sidebar_border)
            .child(
                v_flex()
                    .px_4()
                    .pt_4()
                    .pb_3()
                    .gap_0p5()
                    .child(div().text_lg().font_weight(FontWeight::SEMIBOLD).child("Google Drives"))
                    .child(div().text_xs().text_color(theme.muted_foreground).child("Mounted over NFS on this PC")),
            )
            .child(
                v_flex().px_2().gap_1().flex_1().children(rows.into_iter().enumerate().map(|(i, row)| {
                    let selected = self.selected.as_deref() == Some(row.name.as_str());
                    let name = row.name.clone();
                    let dot = match row.signed_in {
                        Some(true) => theme.success,
                        Some(false) => theme.danger,
                        None => theme.muted_foreground,
                    };
                    h_flex()
                        .id(("drive", i))
                        .px_3()
                        .py_2()
                        .gap_3()
                        .rounded(px(8.))
                        .cursor_pointer()
                        .when(selected, |d| d.bg(theme.sidebar_accent))
                        .hover(|d| d.bg(theme.sidebar_accent))
                        .on_click(cx.listener(move |app, _, _, cx| {
                            app.selected = Some(name.clone());
                            app.adding = false;
                            app.letter = None;
                            cx.notify();
                        }))
                        .child(div().size(px(8.)).rounded_full().bg(dot))
                        .child(
                            v_flex()
                                .flex_1()
                                .overflow_hidden()
                                .child(div().text_sm().font_weight(FontWeight::MEDIUM).child(row.name.clone()))
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(theme.muted_foreground)
                                        .truncate()
                                        .child(row.email.clone().unwrap_or_else(|| "-".into())),
                                ),
                        )
                        .when_some(row.letter.clone(), |d, l| {
                            d.child(
                                div()
                                    .px_1p5()
                                    .rounded(px(4.))
                                    .bg(theme.primary)
                                    .text_color(theme.primary_foreground)
                                    .text_xs()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(l),
                            )
                        })
                })),
            )
            .child(
                v_flex()
                    .p_3()
                    .gap_2()
                    .border_t_1()
                    .border_color(theme.sidebar_border)
                    .child(
                        Button::new("add")
                            .primary()
                            .w_full()
                            .label("Add Google account")
                            .on_click(cx.listener(|app, _, _, cx| {
                                app.adding = true;
                                app.message = None;
                                cx.notify();
                            })),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(div().size(px(8.)).rounded_full().bg(if self.snap.running {
                                theme.success
                            } else {
                                theme.muted_foreground
                            }))
                            .child(
                                div()
                                    .flex_1()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child(if self.snap.running {
                                        format!("Server on {}", self.shared.bind)
                                    } else {
                                        "Server stopped".to_string()
                                    }),
                            )
                            .child(if self.snap.running {
                                Button::new("stop")
                                    .ghost()
                                    .xsmall()
                                    .label("Stop")
                                    .on_click(cx.listener(|app, _, _, cx| app.stop_server(cx)))
                            } else {
                                Button::new("start")
                                    .ghost()
                                    .xsmall()
                                    .label("Start")
                                    .on_click(cx.listener(|app, _, _, cx| app.start_server(cx)))
                            }),
                    ),
            )
    }

    fn card(label: &str, value: String, theme: &Theme) -> impl IntoElement {
        v_flex()
            .flex_1()
            .p_4()
            .gap_1()
            .rounded(px(10.))
            .border_1()
            .border_color(theme.border)
            .bg(theme.secondary)
            .child(div().text_xs().text_color(theme.muted_foreground).child(label.to_string()))
            .child(div().text_2xl().font_weight(FontWeight::SEMIBOLD).child(value))
    }

    fn render_add(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        v_flex()
            .gap_4()
            .max_w(px(520.))
            .child(div().text_xl().font_weight(FontWeight::SEMIBOLD).child("Add a Google account"))
            .child(
                div()
                    .text_sm()
                    .text_color(theme.muted_foreground)
                    .child("Give the drive a short name. Google's sign-in page opens in your browser: pick the account and allow access. The new drive appears here within a few seconds."),
            )
            .child(Input::new(&self.name_input))
            .when(!self.snap.has_client, |d| d.child(Input::new(&self.client_input)))
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        Button::new("signin")
                            .primary()
                            .label("Sign in with Google")
                            .disabled(self.busy.is_some())
                            .on_click(cx.listener(|app, _, _, cx| app.submit_new_account(cx))),
                    )
                    .child(Button::new("cancel").ghost().label("Cancel").on_click(cx.listener(|app, _, _, cx| {
                        app.adding = false;
                        cx.notify();
                    }))),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child("A different Google account must first be added as a test user of the Google app, until the app is published."),
            )
    }

    fn render_drive(&self, row: &Row, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let busy = self.busy.is_some();
        let name = row.name.clone();
        let chosen = self.letter.clone().or_else(|| self.default_letter());
        let letters: Vec<String> = self.snap.free_letters.iter().take(8).cloned().collect();

        let actions = match row.letter.clone() {
            Some(letter) => h_flex()
                .gap_2()
                .child(
                    Button::new("open")
                        .primary()
                        .label(format!("Open {letter}"))
                        .on_click({
                            let letter = letter.clone();
                            move |_, _, _| {
                                let _ = std::process::Command::new("explorer").arg(format!("{letter}\\")).spawn();
                            }
                        }),
                )
                .child(
                    Button::new("unmount")
                        .outline()
                        .label("Unmount")
                        .disabled(busy)
                        .on_click(cx.listener(move |app, _, _, cx| app.unmount(letter.clone(), cx))),
                ),
            None => h_flex()
                .gap_2()
                .items_center()
                .child(
                    Button::new("mount")
                        .primary()
                        .label(format!("Mount as {}", chosen.clone().unwrap_or_else(|| "?".into())))
                        .disabled(busy || !self.snap.running || chosen.is_none() || row.signed_in == Some(false))
                        .on_click({
                            let name = name.clone();
                            cx.listener(move |app, _, _, cx| app.mount(name.clone(), cx))
                        }),
                )
                .child(div().text_xs().text_color(theme.muted_foreground).child("Letter:"))
                .children(letters.into_iter().map(|l| {
                    let active = chosen.as_deref() == Some(l.as_str());
                    let pick = l.clone();
                    Button::new(SharedString::from(format!("letter-{l}")))
                        .xsmall()
                        .when(active, |b| b.primary())
                        .when(!active, |b| b.ghost())
                        .label(l)
                        .on_click(cx.listener(move |app, _, _, cx| {
                            app.letter = Some(pick.clone());
                            cx.notify();
                        }))
                })),
        };

        v_flex()
            .gap_5()
            .child(
                h_flex()
                    .gap_3()
                    .items_center()
                    .child(
                        v_flex()
                            .flex_1()
                            .child(
                                h_flex()
                                    .gap_2()
                                    .items_center()
                                    .child(div().text_2xl().font_weight(FontWeight::SEMIBOLD).child(row.name.clone()))
                                    .child(Self::status_tag(row, self.snap.running)),
                            )
                            .child(
                                div()
                                    .text_sm()
                                    .text_color(theme.muted_foreground)
                                    .child(format!(
                                        "{}  ·  \\\\127.0.0.1\\{}",
                                        row.email.clone().unwrap_or_else(|| "email unknown".into()),
                                        row.name
                                    )),
                            ),
                    )
                    .child(
                        Button::new("signin-again")
                            .ghost()
                            .small()
                            .label("Sign in again")
                            .disabled(busy)
                            .on_click({
                                let name = name.clone();
                                cx.listener(move |app, _, _, cx| app.sign_in(name.clone(), None, cx))
                            }),
                    )
                    .child(
                        Button::new("signout")
                            .ghost()
                            .small()
                            .label("Sign out")
                            .disabled(busy)
                            .on_click({
                                let (name, letter) = (name.clone(), row.letter.clone());
                                cx.listener(move |app, _, _, cx| app.sign_out(name.clone(), letter.clone(), cx))
                            }),
                    ),
            )
            .when(row.signed_in == Some(false), |d| {
                d.child(
                    div()
                        .p_3()
                        .rounded(px(8.))
                        .bg(theme.danger.opacity(0.12))
                        .text_sm()
                        .child("Google no longer accepts this sign-in (it expires after 7 days while the app is in Testing). Click \"Sign in again\"; the drive keeps working without remounting."),
                )
            })
            .child(actions)
            .child(
                h_flex()
                    .gap_3()
                    .child(Self::card("Drive letter", row.letter.clone().unwrap_or_else(|| "-".into()), &theme))
                    .child(Self::card("Files seen", row.known_files.to_string(), &theme))
                    .child(Self::card("Waiting to upload", row.pending_uploads.to_string(), &theme))
                    .child(Self::card("Uploads", row.uploads.to_string(), &theme)),
            )
    }

    fn render_log(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let lines: Vec<String> = self.logs.0.lock().unwrap().iter().rev().take(8).rev().cloned().collect();
        v_flex()
            .h(px(150.))
            .flex_shrink_0()
            .p_3()
            .gap_0p5()
            .border_t_1()
            .border_color(theme.border)
            .bg(theme.secondary)
            .overflow_hidden()
            .child(div().text_xs().font_weight(FontWeight::SEMIBOLD).text_color(theme.muted_foreground).child("ACTIVITY"))
            .children(lines.into_iter().map(|l| {
                // Drop the timestamp column for readability.
                let short = l.split_once("  ").map(|(_, r)| r.trim().to_string()).unwrap_or(l);
                div().text_xs().font_family("Consolas").truncate().child(short)
            }))
    }
}

impl Render for DrivesApp {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let selected_row = self.selected.as_ref().and_then(|s| self.snap.rows.iter().find(|r| &r.name == s)).cloned();

        let main = if self.adding || (self.snap.rows.is_empty() && self.busy.is_none()) {
            self.render_add(cx).into_any_element()
        } else if let Some(row) = selected_row {
            self.render_drive(&row, cx).into_any_element()
        } else {
            div().text_color(theme.muted_foreground).child("Loading…").into_any_element()
        };

        let status = match (&self.busy, &self.message) {
            (Some(b), _) => Some((theme.muted_foreground, format!("{b}…"))),
            (None, Some((true, m))) => Some((theme.success, m.clone())),
            (None, Some((false, m))) => Some((theme.danger, m.clone())),
            _ => None,
        };

        h_flex()
            .size_full()
            .bg(theme.background)
            .text_color(theme.foreground)
            .child(self.render_sidebar(cx))
            .child(
                v_flex()
                    .flex_1()
                    .h_full()
                    .overflow_hidden()
                    .child(v_flex().flex_1().p_6().gap_4().overflow_hidden().child(main).when_some(status, |d, (color, text)| {
                        d.child(div().text_sm().text_color(color).child(text))
                    }))
                    .child(self.render_log(cx)),
            )
    }
}

fn main() {
    let logs = LogBuffer::default();
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "error,gdrive_nfs=info,gdrive_nfs_app=info".into()),
        )
        .with_ansi(false)
        .with_target(false)
        .with_writer(logs.clone())
        .init();

    // The NFS server and Google calls run on tokio; GPUI drives the window.
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build().expect("tokio runtime");
    let shared = Arc::new(Shared {
        rt: rt.handle().clone(),
        server: Mutex::new(None),
        bind: std::env::var("BIND").unwrap_or_else(|_| DEFAULT_BIND.into()),
    });

    let app_shared = shared.clone();
    gpui_kit::application().with_assets(gpui_kit::assets::Assets).run(move |cx| {
        gpui_kit::init(cx);
        Theme::change(ThemeMode::Dark, None, cx);
        let bounds = Bounds::centered(None, size(px(980.), px(640.)), cx);
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            titlebar: Some(TitlebarOptions { title: Some("gdrive-nfs".into()), ..Default::default() }),
            ..Default::default()
        };
        let (shared, logs) = (app_shared.clone(), logs.clone());
        gpui_kit::open_window(options, cx, move |window, cx| cx.new(|cx| DrivesApp::new(shared, logs, window, cx)))
            .detach_and_log_err(cx);
        cx.activate(true);
    });

    // Window closed: upload anything pending and release the drive letters.
    rt.block_on(async {
        let running = shared.server.lock().unwrap().is_some();
        for (letter, _) in mounts::mounted().into_iter().filter(|_| running && shared.bind == DEFAULT_BIND) {
            let _ = mounts::unmount(&letter);
        }
        let s = shared.server.lock().unwrap().take();
        if let Some(s) = s {
            s.stop().await;
        }
    });
}
