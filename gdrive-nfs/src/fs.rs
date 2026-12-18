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

/// A Drive file shown under another name: its Drive name cannot be used as is on Windows (it
/// holds `/`, `:`, `?`... or lacks an extension), or another file in the folder has the same name.
/// Such a file is reached by its Drive id, never by path.
#[derive(Clone)]
struct Alias {
    drive_id: String,
}

/// The Drive name made usable as a Windows file name: each character Windows forbids
/// (`\ / : * ? " < > |`, control characters) becomes `_` ("https://a.b" shows as "https___a.b"),
/// as does a trailing dot or space (Windows would drop it). Plain ASCII on purpose: the Windows
/// NFS client reads names in the ANSI code page, so look-alike Unicode characters come out garbled.
fn win_safe(name: &str) -> String {
    let mut s: String = name
        .chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            c if (c as u32) < 32 => '_',
            c => c,
        })
        .collect();
    if s.chars().count() > 1 && (s.ends_with(' ') || s.ends_with('.')) {
        s.pop();
        s.push('_');
    }
    s
}

/// True if `name` ends in what looks like a file extension (".mp3", ".jpeg", ".7z").
fn has_ext(name: &str) -> bool {
    name.rsplit_once('.').is_some_and(|(stem, ext)| !stem.is_empty() && (1..=5).contains(&ext.len()) && ext.chars().all(|c| c.is_ascii_alphanumeric()))
}

/// Extension for a file type, for files whose Drive name has none.
fn ext_for_mime(mime: &str) -> Option<&'static str> {
    Some(match mime {
        "audio/mp4" | "audio/x-m4a" | "audio/m4a" => "m4a",
        "audio/aac" => "aac",
        "audio/mpeg" | "audio/mp3" => "mp3",
        "audio/amr" => "amr",
        "audio/ogg" => "ogg",
        "audio/wav" | "audio/x-wav" => "wav",
        "audio/3gpp" | "video/3gpp" => "3gp",
        "video/mp4" => "mp4",
        "video/quicktime" => "mov",
        "video/x-matroska" => "mkv",
        "video/webm" => "webm",
        "image/jpeg" => "jpg",
        "image/png" => "png",
        "image/gif" => "gif",
        "image/webp" => "webp",
        "image/heic" | "image/heif" => "heic",
        "application/pdf" => "pdf",
        "application/zip" => "zip",
        "text/plain" => "txt",
        "text/html" => "html",
        "text/csv" => "csv",
        "application/json" => "json",
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document" => "docx",
        "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet" => "xlsx",
        "application/vnd.openxmlformats-officedocument.presentationml.presentation" => "pptx",
        _ => return None,
    })
}

/// The name a Drive file is shown under: Windows-safe, with an extension added when the Drive
/// name has none (from the extension Drive recorded at upload, else from the file type).
fn shown_file_name(real: &str, drive_ext: Option<&str>, mime: Option<&str>) -> String {
    let safe = win_safe(real);
    if has_ext(real) {
        return safe;
    }
    let ext = drive_ext.filter(|e| (1..=5).contains(&e.len()) && e.chars().all(|c| c.is_ascii_alphanumeric())).or_else(|| mime.and_then(ext_for_mime));
    match ext {
        // "Abhishek 25 Dec." + m4a: reuse the trailing dot instead of showing it as "_".
        Some(ext) if real.ends_with('.') && !real.ends_with("..") => format!("{}.{ext}", win_safe(&real[..real.len() - 1])),
        Some(ext) => format!("{safe}.{ext}"),
        None => safe,
    }
}

/// "name (2).ext" for the n-th file with the same shown name.
fn numbered(name: &str, n: usize) -> String {
    match name.rsplit_once('.') {
        Some((stem, ext)) if has_ext(name) => format!("{stem} ({n}).{ext}"),
        _ => format!("{name} ({n})"),
    }
}

#[cfg(test)]
mod name_tests {
    use super::*;

    #[test]
    fn windows_safe_names() {
        assert_eq!(shown_file_name("https://www.fac.txt", Some("txt"), Some("text/plain")), "https___www.fac.txt");
        assert_eq!(shown_file_name("Emotion 2", None, Some("audio/mp4")), "Emotion 2.m4a");
        assert_eq!(shown_file_name("Rupesh", Some("m4a"), Some("audio/mpeg")), "Rupesh.m4a");
        assert_eq!(shown_file_name("Abhishek 25 Dec.", Some("m4a"), Some("audio/mpeg")), "Abhishek 25 Dec.m4a");
        assert_eq!(shown_file_name("commitment.mp3", Some("mp3"), Some("audio/mpeg")), "commitment.mp3");
        assert_eq!(shown_file_name("notes", None, Some("application/x-unknown")), "notes");
        assert_eq!(shown_file_name("a?b", None, None), "a_b");
        assert_eq!(win_safe("trailing. "), "trailing._");
        assert_eq!(numbered("https___www.fac.txt", 2), "https___www.fac (2).txt");
        assert_eq!(numbered("Emotion", 3), "Emotion (3)");
        assert!(!has_ext("Abhishek 25 Dec."));
        assert!(!has_ext(".bashrc"));
    }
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
    /// Files shown under another name than their Drive name; reached by Drive id.
    aliases: HashMap<fileid3, Alias>,
    /// Changes to `nodes` not yet appended to the id file (see `DriveFs::save_ids`).
    id_log: Vec<u8>,
}

impl State {
    fn id_for(&mut self, path: &str, is_dir: bool, parent: fileid3) -> fileid3 {
        if let Some(&id) = self.by_path.get(path) {
            if let Some(n) = self.nodes.get_mut(&id)
                && (n.is_dir != is_dir || n.parent != parent)
            {
                n.is_dir = is_dir;
                n.parent = parent;
                self.record(id);
            }
            return id;
        }
        let id = self.next_id;
        self.next_id += 1;
        self.nodes.insert(id, Node { path: path.to_string(), is_dir, parent });
        self.by_path.insert(path.to_string(), id);
        self.record(id);
        id
    }

    /// Note `id`'s current node (or that it is gone) for the id file.
    fn record(&mut self, id: fileid3) {
        let line = match self.nodes.get(&id) {
            Some(n) => id_line(id, n),
            None => format!("{id}\t-\n"),
        };
        self.id_log.extend_from_slice(line.as_bytes());
    }

    fn drop_node(&mut self, id: fileid3) {
        if self.nodes.remove(&id).is_some() {
            self.record(id);
        }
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
    /// Where file ids are kept between runs, so Windows' cached handles stay valid.
    ids_file: PathBuf,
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
    /// For Drive API calls made by id (files whose names cannot be used as paths).
    http: reqwest::Client,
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

/// Where a file's bytes come from: its path, or (for a file shown under another name) its Drive id.
#[derive(Clone)]
enum Source {
    Path(Operator, String),
    DriveId { http: reqwest::Client, token: String, id: String },
}

impl Source {
    async fn read(&self, start: u64, end: u64) -> Result<Bytes, opendal::Error> {
        match self {
            Source::Path(op, path) => Ok(op.read_with(path).range(start..end).await?.to_bytes()),
            Source::DriveId { http, token, id } => {
                let err = |kind, msg: String| opendal::Error::new(kind, msg);
                let resp = http
                    .get(format!("https://www.googleapis.com/drive/v3/files/{id}"))
                    .query(&[("alt", "media"), ("supportsAllDrives", "true")])
                    .bearer_auth(token)
                    .header("Range", format!("bytes={start}-{}", end - 1))
                    .send()
                    .await
                    .map_err(|e| err(ErrorKind::Unexpected, format!("download by id: {e}")).set_temporary())?;
                let status = resp.status();
                if !status.is_success() {
                    let kind = match status.as_u16() {
                        401 | 403 => ErrorKind::PermissionDenied,
                        404 => ErrorKind::NotFound,
                        429 => ErrorKind::RateLimited,
                        _ => ErrorKind::Unexpected,
                    };
                    return Err(err(kind, format!("download by id: HTTP {status}")));
                }
                let data = resp.bytes().await.map_err(|e| err(ErrorKind::Unexpected, format!("download by id: {e}")).set_temporary())?;
                // A server that ignores Range sends the whole file: keep only the asked part.
                if status.as_u16() == 200 && data.len() as u64 > end - start {
                    return Ok(data.slice(start as usize..(end as usize).min(data.len())));
                }
                Ok(data)
            }
        }
    }
}

/// Download one chunk, merging concurrent requests for the same chunk.
async fn fetch_chunk(
    src: Source,
    cache: Arc<Mutex<ChunkCache>>,
    locks: Arc<KeyedLocks<ChunkKey>>,
    stats: Arc<Stats>,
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
    let data = src.read(start, end).await?;
    cache.lock().unwrap().put(key, data.clone());
    Ok(data)
}

/// One line of the id file: `id<TAB>parent<TAB>d|f<TAB>path`, or `id<TAB>-` once it is gone.
fn id_line(id: fileid3, n: &Node) -> String {
    format!("{id}\t{}\t{}\t{}\n", n.parent, if n.is_dir { 'd' } else { 'f' }, escape(&n.path))
}

/// Paths in the id file: one line per change, so tab, newline and backslash are escaped.
fn escape(s: &str) -> String {
    s.replace('\\', "\\\\").replace('\t', "\\t").replace('\n', "\\n").replace('\r', "\\r")
}

fn unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars();
    while let Some(c) = it.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match it.next() {
            Some('t') => out.push('\t'),
            Some('n') => out.push('\n'),
            Some('r') => out.push('\r'),
            Some(o) => out.push(o),
            None => {}
        }
    }
    out
}

/// Load the ids of earlier runs (the last line about an id wins) and rewrite the file
/// compactly. A missing or damaged file only means handles from earlier runs are stale.
fn load_ids(file: &std::path::Path, st: &mut State) {
    let Ok(text) = std::fs::read_to_string(file) else { return };
    let mut latest: HashMap<fileid3, Option<Node>> = HashMap::new();
    for line in text.lines() {
        let mut f = line.splitn(4, '\t');
        let Some(Ok(id)) = f.next().map(str::parse::<fileid3>) else { continue };
        if id <= ROOT_ID {
            continue;
        }
        match (f.next(), f.next(), f.next()) {
            (Some("-"), None, None) => {
                latest.insert(id, None);
            }
            (Some(parent), Some(kind @ ("d" | "f")), Some(path)) => {
                let Ok(parent) = parent.parse() else { continue };
                latest.insert(id, Some(Node { path: unescape(path), is_dir: kind == "d", parent }));
            }
            _ => {}
        }
    }
    let mut ids: Vec<(fileid3, Node)> = latest.into_iter().filter_map(|(i, n)| n.map(|n| (i, n))).collect();
    ids.sort_by_key(|(i, _)| *i);
    for (id, node) in ids {
        st.next_id = st.next_id.max(id + 1);
        // Two ids for one path (a lost line): the newer id wins.
        if let Some(old) = st.by_path.insert(node.path.clone(), id) {
            st.nodes.remove(&old);
        }
        st.nodes.insert(id, node);
    }
    let mut ids: Vec<_> = st.nodes.iter().collect();
    ids.sort_by_key(|(i, _)| **i);
    let out: String = ids.into_iter().map(|(i, n)| id_line(*i, n)).collect();
    let tmp = file.with_extension("ids.tmp");
    if std::fs::write(&tmp, out).is_ok() {
        let _ = std::fs::rename(&tmp, file);
    }
}

impl DriveFs {
    pub fn new(name: &str, op: Operator, spool_dir: PathBuf) -> std::io::Result<Self> {
        // Leftovers of an earlier run are unreachable; start clean.
        let _ = std::fs::remove_dir_all(&spool_dir);
        std::fs::create_dir_all(&spool_dir)?;
        let ids_file = spool_dir.with_extension("ids");
        let mut st = State { next_id: ROOT_ID + 1, ..Default::default() };
        load_ids(&ids_file, &mut st);
        st.nodes.insert(ROOT_ID, Node { path: String::new(), is_dir: true, parent: ROOT_ID });
        st.by_path.insert(String::new(), ROOT_ID);
        Ok(DriveFs {
            name: name.to_string(),
            op: RwLock::new(op),
            spool_dir,
            ids_file,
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
            http: reqwest::Client::builder().connect_timeout(Duration::from_secs(20)).read_timeout(Duration::from_secs(60)).build().map_err(std::io::Error::other)?,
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

    fn alias_of(&self, id: fileid3) -> Option<Alias> {
        self.state.lock().unwrap().aliases.get(&id).cloned()
    }

    /// Where to read `id` from: its path, or its Drive id when it is shown under another name.
    async fn source(&self, id: fileid3) -> Result<Source, nfsstat3> {
        match self.alias_of(id) {
            Some(a) => {
                let token = self.access_token().await.ok_or(nfsstat3::NFS3ERR_IO)?;
                Ok(Source::DriveId { http: self.http.clone(), token, id: a.drive_id })
            }
            None => Ok(Source::Path(self.op(), self.node(id)?.path)),
        }
    }

    /// PATCH a Drive file by id (`body` as JSON, `query` as extra URL parameters).
    async fn patch_by_id(&self, drive_id: &str, body: serde_json::Value, query: &[(&str, &str)]) -> Result<(), nfsstat3> {
        let token = self.access_token().await.ok_or(nfsstat3::NFS3ERR_IO)?;
        let resp = self
            .http
            .patch(format!("https://www.googleapis.com/drive/v3/files/{drive_id}"))
            .query(&[("supportsAllDrives", "true"), ("fields", "id")])
            .query(query)
            .bearer_auth(token)
            .json(&body)
            .send()
            .await
            .map_err(|e| {
                tracing::warn!("[{}] Drive update failed: {e}", self.name);
                nfsstat3::NFS3ERR_IO
            })?;
        match resp.status().as_u16() {
            200 => Ok(()),
            401 | 403 => Err(nfsstat3::NFS3ERR_ACCES),
            404 => Err(nfsstat3::NFS3ERR_NOENT),
            s => {
                tracing::warn!("[{}] Drive update failed: HTTP {s}", self.name);
                Err(nfsstat3::NFS3ERR_IO)
            }
        }
    }

    /// Drive id of the folder at `path` ("" is My Drive).
    async fn folder_drive_id(&self, path: &str) -> Result<String, nfsstat3> {
        if path.is_empty() {
            return Ok("root".to_string());
        }
        self.drive_id(path).await.ok_or(nfsstat3::NFS3ERR_IO)
    }

    /// Drop `id` (at `path`, listed as `name` in `dirid`) from every map.
    fn forget(&self, id: fileid3, dirid: fileid3, path: &str, name: &str) {
        let mut st = self.state.lock().unwrap();
        st.native.remove(&id);
        st.aliases.remove(&id);
        st.drop_node(id);
        st.by_path.remove(path);
        st.attrs.remove(&id);
        st.listing_remove(dirid, name);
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
                st.record(i);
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
            // The real Drive name, which may itself contain "/" (e.name() would cut it there).
            let rel = e.path().trim_start_matches('/');
            let name = rel.strip_prefix(dir_op.trim_start_matches('/')).unwrap_or(rel).trim_end_matches('/');
            let is_dir = e.metadata().is_dir();
            let native = !is_dir && is_native(e.metadata());
            let user = e.metadata().user_metadata();
            let drive_id = user.as_ref().and_then(|u| u.get("drive-id")).map(str::to_string);
            let mime = e.metadata().content_type();
            let mut shown = if native {
                // Google documents have no file to download: show a shortcut that opens them.
                format!("{} ({}).url", win_safe(name), native_label(mime.unwrap_or("")))
            } else if is_dir {
                name.to_string()
            } else {
                shown_file_name(name, user.as_ref().and_then(|u| u.get("drive-ext")), mime)
            };
            if name.is_empty() || (is_dir && name.contains('/')) {
                continue; // a folder named with "/" cannot be listed by path
            }
            // Drive allows several files with one name in a folder: number the later ones.
            if seen.contains(&shown) {
                if is_dir || native || drive_id.is_none() {
                    continue;
                }
                let base = shown.clone();
                shown = (2..).map(|n| numbered(&base, n)).find(|s| !seen.contains(s)).unwrap();
            }
            seen.insert(shown.clone());
            let id = st.id_for(&join(&dir.path, &shown), is_dir, dirid);
            // A plain file shown under another name is reached by its Drive id.
            match drive_id.clone().filter(|_| !is_dir && !native && shown != name) {
                Some(drive_id) => {
                    st.aliases.insert(id, Alias { drive_id });
                }
                None => {
                    st.aliases.remove(&id);
                }
            }
            if native {
                let real_path = join(&dir.path, name);
                let known = drive_id.or_else(|| st.native.get(&id).filter(|n| n.real_path == real_path).and_then(|n| n.drive_id.clone()));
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
        if !truncate && self.alias_of(id).is_some() {
            // Shown under another name: fetch the current content by Drive id.
            size = self.getattr(id).await?.size;
            let src = self.source(id).await?;
            let mut off = 0;
            while off < size {
                let end = (off + TRANSFER).min(size);
                let buf = src.read(off, end).await.map_err(|e| self.map_err(e))?;
                let f = file.clone();
                blocking(move || pwrite(&f, &buf, off)).await?;
                off = end;
            }
        } else if !truncate {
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

    /// Append the id changes noted since the last call to the id file.
    async fn save_ids(&self) {
        let log = std::mem::take(&mut self.state.lock().unwrap().id_log);
        if log.is_empty() {
            return;
        }
        let path = self.ids_file.clone();
        let r = tokio::task::spawn_blocking(move || {
            use std::io::Write;
            File::options().create(true).append(true).open(&path)?.write_all(&log)
        })
        .await;
        if let Ok(Err(e)) = r {
            tracing::warn!("[{}] could not save file ids: {e}", self.name);
        }
    }

    /// Replace the content of the Drive file `drive_id` (a file shown under another name), keeping
    /// its id, name and place: a resumable upload sent in TRANSFER-sized pieces.
    async fn upload_by_id(&self, drive_id: &str, file: Arc<File>, size: u64) -> Result<(), opendal::Error> {
        fn status_err(status: reqwest::StatusCode) -> opendal::Error {
            let kind = match status.as_u16() {
                401 | 403 => ErrorKind::PermissionDenied,
                404 => ErrorKind::NotFound,
                429 => ErrorKind::RateLimited,
                _ => ErrorKind::Unexpected,
            };
            let e = opendal::Error::new(kind, format!("upload by id: HTTP {status}"));
            if status.is_server_error() || status.as_u16() == 429 { e.set_temporary() } else { e }
        }
        let net = |e: reqwest::Error| opendal::Error::new(ErrorKind::Unexpected, format!("upload by id: {e}")).set_temporary();
        let token = self.access_token().await.ok_or_else(|| opendal::Error::new(ErrorKind::PermissionDenied, "upload by id: not signed in"))?;
        let url = format!("https://www.googleapis.com/upload/drive/v3/files/{drive_id}");
        if size == 0 {
            let r = self.http.patch(&url).query(&[("uploadType", "media"), ("supportsAllDrives", "true")]).bearer_auth(&token).body(Vec::<u8>::new()).send().await.map_err(net)?;
            return if r.status().is_success() { Ok(()) } else { Err(status_err(r.status())) };
        }
        let r = self
            .http
            .patch(&url)
            .query(&[("uploadType", "resumable"), ("supportsAllDrives", "true")])
            .bearer_auth(&token)
            .header("X-Upload-Content-Length", size)
            .json(&serde_json::json!({}))
            .send()
            .await
            .map_err(net)?;
        if !r.status().is_success() {
            return Err(status_err(r.status()));
        }
        let session = r
            .headers()
            .get("location")
            .and_then(|v| v.to_str().ok())
            .ok_or_else(|| opendal::Error::new(ErrorKind::Unexpected, "upload by id: no upload session"))?
            .to_string();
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
            if buf.len() != len {
                return Err(opendal::Error::new(ErrorKind::Unexpected, "upload by id: spool file shorter than expected"));
            }
            let end = off + len as u64;
            let r = self.http.put(&session).header("Content-Range", format!("bytes {off}-{}/{size}", end - 1)).body(buf).send().await.map_err(net)?;
            match r.status().as_u16() {
                200 | 201 if end == size => return Ok(()),
                308 if end < size => {}
                _ => return Err(status_err(r.status())),
            }
            off = end;
        }
        Ok(())
    }

    /// Upload dirty files: all of them (`all`), one file (`only`), or those idle long enough.
    /// Returns false if any selected upload failed.
    pub async fn flush(&self, all: bool, only: Option<fileid3>) -> bool {
        if only.is_none() {
            self.save_ids().await;
        }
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
            let result = match self.alias_of(id) {
                Some(a) => self.upload_by_id(&a.drive_id, file, size).await,
                None => self.upload(&path, file, size).await,
            };
            match result {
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
        let src = self.source(id).await?;
        let st = stamp(&attr);
        let mut out = Vec::with_capacity((end - offset) as usize);
        let mut pos = offset;
        while pos < end {
            let idx = pos / CHUNK;
            let data = fetch_chunk(src.clone(), self.cache.clone(), self.chunk_locks.clone(), self.stats.clone(), (self.cache_ns | id, st, idx), size)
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
            let (cache, locks, stats) = (self.cache.clone(), self.chunk_locks.clone(), self.stats.clone());
            tokio::spawn(async move {
                let _ = fetch_chunk(src, cache, locks, stats, next, size).await;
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
            match n.drive_id {
                Some(d) => self.patch_by_id(&d, serde_json::json!({ "trashed": true }), &[]).await?,
                None => self.op().delete(&n.real_path).await.map_err(|e| self.map_err(e))?,
            }
            self.forget(id, dirid, &node.path, &name);
            return Ok(());
        }
        // A file shown under another name: move it to Drive's Trash by id.
        if let Some(a) = self.alias_of(id) {
            // Unsaved edits of a file being deleted are dropped, not uploaded afterwards.
            let _u = self.upload_locks.lock(id).await;
            if let Some(d) = self.state.lock().unwrap().dirty.remove(&id) {
                let spool = d.spool;
                drop(d.file);
                tokio::task::spawn_blocking(move || std::fs::remove_file(spool));
            }
            self.patch_by_id(&a.drive_id, serde_json::json!({ "trashed": true }), &[]).await?;
            self.forget(id, dirid, &node.path, &name);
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
        st.drop_node(id);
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
            if self.native_of(existing).is_some() || self.alias_of(existing).is_some() {
                return Err(nfsstat3::NFS3ERR_ACCES);
            }
            if self.alias_of(id).is_some() {
                return Err(nfsstat3::NFS3ERR_EXIST); // by id, Drive would keep both files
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
        if let Some(a) = self.alias_of(id) {
            // Shown under another name: rename (and move) it by id. It then has the new name on
            // Drive too, so it is reached by path from now on.
            let mut parents = Vec::new();
            if from_dirid != to_dirid {
                parents.push(self.folder_drive_id(&to_dir.path).await?);
                parents.push(self.folder_drive_id(&self.node(from_dirid)?.path).await?);
            }
            let query: Vec<(&str, &str)> = match parents.as_slice() {
                [add, remove] => vec![("addParents", add.as_str()), ("removeParents", remove.as_str())],
                _ => Vec::new(),
            };
            self.patch_by_id(&a.drive_id, serde_json::json!({ "name": to_name }), &query).await?;
            self.state.lock().unwrap().aliases.remove(&id);
        } else {
            self.op().rename(&node.path, &to_path).await.map_err(|e| self.map_err(e))?;
        }
        let mut st = self.state.lock().unwrap();
        if let Some(old) = st.by_path.remove(&to_path) {
            st.drop_node(old);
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
            st.record(id);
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

#[cfg(test)]
mod id_file_tests {
    use super::*;

    #[test]
    fn ids_survive_a_restart() {
        let file = std::env::temp_dir().join(format!("gdrive-nfs-idtest-{}.ids", std::process::id()));
        let _ = std::fs::remove_file(&file);
        let mut a = State { next_id: ROOT_ID + 1, ..Default::default() };
        let dir = a.id_for("Ajay", true, ROOT_ID);
        let odd = a.id_for("Ajay/tab\there \\ x", false, dir);
        let gone = a.id_for("Ajay/old.txt", false, dir);
        a.drop_node(gone);
        let moved = a.id_for("Ajay/a.txt", false, dir);
        a.nodes.get_mut(&moved).unwrap().path = "b.txt".into();
        a.by_path.remove("Ajay/a.txt");
        a.by_path.insert("b.txt".into(), moved);
        a.record(moved);
        std::fs::write(&file, &a.id_log).unwrap();

        let mut b = State { next_id: ROOT_ID + 1, ..Default::default() };
        load_ids(&file, &mut b);
        assert_eq!(b.by_path.get("Ajay"), Some(&dir));
        assert_eq!(b.by_path.get("Ajay/tab\there \\ x"), Some(&odd));
        assert_eq!(b.by_path.get("b.txt"), Some(&moved));
        assert!(!b.nodes.contains_key(&gone) && !b.by_path.contains_key("Ajay/a.txt"));
        assert!(b.nodes[&dir].is_dir && b.nodes[&odd].parent == dir);
        assert!(b.next_id > moved);
        // The rewritten file loads to the same table.
        let mut c = State { next_id: ROOT_ID + 1, ..Default::default() };
        load_ids(&file, &mut c);
        assert_eq!(c.by_path, b.by_path);
        let _ = std::fs::remove_file(&file);
    }
}
