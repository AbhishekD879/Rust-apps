//! The NFS filesystem: maps NFS file ids to paths and serves them from an OpenDAL operator.
//!
//! - Reads are served in CHUNK-sized ranges through a byte-bounded LRU cache, with read-ahead.
//! - Writes go to a spool file on local disk (never whole files in RAM) and are uploaded in
//!   streamed chunks once the file has been idle for FLUSH_IDLE.
//! - Directory listings and attributes are cached for CACHE_TTL. A stale attribute is refreshed
//!   by re-listing the parent folder (one API call for all siblings), and concurrent identical
//!   listings / chunk downloads are merged into one backend call.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use bytes::Bytes;
use nfsserve::nfs::{
    fattr3, fileid3, filename3, ftype3, nfspath3, nfsstat3, nfstime3, sattr3, set_size3, specdata3,
};
use nfsserve::vfs::{DirEntry, NFSFileSystem, ReadDirResult, VFSCapabilities};
use opendal::{ErrorKind, Operator};

use crate::cache::{ChunkCache, ChunkKey, KeyedLocks};

const ROOT_ID: fileid3 = 1;
const CACHE_TTL: Duration = Duration::from_secs(10);
const FLUSH_IDLE: Duration = Duration::from_secs(2);
/// Download granularity for reads (and read-ahead).
const CHUNK: u64 = 4 * 1024 * 1024;
/// Upload/download granularity when moving whole files between Drive and the spool.
const TRANSFER: u64 = 8 * 1024 * 1024;
/// Memory budget for cached read chunks, shared by all drives.
const READ_CACHE_BYTES: usize = 128 * 1024 * 1024;

/// One read cache for every drive, so adding accounts does not multiply memory use.
static READ_CACHE: std::sync::LazyLock<Arc<Mutex<ChunkCache>>> =
    std::sync::LazyLock::new(|| Arc::new(Mutex::new(ChunkCache::new(READ_CACHE_BYTES))));
/// Gives each drive its own range of cache keys.
static NEXT_CACHE_NS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

#[derive(Clone)]
struct Node {
    /// Path relative to the backend root, no leading/trailing slash. Root is "".
    path: String,
    is_dir: bool,
    parent: fileid3,
}

struct Listing {
    /// (name, id), sorted by name.
    entries: Arc<Vec<(String, fileid3)>>,
    at: Instant,
}

/// A file with local changes not yet uploaded. Its content lives in a spool file on disk.
struct Dirty {
    file: Arc<File>,
    spool: PathBuf,
    size: u64,
    /// Bumped on every change; an upload only clears the entry if nothing changed meanwhile.
    version: u64,
    last_write: Instant,
    mtime: SystemTime,
    failures: u32,
    retry_at: Instant,
}

/// A Google Docs/Sheets/Slides/... file. These have no bytes to download, so they are shown as a
/// read-only Internet Shortcut ("Name (Google Doc).url") that opens the document in the browser.
#[derive(Clone)]
struct Native {
    /// The document's real path on Drive (the node path is the shortcut's name).
    real_path: String,
    /// Drive file id, looked up the first time the shortcut is read.
    drive_id: Option<String>,
}

/// Every shortcut has this exact size, so its size is known before the Drive id is looked up.
const SHORTCUT_LEN: u64 = 512;

/// "application/vnd.google-apps.spreadsheet" -> "Google Sheet".
fn native_label(mime: &str) -> &'static str {
    match mime.rsplit('.').next().unwrap_or("") {
        "document" => "Google Doc",
        "spreadsheet" => "Google Sheet",
        "presentation" => "Google Slides",
        "form" => "Google Form",
        "drawing" => "Google Drawing",
        "site" => "Google Site",
        "map" => "Google My Map",
        "jam" => "Jamboard",
        "script" => "Apps Script",
        "shortcut" => "Drive shortcut",
        _ => "Google file",
    }
}

fn is_native(meta: &opendal::Metadata) -> bool {
    meta.content_type().is_some_and(|m| m.starts_with("application/vnd.google-apps.") && !m.ends_with(".folder"))
}

#[cfg(test)]
mod shortcut_tests {
    use super::*;

    #[test]
    fn shortcut_is_fixed_size_and_valid() {
        let s = shortcut_bytes("https://drive.google.com/open?id=abc123");
        assert_eq!(s.len() as u64, SHORTCUT_LEN);
        let text = String::from_utf8(s).unwrap();
        assert!(text.starts_with("[InternetShortcut]\r\nURL=https://drive.google.com/open?id=abc123\r\n"));
        assert_eq!(shortcut_bytes(&"x".repeat(2000)).len() as u64, SHORTCUT_LEN);
    }

    #[test]
    fn labels() {
        assert_eq!(native_label("application/vnd.google-apps.spreadsheet"), "Google Sheet");
        assert_eq!(native_label("application/vnd.google-apps.document"), "Google Doc");
        assert_eq!(native_label("application/vnd.google-apps.something-new"), "Google file");
    }
}

/// The .url file content for a Google document, padded with blank lines to SHORTCUT_LEN.
fn shortcut_bytes(url: &str) -> Vec<u8> {
    let mut s = format!("[InternetShortcut]\r\nURL={url}\r\n").into_bytes();
    s.truncate(SHORTCUT_LEN as usize - 2);
    while s.len() + 2 <= SHORTCUT_LEN as usize {
        s.extend_from_slice(b"\r\n");
    }
    s.resize(SHORTCUT_LEN as usize, b' ');
    s
}

#[derive(Default)]
struct State {
    nodes: HashMap<fileid3, Node>,
    by_path: HashMap<String, fileid3>,
    next_id: fileid3,
    attrs: HashMap<fileid3, (fattr3, Instant)>,
    listings: HashMap<fileid3, Listing>,
    dirty: HashMap<fileid3, Dirty>,
    native: HashMap<fileid3, Native>,
}

impl State {
    fn id_for(&mut self, path: &str, is_dir: bool, parent: fileid3) -> fileid3 {
        if let Some(&id) = self.by_path.get(path) {
            if let Some(n) = self.nodes.get_mut(&id) {
                n.is_dir = is_dir;
                n.parent = parent;
            }
            return id;
        }
        let id = self.next_id;
        self.next_id += 1;
        self.nodes.insert(id, Node { path: path.to_string(), is_dir, parent });
        self.by_path.insert(path.to_string(), id);
        id
    }

    fn listing_insert(&mut self, dirid: fileid3, name: &str, id: fileid3) {
        if let Some(l) = self.listings.get_mut(&dirid) {
            let v = Arc::make_mut(&mut l.entries);
            v.retain(|(n, _)| n != name);
            let pos = v.partition_point(|(n, _)| n.as_str() < name);
            v.insert(pos, (name.to_string(), id));
        }
    }

    fn listing_remove(&mut self, dirid: fileid3, name: &str) {
        if let Some(l) = self.listings.get_mut(&dirid) {
            Arc::make_mut(&mut l.entries).retain(|(n, _)| n != name);
        }
    }
}

/// Counters for the status log.
#[derive(Default)]
pub struct Stats {
    pub api_lists: std::sync::atomic::AtomicU64,
    pub api_stats: std::sync::atomic::AtomicU64,
    pub api_reads: std::sync::atomic::AtomicU64,
    pub uploads: std::sync::atomic::AtomicU64,
    pub cache_hits: std::sync::atomic::AtomicU64,
}

fn bump(c: &std::sync::atomic::AtomicU64) {
    c.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}

pub struct DriveFs {
    pub name: String,
    op: RwLock<Operator>,
    spool_dir: PathBuf,
    state: Mutex<State>,
    list_locks: KeyedLocks<fileid3>,
    dirty_locks: KeyedLocks<fileid3>,
    chunk_locks: Arc<KeyedLocks<ChunkKey>>,
    cache: Arc<Mutex<ChunkCache>>,
    /// Added to file ids in cache keys (file ids are only unique within one drive).
    cache_ns: u64,
    /// Serialises background flush passes (one pass at a time).
    flush_lock: tokio::sync::Mutex<()>,
    /// Held while one file is uploading, so deleting or renaming that file waits for it, and
    /// only for it (not for every other upload in the queue).
    upload_locks: KeyedLocks<fileid3>,
    /// Sign-in used to look up Drive ids for Google-document shortcuts (None for local test drives).
    creds: RwLock<Option<crate::login::Credentials>>,
    token: tokio::sync::Mutex<Option<(String, Instant)>>,
    pub stats: Arc<Stats>,
}

fn join(dir: &str, name: &str) -> String {
    if dir.is_empty() { name.to_string() } else { format!("{dir}/{name}") }
}

fn op_path(node: &Node) -> String {
    if node.path.is_empty() {
        "/".to_string()
    } else if node.is_dir {
        format!("{}/", node.path)
    } else {
        node.path.clone()
    }
}

fn name_str(name: &filename3) -> Result<String, nfsstat3> {
    let s = std::str::from_utf8(&name.0).map_err(|_| nfsstat3::NFS3ERR_INVAL)?;
    if s.is_empty() || s == "." || s == ".." || s.contains('/') {
        return Err(nfsstat3::NFS3ERR_INVAL);
    }
    Ok(s.to_string())
}

fn is_auth_error(e: &opendal::Error) -> bool {
    let s = e.to_string();
    e.kind() == ErrorKind::PermissionDenied || s.contains("refresh token") || s.contains("invalid_grant") || s.contains("401")
}

fn to_nfstime(t: SystemTime) -> nfstime3 {
    let d = t.duration_since(UNIX_EPOCH).unwrap_or_default();
    nfstime3 { seconds: d.as_secs() as u32, nseconds: d.subsec_nanos() }
}

fn make_attr(id: fileid3, is_dir: bool, size: u64, mtime: SystemTime) -> fattr3 {
    let t = to_nfstime(mtime);
    fattr3 {
        ftype: if is_dir { ftype3::NF3DIR } else { ftype3::NF3REG },
        // Windows mounts as an anonymous user, so anything narrower makes files read-only there.
        mode: if is_dir { 0o777 } else { 0o666 },
        nlink: 1,
        uid: 0,
        gid: 0,
        size,
        used: size,
        rdev: specdata3::default(),
        fsid: 0,
        fileid: id,
        atime: t,
        mtime: t,
        ctime: t,
    }
}

fn meta_attr(id: fileid3, is_dir: bool, meta: &opendal::Metadata) -> fattr3 {
    let mtime = meta.last_modified().map(SystemTime::from).unwrap_or(UNIX_EPOCH);
    make_attr(id, is_dir, if is_dir { 0 } else { meta.content_length() }, mtime)
}

/// Changes whenever size or mtime change, so cached chunks of an older version are never used.
fn stamp(a: &fattr3) -> u64 {
    (a.mtime.seconds as u64) << 32 ^ a.mtime.nseconds as u64 ^ a.size.rotate_left(17)
}

// ---- positional file IO on the spool (thread-safe, no shared cursor) ----

#[cfg(windows)]
fn pwrite(f: &File, buf: &[u8], off: u64) -> std::io::Result<()> {
    use std::os::windows::fs::FileExt;
    let mut done = 0;
    while done < buf.len() {
        done += f.seek_write(&buf[done..], off + done as u64)?;
    }
    Ok(())
}

#[cfg(windows)]
fn pread(f: &File, buf: &mut [u8], off: u64) -> std::io::Result<usize> {
    use std::os::windows::fs::FileExt;
    let mut done = 0;
    while done < buf.len() {
        let n = f.seek_read(&mut buf[done..], off + done as u64)?;
        if n == 0 {
            break;
        }
        done += n;
    }
    Ok(done)
}

#[cfg(unix)]
fn pwrite(f: &File, buf: &[u8], off: u64) -> std::io::Result<()> {
    std::os::unix::fs::FileExt::write_all_at(f, buf, off)
}

#[cfg(unix)]
fn pread(f: &File, buf: &mut [u8], off: u64) -> std::io::Result<usize> {
    use std::os::unix::fs::FileExt;
    let mut done = 0;
    while done < buf.len() {
        let n = f.read_at(&mut buf[done..], off + done as u64)?;
        if n == 0 {
            break;
        }
        done += n;
    }
    Ok(done)
}

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> std::io::Result<T> + Send + 'static) -> Result<T, nfsstat3> {
    match tokio::task::spawn_blocking(f).await {
        Ok(Ok(v)) => Ok(v),
        Ok(Err(e)) => {
            tracing::error!("spool io error: {e}");
            Err(nfsstat3::NFS3ERR_IO)
        }
        Err(_) => Err(nfsstat3::NFS3ERR_IO),
    }
}

/// Download one chunk, merging concurrent requests for the same chunk.
async fn fetch_chunk(
    op: Operator,
    cache: Arc<Mutex<ChunkCache>>,
    locks: Arc<KeyedLocks<ChunkKey>>,
    stats: Arc<Stats>,
    path: String,
    key: ChunkKey,
    size: u64,
) -> Result<Bytes, opendal::Error> {
    if let Some(b) = cache.lock().unwrap().get(&key) {
        bump(&stats.cache_hits);
        return Ok(b);
    }
    let _g = locks.lock(key).await;
    if let Some(b) = cache.lock().unwrap().get(&key) {
        bump(&stats.cache_hits);
        return Ok(b);
    }
    let start = key.2 * CHUNK;
    let end = (start + CHUNK).min(size);
    bump(&stats.api_reads);
    let data = op.read_with(&path).range(start..end).await?.to_bytes();
    cache.lock().unwrap().put(key, data.clone());
    Ok(data)
}

impl DriveFs {
    pub fn new(name: &str, op: Operator, spool_dir: PathBuf) -> std::io::Result<Self> {
        // Leftovers of an earlier run are unreachable; start clean.
        let _ = std::fs::remove_dir_all(&spool_dir);
        std::fs::create_dir_all(&spool_dir)?;
        let mut st = State { next_id: ROOT_ID + 1, ..Default::default() };
        st.nodes.insert(ROOT_ID, Node { path: String::new(), is_dir: true, parent: ROOT_ID });
        st.by_path.insert(String::new(), ROOT_ID);
        Ok(DriveFs {
            name: name.to_string(),
            op: RwLock::new(op),
            spool_dir,
            state: Mutex::new(st),
            list_locks: KeyedLocks::default(),
            dirty_locks: KeyedLocks::default(),
            chunk_locks: Arc::new(KeyedLocks::default()),
            cache: READ_CACHE.clone(),
            cache_ns: NEXT_CACHE_NS.fetch_add(1, std::sync::atomic::Ordering::Relaxed) << 40,
            flush_lock: tokio::sync::Mutex::new(()),
            upload_locks: KeyedLocks::default(),
            creds: RwLock::new(None),
            token: tokio::sync::Mutex::new(None),
            stats: Arc::new(Stats::default()),
        })
    }

    /// Give the drive its sign-in, used to open Google documents in the browser.
    pub fn set_credentials(&self, creds: crate::login::Credentials) {
        *self.creds.write().unwrap() = Some(creds);
        if let Ok(mut t) = self.token.try_lock() {
            *t = None;
        }
    }

    async fn access_token(&self) -> Option<String> {
        let creds = self.creds.read().unwrap().clone()?;
        let mut t = self.token.lock().await;
        if let Some((tok, at)) = t.as_ref()
            && at.elapsed() < Duration::from_secs(45 * 60)
        {
            return Some(tok.clone());
        }
        let tok = crate::login::access_token(&creds).await.ok()?;
        *t = Some((tok.clone(), Instant::now()));
        Some(tok)
    }

    /// Drive file id of `path` ("a/b/Doc"), found by walking the folders from My Drive.
    async fn drive_id(&self, path: &str) -> Option<String> {
        let token = self.access_token().await?;
        let client = reqwest::Client::builder().timeout(Duration::from_secs(20)).build().ok()?;
        let mut parent = "root".to_string();
        for seg in path.split('/').filter(|s| !s.is_empty()) {
            let name = seg.replace('\\', "\\\\").replace('\'', "\\'");
            let q = format!("name = '{name}' and '{parent}' in parents and trashed = false");
            let v: serde_json::Value = client
                .get("https://www.googleapis.com/drive/v3/files")
                .bearer_auth(&token)
                .query(&[("q", q.as_str()), ("fields", "files(id)"), ("pageSize", "1"), ("supportsAllDrives", "true"), ("includeItemsFromAllDrives", "true")])
                .send()
                .await
                .ok()?
                .json()
                .await
                .ok()?;
            parent = v["files"][0]["id"].as_str()?.to_string();
        }
        Some(parent)
    }

    /// Content of a Google-document shortcut: opens the document itself, or a Drive search for it.
    async fn shortcut_content(&self, id: fileid3) -> Result<Vec<u8>, nfsstat3> {
        let native = self.state.lock().unwrap().native.get(&id).cloned().ok_or(nfsstat3::NFS3ERR_STALE)?;
        let drive_id = match native.drive_id {
            Some(d) => Some(d),
            None => {
                let found = self.drive_id(&native.real_path).await;
                if let (Some(d), Some(n)) = (&found, self.state.lock().unwrap().native.get_mut(&id)) {
                    n.drive_id = Some(d.clone());
                }
                found
            }
        };
        let url = match drive_id {
            Some(d) => format!("https://drive.google.com/open?id={d}"),
            None => {
                let name = native.real_path.rsplit('/').next().unwrap_or(&native.real_path);
                let q: String = name.bytes().map(|b| if b.is_ascii_alphanumeric() { (b as char).to_string() } else { format!("%{b:02X}") }).collect();
                format!("https://drive.google.com/drive/search?q={q}")
            }
        };
        Ok(shortcut_bytes(&url))
    }

    fn native_of(&self, id: fileid3) -> Option<Native> {
        self.state.lock().unwrap().native.get(&id).cloned()
    }

    /// Rename or move a folder. Drive moves it by id, contents included, so here only the
    /// paths of the folder and of everything known below it change.
    #[allow(clippy::too_many_arguments)]
    async fn rename_dir(
        &self,
        id: fileid3,
        node: &Node,
        from_dirid: fileid3,
        from_name: &str,
        to_dirid: fileid3,
        to_name: &str,
        to_path: String,
    ) -> Result<(), nfsstat3> {
        // Uploads inside the folder use paths: if any are pending, let the running upload pass
        // finish and hold new ones off. A folder with nothing pending (e.g. a new, empty
        // "New folder" being named) does not wait for unrelated uploads.
        let has_pending = {
            let st = self.state.lock().unwrap();
            let prefix = format!("{}/", node.path);
            st.dirty.keys().any(|d| st.nodes.get(d).is_some_and(|n| n.path.starts_with(&prefix)))
        };
        let _f = if has_pending { Some(self.flush_lock.lock().await) } else { None };
        // A folder path without the trailing slash passes OpenDAL's file-path check; the Drive
        // service resolves it by name and moves the folder itself.
        self.op().rename(&node.path, &to_path).await.map_err(|e| {
            tracing::warn!("[{}] could not rename folder {} -> {to_path}: {e}", self.name, node.path);
            self.map_err(e)
        })?;
        let old = node.path.clone();
        let prefix = format!("{old}/");
        let mut st = self.state.lock().unwrap();
        let moved: Vec<(String, fileid3)> =
            st.by_path.iter().filter(|(p, _)| **p == old || p.starts_with(&prefix)).map(|(p, i)| (p.clone(), *i)).collect();
        for (p, i) in moved {
            let new_path = format!("{to_path}{}", &p[old.len()..]);
            st.by_path.remove(&p);
            st.by_path.insert(new_path.clone(), i);
            if let Some(n) = st.nodes.get_mut(&i) {
                n.path = new_path;
            }
            if let Some(n) = st.native.get_mut(&i) {
                n.real_path = format!("{to_path}{}", &n.real_path[old.len()..]);
            }
        }
        if let Some(n) = st.nodes.get_mut(&id) {
            n.parent = to_dirid;
        }
        st.attrs.remove(&id);
        st.listing_remove(from_dirid, from_name);
        st.listing_insert(to_dirid, to_name, id);
        Ok(())
    }

    fn op(&self) -> Operator {
        self.op.read().unwrap().clone()
    }

    /// Swap in a new operator (e.g. after the account signed in again).
    pub fn set_operator(&self, op: Operator) {
        *self.op.write().unwrap() = op;
        let mut st = self.state.lock().unwrap();
        st.listings.clear();
        st.attrs.clear();
    }

    fn map_err(&self, e: opendal::Error) -> nfsstat3 {
        if is_auth_error(&e) {
            tracing::error!(
                "[{}] Google rejected the saved sign-in ({e}). Run: gdrive-nfs login {}",
                self.name, self.name
            );
            return nfsstat3::NFS3ERR_ACCES;
        }
        tracing::warn!("[{}] backend error: {e}", self.name);
        match e.kind() {
            ErrorKind::NotFound => nfsstat3::NFS3ERR_NOENT,
            ErrorKind::PermissionDenied => nfsstat3::NFS3ERR_ACCES,
            ErrorKind::AlreadyExists => nfsstat3::NFS3ERR_EXIST,
            ErrorKind::IsADirectory => nfsstat3::NFS3ERR_ISDIR,
            ErrorKind::NotADirectory => nfsstat3::NFS3ERR_NOTDIR,
            ErrorKind::Unsupported => nfsstat3::NFS3ERR_NOTSUPP,
            ErrorKind::RateLimited => nfsstat3::NFS3ERR_JUKEBOX,
            _ => nfsstat3::NFS3ERR_IO,
        }
    }

    fn node(&self, id: fileid3) -> Result<Node, nfsstat3> {
        self.state.lock().unwrap().nodes.get(&id).cloned().ok_or(nfsstat3::NFS3ERR_STALE)
    }

    /// Children of a directory (cached; one shared backend call when stale).
    async fn children(&self, dirid: fileid3) -> Result<Arc<Vec<(String, fileid3)>>, nfsstat3> {
        let fresh = |st: &State| st.listings.get(&dirid).filter(|l| l.at.elapsed() < CACHE_TTL).map(|l| l.entries.clone());
        if let Some(e) = fresh(&self.state.lock().unwrap()) {
            return Ok(e);
        }
        let dir = self.node(dirid)?;
        if !dir.is_dir {
            return Err(nfsstat3::NFS3ERR_NOTDIR);
        }
        let _g = self.list_locks.lock(dirid).await;
        if let Some(e) = fresh(&self.state.lock().unwrap()) {
            return Ok(e);
        }
        let dir_op = op_path(&dir);
        bump(&self.stats.api_lists);
        let list = self.op().list(&dir_op).await.map_err(|e| self.map_err(e))?;
        let now = Instant::now();
        let mut st = self.state.lock().unwrap();
        let mut seen = HashSet::new();
        let mut entries = Vec::with_capacity(list.len());
        for e in &list {
            if e.path().trim_start_matches('/') == dir_op.trim_start_matches('/') {
                continue; // some backends include the directory itself
            }
            let name = e.name().trim_end_matches('/');
            let is_dir = e.metadata().is_dir();
            let native = !is_dir && is_native(e.metadata());
            // Google documents have no file to download: show a shortcut that opens them.
            let shown = if native {
                format!("{name} ({}).url", native_label(e.metadata().content_type().unwrap_or("")))
            } else {
                name.to_string()
            };
            // Google Drive allows duplicate names in one folder; only the first is reachable by path.
            if name.is_empty() || !seen.insert(shown.clone()) {
                continue;
            }
            let id = st.id_for(&join(&dir.path, &shown), is_dir, dirid);
            if native {
                let real_path = join(&dir.path, name);
                let known = st.native.get(&id).filter(|n| n.real_path == real_path).and_then(|n| n.drive_id.clone());
                st.native.insert(id, Native { real_path, drive_id: known });
                let mtime = e.metadata().last_modified().map(SystemTime::from).unwrap_or(UNIX_EPOCH);
                let mut a = make_attr(id, false, SHORTCUT_LEN, mtime);
                a.mode = 0o444;
                st.attrs.insert(id, (a, now));
            } else if !st.dirty.contains_key(&id) {
                st.attrs.insert(id, (meta_attr(id, is_dir, e.metadata()), now));
            }
            entries.push((shown, id));
        }
        // Files created here but not uploaded yet still belong in the listing.
        let pending: Vec<(String, fileid3)> = st
            .dirty
            .keys()
            .filter_map(|id| st.nodes.get(id).filter(|n| n.parent == dirid).map(|n| (n.path.clone(), *id)))
            .collect();
        for (path, id) in pending {
            let name = path.rsplit('/').next().unwrap_or(&path).to_string();
            if seen.insert(name.clone()) {
                entries.push((name, id));
            }
        }
        entries.sort_by(|a, b| a.0.cmp(&b.0));
        let entries = Arc::new(entries);
        st.listings.insert(dirid, Listing { entries: entries.clone(), at: now });
        Ok(entries)
    }

    fn cached_attr(&self, id: fileid3) -> Option<fattr3> {
        let st = self.state.lock().unwrap();
        if let Some(d) = st.dirty.get(&id) {
            return Some(make_attr(id, false, d.size, d.mtime));
        }
        st.attrs.get(&id).filter(|(_, at)| at.elapsed() < CACHE_TTL).map(|(a, _)| *a)
    }

    fn invalidate_file(&self, id: fileid3) {
        self.cache.lock().unwrap().remove_file(self.cache_ns | id);
    }

    /// Make sure `id` has a spool file. Downloads the current content unless `truncate`.
    async fn ensure_dirty(&self, id: fileid3, truncate: bool) -> Result<(), nfsstat3> {
        if self.state.lock().unwrap().dirty.contains_key(&id) {
            return Ok(());
        }
        let _g = self.dirty_locks.lock(id).await;
        if self.state.lock().unwrap().dirty.contains_key(&id) {
            return Ok(());
        }
        let node = self.node(id)?;
        if node.is_dir {
            return Err(nfsstat3::NFS3ERR_ISDIR);
        }
        if self.native_of(id).is_some() {
            return Err(nfsstat3::NFS3ERR_ACCES); // Google documents are edited in the browser
        }
        let spool = self.spool_dir.join(id.to_string());
        let sp = spool.clone();
        let file = Arc::new(blocking(move || File::options().read(true).write(true).create(true).truncate(true).open(sp)).await?);
        let mut size = 0;
        if !truncate {
            let op = self.op();
            match op.stat(&node.path).await {
                Ok(meta) => {
                    size = meta.content_length();
                    if size > 0 {
                        let reader = op.reader(&node.path).await.map_err(|e| self.map_err(e))?;
                        let mut off = 0;
                        while off < size {
                            let end = (off + TRANSFER).min(size);
                            let buf = reader.read(off..end).await.map_err(|e| self.map_err(e))?.to_bytes();
                            let f = file.clone();
                            blocking(move || pwrite(&f, &buf, off)).await?;
                            off = end;
                        }
                    }
                }
                Err(e) if e.kind() == ErrorKind::NotFound => {}
                Err(e) => return Err(self.map_err(e)),
            }
        }
        let now = Instant::now();
        self.state.lock().unwrap().dirty.insert(
            id,
            Dirty { file, spool, size, version: 0, last_write: now, mtime: SystemTime::now(), failures: 0, retry_at: now },
        );
        Ok(())
    }

    fn touch_dirty(&self, id: fileid3, new_size: Option<u64>, grow_to: Option<u64>) -> Result<fattr3, nfsstat3> {
        let mut st = self.state.lock().unwrap();
        let d = st.dirty.get_mut(&id).ok_or(nfsstat3::NFS3ERR_IO)?;
        if let Some(s) = new_size {
            d.size = s;
        }
        if let Some(g) = grow_to {
            d.size = d.size.max(g);
        }
        d.version += 1;
        d.last_write = Instant::now();
        d.mtime = SystemTime::now();
        Ok(make_attr(id, false, d.size, d.mtime))
    }

    /// Upload one dirty file from its spool, streamed in TRANSFER-sized pieces.
    async fn upload(&self, path: &str, file: Arc<File>, size: u64) -> Result<(), opendal::Error> {
        let op = self.op();
        if size == 0 {
            op.write(path, Vec::<u8>::new()).await?;
            return Ok(());
        }
        let mut w = op.writer_with(path).chunk(TRANSFER as usize).await?;
        let mut off = 0;
        while off < size {
            let len = (size - off).min(TRANSFER) as usize;
            let f = file.clone();
            let buf = tokio::task::spawn_blocking(move || {
                let mut b = vec![0u8; len];
                let n = pread(&f, &mut b, off)?;
                b.truncate(n);
                Ok::<_, std::io::Error>(b)
            })
            .await
            .map_err(|e| opendal::Error::new(ErrorKind::Unexpected, e.to_string()))?
            .map_err(|e| opendal::Error::new(ErrorKind::Unexpected, e.to_string()))?;
            if buf.is_empty() {
                break;
            }
            off += buf.len() as u64;
            w.write(buf).await?;
        }
        w.close().await?;
        Ok(())
    }

    /// Upload dirty files: all of them (`all`), one file (`only`), or those idle long enough.
    /// Returns false if any selected upload failed.
    pub async fn flush(&self, all: bool, only: Option<fileid3>) -> bool {
        // Background passes run one at a time; uploading a single file (before a rename) does not
        // wait for them, only for that file's own upload.
        let _f = if only.is_none() { Some(self.flush_lock.lock().await) } else { None };
        let now = Instant::now();
        let todo: Vec<fileid3> = {
            let st = self.state.lock().unwrap();
            st.dirty
                .iter()
                .filter(|(id, d)| match only {
                    Some(o) => **id == o,
                    None => all || (d.last_write.elapsed() >= FLUSH_IDLE && now >= d.retry_at),
                })
                .map(|(id, _)| *id)
                .collect()
        };
        let mut ok = true;
        for id in todo {
            let _u = self.upload_locks.lock(id).await;
            // Re-read under the file's lock: it may have been deleted, renamed or uploaded meanwhile.
            let job = {
                let st = self.state.lock().unwrap();
                st.dirty.get(&id).and_then(|d| st.nodes.get(&id).map(|n| (n.path.clone(), d.file.clone(), d.size, d.version)))
            };
            let Some((path, file, size, version)) = job else { continue };
            bump(&self.stats.uploads);
            match self.upload(&path, file, size).await {
                Ok(()) => {
                    tracing::info!("[{}] uploaded {path} ({size} bytes)", self.name);
                    let mut st = self.state.lock().unwrap();
                    let unchanged = st.dirty.get(&id).is_some_and(|d| d.version == version);
                    if unchanged {
                        let d = st.dirty.remove(&id).unwrap();
                        st.attrs.insert(id, (make_attr(id, false, size, d.mtime), Instant::now()));
                        let spool = d.spool;
                        drop(d.file);
                        tokio::task::spawn_blocking(move || std::fs::remove_file(spool));
                    }
                    drop(st);
                    self.invalidate_file(id);
                }
                Err(e) => {
                    ok = false;
                    let auth = is_auth_error(&e);
                    let mut st = self.state.lock().unwrap();
                    if let Some(d) = st.dirty.get_mut(&id) {
                        d.failures += 1;
                        d.retry_at = Instant::now() + Duration::from_secs((1u64 << d.failures.min(6)).min(60));
                        tracing::error!(
                            "[{}] upload of {path} failed (attempt {}), will retry: {e}{}",
                            self.name,
                            d.failures,
                            if auth { format!(" -- sign in again with: gdrive-nfs login {}", self.name) } else { String::new() }
                        );
                    }
                }
            }
        }
        ok
    }

    /// Drop expired cache entries so memory does not grow with browsing.
    pub fn sweep(&self) {
        let mut st = self.state.lock().unwrap();
        st.attrs.retain(|_, (_, at)| at.elapsed() < CACHE_TTL);
        st.listings.retain(|_, l| l.at.elapsed() < CACHE_TTL);
    }

    pub fn status(&self) -> String {
        use std::sync::atomic::Ordering::Relaxed;
        let st = self.state.lock().unwrap();
        format!(
            "[{}] known files {}, cached listings {}, pending uploads {}, read cache {} MB | API: lists {}, stats {}, reads {}, uploads {}, cache hits {}",
            self.name,
            st.nodes.len(),
            st.listings.len(),
            st.dirty.len(),
            self.cache.lock().unwrap().bytes() / (1024 * 1024),
            self.stats.api_lists.load(Relaxed),
            self.stats.api_stats.load(Relaxed),
            self.stats.api_reads.load(Relaxed),
            self.stats.uploads.load(Relaxed),
            self.stats.cache_hits.load(Relaxed),
        )
    }

    /// (files known, uploads pending, uploads done) for the desktop app.
    pub fn counts(&self) -> (usize, usize, u64) {
        let st = self.state.lock().unwrap();
        (st.nodes.len(), st.dirty.len(), self.stats.uploads.load(std::sync::atomic::Ordering::Relaxed))
    }

    /// Copy files that could not be uploaded out of the spool, so shutting down loses nothing.
    /// Returns the Drive paths of the files saved.
    pub fn save_unflushed(&self, dest: &std::path::Path) -> Vec<String> {
        let st = self.state.lock().unwrap();
        let mut saved = Vec::new();
        for (id, d) in &st.dirty {
            let Some(n) = st.nodes.get(id) else { continue };
            let flat: String = n.path.chars().map(|c| if c == '/' || c == '\\' || c == ':' { '_' } else { c }).collect();
            let target = dest.join(flat);
            // Positional reads: the spool's file cursor is not meaningful (seek_write moves it).
            let copy = || -> std::io::Result<()> {
                std::fs::create_dir_all(dest)?;
                let out = File::create(&target)?;
                let mut buf = vec![0u8; TRANSFER as usize];
                let mut off = 0;
                while off < d.size {
                    let want = (d.size - off).min(TRANSFER) as usize;
                    let n = pread(&d.file, &mut buf[..want], off)?;
                    if n == 0 {
                        break;
                    }
                    pwrite(&out, &buf[..n], off)?;
                    off += n as u64;
                }
                Ok(())
            };
            if copy().is_ok() {
                saved.push(n.path.clone());
            }
        }
        saved
    }

    pub fn cleanup_spool(&self) {
        let _ = std::fs::remove_dir_all(&self.spool_dir);
    }
}

#[async_trait]
impl NFSFileSystem for DriveFs {
    fn capabilities(&self) -> VFSCapabilities {
        VFSCapabilities::ReadWrite
    }

    fn root_dir(&self) -> fileid3 {
        ROOT_ID
    }

    async fn lookup(&self, dirid: fileid3, filename: &filename3) -> Result<fileid3, nfsstat3> {
        match &filename.0[..] {
            b"." => return Ok(dirid),
            b".." => return Ok(self.node(dirid)?.parent),
            _ => {}
        }
        let name = name_str(filename)?;
        let children = self.children(dirid).await?;
        children
            .binary_search_by(|(n, _)| n.as_str().cmp(name.as_str()))
            .map(|i| children[i].1)
            .map_err(|_| nfsstat3::NFS3ERR_NOENT)
    }

    async fn getattr(&self, id: fileid3) -> Result<fattr3, nfsstat3> {
        if let Some(a) = self.cached_attr(id) {
            return Ok(a);
        }
        let node = self.node(id)?;
        if id == ROOT_ID {
            return Ok(make_attr(id, true, 0, UNIX_EPOCH));
        }
        // Refresh the whole parent folder in one call instead of one call per file.
        self.children(node.parent).await?;
        if let Some(a) = self.cached_attr(id) {
            return Ok(a);
        }
        bump(&self.stats.api_stats);
        let meta = self.op().stat(&op_path(&node)).await.map_err(|e| self.map_err(e))?;
        let attr = meta_attr(id, node.is_dir, &meta);
        self.state.lock().unwrap().attrs.insert(id, (attr, Instant::now()));
        Ok(attr)
    }

    async fn setattr(&self, id: fileid3, setattr: sattr3) -> Result<fattr3, nfsstat3> {
        if let set_size3::size(size) = setattr.size {
            self.ensure_dirty(id, size == 0).await?;
            let file = self.state.lock().unwrap().dirty.get(&id).map(|d| d.file.clone()).ok_or(nfsstat3::NFS3ERR_IO)?;
            blocking(move || file.set_len(size)).await?;
            self.invalidate_file(id);
            return self.touch_dirty(id, Some(size), None);
        }
        // Mode, owner and times are not stored by Google Drive; accept and ignore them.
        self.getattr(id).await
    }

    async fn read(&self, id: fileid3, offset: u64, count: u32) -> Result<(Vec<u8>, bool), nfsstat3> {
        if self.native_of(id).is_some() {
            let content = self.shortcut_content(id).await?;
            let start = (offset as usize).min(content.len());
            let end = (start + count as usize).min(content.len());
            return Ok((content[start..end].to_vec(), end >= content.len()));
        }
        let dirty = self.state.lock().unwrap().dirty.get(&id).map(|d| (d.file.clone(), d.size));
        if let Some((file, size)) = dirty {
            if offset >= size {
                return Ok((Vec::new(), true));
            }
            let len = (count as u64).min(size - offset) as usize;
            let buf = blocking(move || {
                let mut b = vec![0u8; len];
                let n = pread(&file, &mut b, offset)?;
                b.truncate(n);
                Ok(b)
            })
            .await?;
            let eof = offset + buf.len() as u64 >= size;
            return Ok((buf, eof));
        }

        let attr = self.getattr(id).await?;
        if matches!(attr.ftype, ftype3::NF3DIR) {
            return Err(nfsstat3::NFS3ERR_ISDIR);
        }
        let size = attr.size;
        if offset >= size {
            return Ok((Vec::new(), true));
        }
        let end = (offset + count as u64).min(size);
        let path = self.node(id)?.path;
        let st = stamp(&attr);
        let mut out = Vec::with_capacity((end - offset) as usize);
        let mut pos = offset;
        while pos < end {
            let idx = pos / CHUNK;
            let data = fetch_chunk(self.op(), self.cache.clone(), self.chunk_locks.clone(), self.stats.clone(), path.clone(), (self.cache_ns | id, st, idx), size)
                .await
                .map_err(|e| self.map_err(e))?;
            let in_chunk = (pos - idx * CHUNK) as usize;
            let take = ((end - pos) as usize).min(data.len().saturating_sub(in_chunk));
            if take == 0 {
                break;
            }
            out.extend_from_slice(&data[in_chunk..in_chunk + take]);
            pos += take as u64;
        }
        // Read-ahead: start fetching the next chunk while the client is still reading this one.
        let next = (self.cache_ns | id, st, end / CHUNK + if end % CHUNK == 0 { 0 } else { 1 });
        if next.2 * CHUNK < size && !self.cache.lock().unwrap().contains(&next) && !self.chunk_locks.is_locked(&next) {
            let (op, cache, locks, stats) = (self.op(), self.cache.clone(), self.chunk_locks.clone(), self.stats.clone());
            tokio::spawn(async move {
                let _ = fetch_chunk(op, cache, locks, stats, path, next, size).await;
            });
        }
        Ok((out, end >= size))
    }

    async fn write(&self, id: fileid3, offset: u64, data: &[u8]) -> Result<fattr3, nfsstat3> {
        self.ensure_dirty(id, false).await?;
        let file = self.state.lock().unwrap().dirty.get(&id).map(|d| d.file.clone()).ok_or(nfsstat3::NFS3ERR_IO)?;
        let buf = data.to_vec();
        let end = offset + buf.len() as u64;
        blocking(move || pwrite(&file, &buf, offset)).await?;
        self.invalidate_file(id);
        self.touch_dirty(id, None, Some(end))
    }

    async fn create(&self, dirid: fileid3, filename: &filename3, attr: sattr3) -> Result<(fileid3, fattr3), nfsstat3> {
        // UNCHECKED create: an existing file is reused (and truncated if asked), not an error.
        if let Ok(id) = self.lookup(dirid, filename).await {
            if self.node(id)?.is_dir {
                return Err(nfsstat3::NFS3ERR_ISDIR);
            }
            let a = if let set_size3::size(_) = attr.size { self.setattr(id, attr).await? } else { self.getattr(id).await? };
            return Ok((id, a));
        }
        let id = self.create_exclusive(dirid, filename).await?;
        Ok((id, self.getattr(id).await?))
    }

    async fn create_exclusive(&self, dirid: fileid3, filename: &filename3) -> Result<fileid3, nfsstat3> {
        let name = name_str(filename)?;
        let dir = self.node(dirid)?;
        let children = self.children(dirid).await?;
        if children.binary_search_by(|(n, _)| n.as_str().cmp(name.as_str())).is_ok() {
            return Err(nfsstat3::NFS3ERR_EXIST);
        }
        let path = join(&dir.path, &name);
        let id = {
            let mut st = self.state.lock().unwrap();
            let id = st.id_for(&path, false, dirid);
            st.listing_insert(dirid, &name, id);
            id
        };
        // Created empty on disk; uploaded with the next flush.
        self.ensure_dirty(id, true).await?;
        self.touch_dirty(id, Some(0), None)?;
        Ok(id)
    }

    async fn mkdir(&self, dirid: fileid3, dirname: &filename3) -> Result<(fileid3, fattr3), nfsstat3> {
        let name = name_str(dirname)?;
        let dir = self.node(dirid)?;
        let path = join(&dir.path, &name);
        self.op().create_dir(&format!("{path}/")).await.map_err(|e| self.map_err(e))?;
        let mut st = self.state.lock().unwrap();
        let id = st.id_for(&path, true, dirid);
        st.listing_insert(dirid, &name, id);
        let attr = make_attr(id, true, 0, SystemTime::now());
        st.attrs.insert(id, (attr, Instant::now()));
        Ok((id, attr))
    }

    async fn remove(&self, dirid: fileid3, filename: &filename3) -> Result<(), nfsstat3> {
        let name = name_str(filename)?;
        let id = self.lookup(dirid, filename).await?;
        let node = self.node(id)?;
        if node.is_dir && !self.children(id).await?.is_empty() {
            return Err(nfsstat3::NFS3ERR_NOTEMPTY);
        }
        // A Google document's shortcut: delete (to Drive's Trash) the document it stands for.
        if let Some(n) = self.native_of(id) {
            self.op().delete(&n.real_path).await.map_err(|e| self.map_err(e))?;
            let mut st = self.state.lock().unwrap();
            st.native.remove(&id);
            st.nodes.remove(&id);
            st.by_path.remove(&node.path);
            st.attrs.remove(&id);
            st.listing_remove(dirid, &name);
            return Ok(());
        }
        // Wait for this file's upload (if one is running) so it cannot re-create the file.
        let _u = self.upload_locks.lock(id).await;
        let pending = self.state.lock().unwrap().dirty.remove(&id);
        let was_pending = pending.is_some();
        if let Some(d) = pending {
            let spool = d.spool;
            drop(d.file);
            tokio::task::spawn_blocking(move || std::fs::remove_file(spool));
        }
        match self.op().delete(&op_path(&node)).await {
            Ok(()) => {}
            Err(e) if e.kind() == ErrorKind::NotFound && was_pending => {}
            Err(e) => return Err(self.map_err(e)),
        }
        let mut st = self.state.lock().unwrap();
        st.nodes.remove(&id);
        st.by_path.remove(&node.path);
        st.attrs.remove(&id);
        st.listings.remove(&id);
        st.listing_remove(dirid, &name);
        drop(st);
        self.invalidate_file(id);
        Ok(())
    }

    async fn rename(&self, from_dirid: fileid3, from_filename: &filename3, to_dirid: fileid3, to_filename: &filename3) -> Result<(), nfsstat3> {
        let from_name = name_str(from_filename)?;
        let to_name = name_str(to_filename)?;
        let id = self.lookup(from_dirid, from_filename).await?;
        let node = self.node(id)?;
        if self.native_of(id).is_some() {
            return Err(nfsstat3::NFS3ERR_ACCES); // rename Google documents in the browser
        }
        let to_dir = self.node(to_dirid)?;
        let to_path = join(&to_dir.path, &to_name);
        if to_path == node.path {
            return Ok(());
        }
        if node.is_dir && (to_path.starts_with(&format!("{}/", node.path)) || node.path.is_empty()) {
            return Err(nfsstat3::NFS3ERR_INVAL); // a folder cannot move into itself
        }
        if let Ok(existing) = self.lookup(to_dirid, to_filename).await {
            let target = self.node(existing)?;
            if target.is_dir || node.is_dir {
                // Never replace a folder (Drive would trash it with everything inside).
                return Err(if target.is_dir && !node.is_dir { nfsstat3::NFS3ERR_ISDIR } else { nfsstat3::NFS3ERR_EXIST });
            }
            if self.native_of(existing).is_some() {
                return Err(nfsstat3::NFS3ERR_ACCES);
            }
        }
        if node.is_dir {
            return self.rename_dir(id, &node, from_dirid, &from_name, to_dirid, &to_name, to_path).await;
        }
        // The source must exist on Drive before it can be moved there.
        if self.state.lock().unwrap().dirty.contains_key(&id) && !self.flush(false, Some(id)).await {
            return Err(nfsstat3::NFS3ERR_IO);
        }
        let _u = self.upload_locks.lock(id).await;
        self.op().rename(&node.path, &to_path).await.map_err(|e| self.map_err(e))?;
        let mut st = self.state.lock().unwrap();
        if let Some(old) = st.by_path.remove(&to_path) {
            st.nodes.remove(&old);
            st.attrs.remove(&old);
            if let Some(d) = st.dirty.remove(&old) {
                let spool = d.spool;
                tokio::task::spawn_blocking(move || std::fs::remove_file(spool));
            }
        }
        st.by_path.remove(&node.path);
        st.by_path.insert(to_path.clone(), id);
        if let Some(n) = st.nodes.get_mut(&id) {
            n.path = to_path;
            n.parent = to_dirid;
        }
        st.attrs.remove(&id);
        st.listing_remove(from_dirid, &from_name);
        st.listing_insert(to_dirid, &to_name, id);
        drop(st);
        self.invalidate_file(id);
        Ok(())
    }

    async fn readdir(&self, dirid: fileid3, start_after: fileid3, max_entries: usize) -> Result<ReadDirResult, nfsstat3> {
        // Page in id order: ids never change, so "after id N" stays valid even if N was deleted.
        let mut children: Vec<(String, fileid3)> = self.children(dirid).await?.as_ref().clone();
        children.sort_unstable_by_key(|(_, id)| *id);
        let start = children.partition_point(|(_, id)| *id <= start_after);
        let mut entries = Vec::with_capacity(max_entries.min(children.len() - start));
        for (name, id) in children.iter().skip(start).take(max_entries) {
            let attr = match self.getattr(*id).await {
                Ok(a) => a,
                Err(nfsstat3::NFS3ERR_NOENT) | Err(nfsstat3::NFS3ERR_STALE) => continue,
                Err(e) => return Err(e),
            };
            entries.push(DirEntry { fileid: *id, name: name.as_bytes().into(), attr });
        }
        let end = start + max_entries >= children.len();
        Ok(ReadDirResult { end, entries })
    }

    async fn symlink(&self, _: fileid3, _: &filename3, _: &nfspath3, _: &sattr3) -> Result<(fileid3, fattr3), nfsstat3> {
        Err(nfsstat3::NFS3ERR_NOTSUPP)
    }

    async fn readlink(&self, _id: fileid3) -> Result<nfspath3, nfsstat3> {
        Err(nfsstat3::NFS3ERR_NOTSUPP)
    }
}
