//! The running NFS server: drives, background upload/refresh tasks, and a clean shutdown.
//! Used by both the command line (`gdrive-nfs serve`) and the desktop app.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use anyhow::{bail, Context, Result};
use nfsserve::tcp::{NFSTcp, NFSTcpListener};
use opendal::layers::{RetryLayer, TimeoutLayer};
use opendal::{services, Operator};
use tokio::task::JoinHandle;

use crate::fs::DriveFs;
use crate::login;
use crate::multi::{MultiFs, Shared};

pub const DEFAULT_BIND: &str = "127.0.0.1:111";

const FLUSH_EVERY: Duration = Duration::from_millis(500);
const WATCH_EVERY: Duration = Duration::from_secs(3);
const SWEEP_EVERY: Duration = Duration::from_secs(30);
const HEALTH_EVERY: Duration = Duration::from_secs(15 * 60);
const STATUS_EVERY: Duration = Duration::from_secs(10 * 60);

pub enum Backend {
    /// Every signed-in Google account.
    Gdrive,
    /// Local folders, for testing: (name, folder).
    Local(Vec<(String, String)>),
}

/// What the desktop app shows for one drive.
#[derive(Clone, Debug)]
pub struct DriveInfo {
    pub name: String,
    pub email: Option<String>,
    /// None until the first sign-in check has finished.
    pub signed_in: Option<bool>,
    pub known_files: usize,
    pub pending_uploads: usize,
    pub uploads: u64,
}

fn layered(op: Operator) -> Operator {
    op.layer(TimeoutLayer::default().with_timeout(Duration::from_secs(60)).with_io_timeout(Duration::from_secs(60)))
        // Retries transient failures (network blips, 429/5xx from Google) with backoff.
        .layer(RetryLayer::new().with_jitter().with_max_times(5))
}

fn gdrive_operator(c: &login::Credentials) -> Result<Operator> {
    let b = services::Gdrive::default()
        .root("/")
        .refresh_token(&c.refresh_token)
        .client_id(&c.client_id)
        .client_secret(&c.client_secret);
    Ok(layered(Operator::new(b)?))
}

fn spool_root() -> PathBuf {
    std::env::var_os("SPOOL_DIR").map(PathBuf::from).unwrap_or_else(|| std::env::temp_dir().join("gdrive-nfs-spool"))
}

pub fn unsaved_dir() -> PathBuf {
    login::accounts_dir().parent().unwrap().join("unsaved")
}

/// One known account file: when it last changed, its email, and whether its sign-in last worked.
struct Watched {
    modified: Option<SystemTime>,
    email: Option<String>,
    healthy: Option<bool>,
}

type WatchMap = Arc<Mutex<HashMap<String, Watched>>>;

async fn check_signin(name: &str, creds: &login::Credentials) -> bool {
    match login::access_token(creds).await {
        Ok(_) => true,
        Err(e) => {
            tracing::error!("[{name}] {e:#}. Sign in again with: gdrive-nfs login {name}");
            false
        }
    }
}

/// Adds drives for new accounts and swaps in new sign-ins when an account file changes.
async fn sync_accounts(multi: &MultiFs, watched: &WatchMap) {
    let accounts = match login::list_accounts() {
        Ok(a) => a,
        Err(e) => {
            tracing::warn!("could not read accounts: {e:#}");
            return;
        }
    };
    for a in accounts {
        let modified = login::modified(&a.path);
        let known = watched.lock().unwrap().get(&a.name).map(|w| w.modified);
        match (known, multi.get(&a.name)) {
            (Some(m), Some(fs)) => {
                if m == modified {
                    continue;
                }
                match gdrive_operator(&a.creds) {
                    Ok(op) => {
                        fs.set_operator(op);
                        fs.set_credentials(a.creds.clone());
                        let ok = check_signin(&a.name, &a.creds).await;
                        if let Some(w) = watched.lock().unwrap().get_mut(&a.name) {
                            *w = Watched { modified, email: a.creds.email.clone(), healthy: Some(ok) };
                        }
                        tracing::info!("[{}] picked up the new sign-in{}", a.name, if ok { "" } else { " (but it does not work)" });
                    }
                    Err(e) => tracing::error!("[{}] bad account file: {e:#}", a.name),
                }
            }
            _ => {
                let op = match gdrive_operator(&a.creds) {
                    Ok(op) => op,
                    Err(e) => {
                        tracing::error!("[{}] bad account file: {e:#}", a.name);
                        continue;
                    }
                };
                let fs = match DriveFs::new(&a.name, op, spool_root().join(&a.name)) {
                    Ok(fs) => fs,
                    Err(e) => {
                        tracing::error!("[{}] could not create spool folder: {e}", a.name);
                        continue;
                    }
                };
                fs.set_credentials(a.creds.clone());
                multi.add(Arc::new(fs));
                watched
                    .lock()
                    .unwrap()
                    .insert(a.name.clone(), Watched { modified, email: a.creds.email.clone(), healthy: None });
                let ok = check_signin(&a.name, &a.creds).await;
                if let Some(w) = watched.lock().unwrap().get_mut(&a.name) {
                    w.healthy = Some(ok);
                }
                tracing::info!(
                    "[{}] drive ready{}: \\\\127.0.0.1\\{}{}",
                    a.name,
                    a.creds.email.as_deref().map(|e| format!(" ({e})")).unwrap_or_default(),
                    a.name,
                    if ok { "" } else { " -- NOT SIGNED IN" }
                );
            }
        }
    }
}

async fn health_check(multi: &MultiFs, watched: &WatchMap) {
    for fs in multi.drives() {
        let Ok(Some(a)) = login::load_account(&fs.name) else { continue };
        let ok = check_signin(&a.name, &a.creds).await;
        if let Some(w) = watched.lock().unwrap().get_mut(&a.name) {
            if ok && w.healthy == Some(false) {
                tracing::info!("[{}] sign-in works again", a.name);
            }
            w.healthy = Some(ok);
        }
    }
}

pub struct Server {
    pub bind: String,
    multi: Arc<MultiFs>,
    watched: WatchMap,
    listener: Option<JoinHandle<std::io::Result<()>>>,
    background: Vec<JoinHandle<()>>,
}

impl Server {
    /// Bind the port, load the drives and start the background tasks. Must run inside tokio.
    pub async fn start(bind: &str, backend: Backend) -> Result<Server> {
        let multi = Arc::new(MultiFs::default());
        // Bind first: a second copy must fail here, before it touches the first copy's spool files.
        let listener = NFSTcpListener::bind(bind, Shared(multi.clone())).await.with_context(|| {
            format!("could not listen on {bind} (is gdrive-nfs, or Windows' own NFS server, already running?)")
        })?;
        let watched: WatchMap = Arc::default();
        let gdrive = matches!(backend, Backend::Gdrive);
        match backend {
            Backend::Gdrive => {
                sync_accounts(&multi, &watched).await;
                if multi.drives().is_empty() {
                    tracing::warn!("no accounts yet; add one (picked up without a restart)");
                }
            }
            Backend::Local(dirs) => {
                for (name, dir) in dirs {
                    login::check_name(&name)?;
                    let op = Operator::new(services::Fs::default().root(&dir))?;
                    multi.add(Arc::new(DriveFs::new(&name, op, spool_root().join(&name))?));
                    tracing::info!("[{name}] local folder {dir}: \\\\127.0.0.1\\{name}");
                }
            }
        }
        tracing::info!("serving over NFSv3 on {bind}");

        let listener = tokio::spawn(async move { listener.handle_forever().await });
        let mut background = Vec::new();
        {
            let multi = multi.clone();
            background.push(tokio::spawn(async move {
                let mut t = tokio::time::interval(FLUSH_EVERY);
                t.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                loop {
                    t.tick().await;
                    for fs in multi.drives() {
                        fs.flush(false, None).await;
                    }
                }
            }));
        }
        {
            let (multi, watched) = (multi.clone(), watched.clone());
            background.push(tokio::spawn(async move {
                let now = tokio::time::Instant::now;
                let (mut last_sweep, mut last_health, mut last_status) = (now(), now(), now());
                loop {
                    tokio::time::sleep(WATCH_EVERY).await;
                    if gdrive {
                        sync_accounts(&multi, &watched).await;
                    }
                    if last_sweep.elapsed() >= SWEEP_EVERY {
                        last_sweep = now();
                        multi.drives().iter().for_each(|d| d.sweep());
                    }
                    if gdrive && last_health.elapsed() >= HEALTH_EVERY {
                        last_health = now();
                        health_check(&multi, &watched).await;
                    }
                    if last_status.elapsed() >= STATUS_EVERY {
                        last_status = now();
                        multi.drives().iter().for_each(|d| tracing::info!("{}", d.status()));
                    }
                }
            }));
        }
        Ok(Server { bind: bind.to_string(), multi, watched, listener: Some(listener), background })
    }

    pub fn drives(&self) -> Vec<DriveInfo> {
        let watched = self.watched.lock().unwrap();
        self.multi
            .drives()
            .iter()
            .map(|d| {
                let (known_files, pending_uploads, uploads) = d.counts();
                let w = watched.get(&d.name);
                DriveInfo {
                    name: d.name.clone(),
                    email: w.and_then(|w| w.email.clone()),
                    // Local test drives have no sign-in.
                    signed_in: if watched.is_empty() { Some(true) } else { w.and_then(|w| w.healthy) },
                    known_files,
                    pending_uploads,
                    uploads,
                }
            })
            .collect()
    }

    /// Resolves if the NFS listener stops by itself (an error).
    pub async fn failed(&mut self) -> Result<()> {
        match self.listener.as_mut() {
            Some(l) => {
                l.await??;
                bail!("NFS server stopped")
            }
            None => std::future::pending().await,
        }
    }

    /// Stop serving, upload every pending change (keeping a copy of anything that fails),
    /// and remove temporary files.
    pub async fn stop(mut self) {
        if let Some(l) = self.listener.take() {
            l.abort();
        }
        for t in self.background.drain(..) {
            t.abort();
        }
        for fs in self.multi.drives() {
            let mut ok = false;
            for _ in 0..3 {
                if fs.flush(true, None).await {
                    ok = true;
                    break;
                }
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
            if !ok {
                let dest = unsaved_dir().join(&fs.name);
                for f in fs.save_unflushed(&dest) {
                    tracing::error!("[{}] could not upload {f}; kept a copy in {}", fs.name, dest.display());
                }
            }
            tracing::info!("{}", fs.status());
            fs.cleanup_spool();
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        if let Some(l) = self.listener.take() {
            l.abort();
        }
        for t in &self.background {
            t.abort();
        }
    }
}
