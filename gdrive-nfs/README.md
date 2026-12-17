# gdrive-nfs

Serves one or more Google Drives as NFSv3 shares, in Rust:
[Apache OpenDAL](https://github.com/apache/opendal) talks to Google Drive,
[nfsserve](https://github.com/nfs-rs/nfsserve) speaks NFS. Windows mounts each drive as a drive letter
with its built-in NFS client, no extra drivers.

```
X: (work)      --\                                   /--> Google account 1
                   NFSv3 --> gdrive-nfs (127.0.0.1:111) --HTTPS
Y: (personal)  --/                                   \--> Google account 2
```

## Desktop app
The **Google Drives (NFS)** app (source in `gui/`, built with [GPUI](https://gpui.rs) and gpui-kit, styled
after RustyFiles) does everything without a terminal:
- Runs the server itself when it opens. Closing the window uploads pending changes and unmounts
  its drives.
- Sidebar: every Google account, with a green/red sign-in dot and its drive letter.
- **Add Google account**: type a name and click *Sign in with Google*. The browser opens, you pick
  the account, and the drive appears.
- Per drive: **Mount as X:** (pick any free letter), **Open**, **Unmount**, **Sign in again**,
  **Sign out**, plus counters for files seen and pending or finished uploads.
- An activity panel shows uploads and sign-in events as they happen.

Don't run the app and `gdrive-nfs serve` at the same time: both need port 111.
Build and install it (adds Desktop and Start menu shortcuts):
```powershell
cargo build --release --workspace
powershell -ExecutionPolicy Bypass -File scripts\install.ps1
```

## Quick start (command line)
```powershell
gdrive-nfs login work C:\path\to\client_secret.json   # first account: needs the OAuth client file
gdrive-nfs login personal                             # more accounts: just a name
gdrive-nfs serve                                      # leave running
gdrive-nfs mount work X:                              # in another window
gdrive-nfs mount personal Y:
```

| Command | What it does |
|---|---|
| `login <name> [client.json]` | Sign in a Google account as drive `<name>` (letters, digits, `-`, `_`). Google lets you pick which account. Running it again for an existing name replaces that sign-in. |
| `accounts` | List accounts, their Google email, and whether each sign-in still works |
| `logout <name>` | Revoke the account's access at Google and delete its local sign-in |
| `serve` (or no command) | Serve every account. `\\127.0.0.1\<name>` is one drive; `\\127.0.0.1\` shows them all as folders |
| `mount <name> <X:>` / `unmount <X:>` | Mount or unmount a drive with the right options |

## Sign-in and auto-refresh
- Each account is stored in `%USERPROFILE%\.gdrive-nfs\accounts\<name>.json` (the client in
  `client.json`). These files give full access to the Drive: keep them private.
- **Access tokens refresh automatically**: Google's tokens last one hour, and the server renews them
  two minutes before they expire, for as long as it runs.
- **New logins are picked up live**: running `login` while the server is running adds the new drive,
  or swaps in the new sign-in for an existing one, within about 3 seconds. No restart, and mounted
  drive letters keep working.
- The server checks every sign-in every 15 minutes and logs clearly when one stops working, with
  the command to fix it.
- **7-day limit**: while the Google app is in *Testing* mode, Google expires its sign-ins after 7 days.
  Fix this once by setting the app to *In production* (Google Cloud console → Google Auth Platform →
  Audience → Publish app). For personal use no Google review is needed; you just see an
  "unverified app" warning when signing in.
- Every extra Google account must be added as a **test user** (same Audience page) while the app is
  in Testing mode, or Google refuses the sign-in.

## Performance and memory
- **Reads** download 4 MB chunks into a read cache with read-ahead. The cache is shared by all drives
  and capped at 128 MB. Concurrent reads of the same chunk share one download.
- **Writes** go to a temporary spool file on local disk, never whole files in RAM. They are uploaded
  in streamed 8 MB pieces 2 seconds after the last write (Google Drive cannot change part of a file).
- Listings and file details are cached for 10 seconds. A stale file refreshes its whole folder in one
  API call, and parallel identical listings share one call.
- Transient Google errors (network blips, rate limits, 5xx) are retried with backoff. Failed uploads
  retry with backoff up to every 60 s, and the data stays in the spool meanwhile.
- Expired cache entries are swept every 30 s. The server logs a status line every 10 minutes
  (files known, pending uploads, cache size, API calls).
- The mount uses 1 MB read/write sizes (`rsize=1024,wsize=1024`).

## Limits
- Windows' NFS client renames and moves files by **copying then deleting**, so renaming a big file
  downloads and re-uploads it. Renaming **folders** is not supported. Moving files between two
  drives works (Windows copies them).
- Google Docs/Sheets/Slides are not exported. If a folder holds several files with the same name
  (Drive allows that), only the first is visible.
- Changes made elsewhere (drive.google.com, phone) show up within 10 seconds.
- Deleting goes to the Google Drive **Trash**.
- Ctrl+C uploads pending changes before exiting. If an upload still fails, a copy is saved in
  `%USERPROFILE%\.gdrive-nfs\unsaved\<name>\` so nothing is lost. A crash or power cut before the
  upload loses changes made in the last ~2 seconds.
- The server remembers each file it has seen (about 100 bytes per file) until it restarts.
- No symlinks. Permissions and timestamps are not stored.

## One-time setup
1. **Windows NFS client** (needs admin): run `scripts\enable-nfs-client.ps1` as administrator, or
   Settings → System → Optional features → More Windows features → **Services for NFS → Client for NFS**.
2. **Google OAuth client**: in [Google Cloud Console](https://console.cloud.google.com/) create a
   project, enable the **Google Drive API**, set up the consent screen (External), add your
   Google accounts as test users, and create an **OAuth client ID** of type **Desktop app**.
   Download its JSON file for the first `login`.

Settings (environment variables): `BIND` (default `127.0.0.1:111`; Windows needs port 111),
`RUST_LOG` (default `info,nfsserve=error`), `SPOOL_DIR` (default `%TEMP%\gdrive-nfs-spool`).

## Testing without Google
```powershell
$env:BACKEND = "fs"; $env:FS_DRIVES = "a=C:\test\a;b=C:\test\b"; .\target\release\gdrive-nfs.exe
cargo run --release --example smoke -- 127.0.0.1:111 a C:\test\a b
cargo test --release
```
`C:\test\a` needs `hello.txt` containing `hello from disk` + newline, and `big.bin` (300000 bytes,
byte *i* = *i* mod 251). The smoke test (30 checks) speaks raw NFS: it mounts drives by name,
reads, writes, writes and reads a 20 MB file across chunk boundaries, truncates, renames, refuses
moves between drives, and deletes.

With a drive mounted as `X:`, `scripts\test-mount.ps1 -Drive X: -Served <folder>` checks it through
normal Windows file operations.
