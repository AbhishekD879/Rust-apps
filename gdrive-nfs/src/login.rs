//! Google accounts: sign-in (installed-app OAuth flow), storage, sign-in checks and sign-out.
//!
//! Each account is one file, `~/.gdrive-nfs/accounts/<name>.json`, holding the OAuth client and
//! the account's refresh token. The OAuth client itself is remembered in `~/.gdrive-nfs/client.json`
//! after the first login, so later logins only need a name.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

const SCOPE: &str = "https://www.googleapis.com/auth/drive";
const LOGIN_TIMEOUT: Duration = Duration::from_secs(300);

#[derive(Serialize, Deserialize, Clone)]
pub struct Client {
    pub client_id: String,
    pub client_secret: String,
}

#[derive(Serialize, Deserialize, Clone)]
pub struct Credentials {
    pub client_id: String,
    pub client_secret: String,
    pub refresh_token: String,
    #[serde(default)]
    pub email: Option<String>,
}

pub struct Account {
    pub name: String,
    pub path: PathBuf,
    pub creds: Credentials,
}

fn home() -> PathBuf {
    let h = std::env::var("USERPROFILE").or_else(|_| std::env::var("HOME")).unwrap_or_else(|_| ".".into());
    Path::new(&h).join(".gdrive-nfs")
}

pub fn accounts_dir() -> PathBuf {
    home().join("accounts")
}

pub fn client_path() -> PathBuf {
    home().join("client.json")
}

pub fn account_path(name: &str) -> PathBuf {
    accounts_dir().join(format!("{name}.json"))
}

pub fn check_name(name: &str) -> Result<()> {
    let ok = !name.is_empty()
        && name.len() <= 40
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    if !ok {
        bail!("account name '{name}' must be 1-40 letters, digits, '-' or '_' (it becomes the share name)");
    }
    Ok(())
}

/// Write via a temporary file and rename, so a running server never reads a half-written file.
fn write_atomic(path: &Path, text: &str) -> Result<()> {
    std::fs::create_dir_all(path.parent().unwrap())?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

/// Older versions kept a single login in ~/.gdrive-nfs/credentials.json; it becomes account "main".
fn migrate_legacy() {
    let legacy = home().join("credentials.json");
    let target = account_path("main");
    if legacy.exists() && !target.exists()
        && std::fs::create_dir_all(accounts_dir()).is_ok() && std::fs::rename(&legacy, &target).is_ok() {
            eprintln!("Moved your earlier sign-in to account 'main'.");
        }
    // Remember its OAuth client so new logins don't need the client file again.
    if !client_path().exists()
        && let Ok(Some(a)) = load_account("main") {
            let c = Client { client_id: a.creds.client_id, client_secret: a.creds.client_secret };
            let _ = write_atomic(&client_path(), &serde_json::to_string_pretty(&c).unwrap());
        }
}

pub fn load_account(name: &str) -> Result<Option<Account>> {
    let path = account_path(name);
    if !path.exists() {
        return Ok(None);
    }
    let text = std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
    let creds = serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
    Ok(Some(Account { name: name.to_string(), path, creds }))
}

pub fn list_accounts() -> Result<Vec<Account>> {
    migrate_legacy();
    let dir = accounts_dir();
    let mut out = Vec::new();
    let Ok(rd) = std::fs::read_dir(&dir) else { return Ok(out) };
    for e in rd.flatten() {
        let p = e.path();
        if p.extension().and_then(|x| x.to_str()) != Some("json") {
            continue;
        }
        let Some(name) = p.file_stem().and_then(|s| s.to_str()) else { continue };
        if check_name(name).is_err() {
            continue;
        }
        if let Some(a) = load_account(name)? {
            out.push(a);
        }
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(out)
}

pub fn modified(path: &Path) -> Option<SystemTime> {
    std::fs::metadata(path).and_then(|m| m.modified()).ok()
}

fn encode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

fn decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            // Work on bytes: slicing the &str here could panic inside a multi-byte character.
            b'%' if i + 3 <= b.len() => {
                let hex = |c: u8| (c as char).to_digit(16);
                match (hex(b[i + 1]), hex(b[i + 2])) {
                    (Some(h), Some(l)) => out.push((h * 16 + l) as u8),
                    _ => out.push(b'?'),
                }
                i += 3;
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn read_client_file(path: &Path) -> Result<Client> {
    #[derive(Deserialize)]
    struct F {
        installed: Option<Client>,
        web: Option<Client>,
    }
    let text = std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    let f: F = serde_json::from_str(&text).context("not a Google OAuth client JSON file")?;
    f.installed.or(f.web).context("JSON has no 'installed' section; create a 'Desktop app' OAuth client")
}

fn http() -> reqwest::Client {
    reqwest::Client::builder().timeout(Duration::from_secs(30)).build().expect("http client")
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: Option<String>,
    refresh_token: Option<String>,
    error: Option<String>,
    error_description: Option<String>,
}

/// Trade the refresh token for an access token: proves the sign-in still works.
pub async fn access_token(c: &Credentials) -> Result<String> {
    let resp = http()
        .post("https://oauth2.googleapis.com/token")
        .form(&[
            ("client_id", c.client_id.as_str()),
            ("client_secret", &c.client_secret),
            ("refresh_token", &c.refresh_token),
            ("grant_type", "refresh_token"),
        ])
        .send()
        .await
        .context("could not reach Google")?;
    let t: TokenResponse = resp.json().await.context("unexpected reply from Google")?;
    match (t.access_token, t.error) {
        (Some(a), _) => Ok(a),
        (None, Some(e)) if e == "invalid_grant" => {
            bail!("sign-in expired or was revoked (Google keeps sign-ins of apps in Testing mode for 7 days)")
        }
        (None, e) => bail!("Google refused the sign-in: {} {}", e.unwrap_or_default(), t.error_description.unwrap_or_default()),
    }
}

async fn email_of(access_token: &str) -> Option<String> {
    #[derive(Deserialize)]
    struct User {
        #[serde(rename = "emailAddress")]
        email: Option<String>,
    }
    #[derive(Deserialize)]
    struct About {
        user: Option<User>,
    }
    let a: About = http()
        .get("https://www.googleapis.com/drive/v3/about?fields=user(emailAddress)")
        .bearer_auth(access_token)
        .send()
        .await
        .ok()?
        .json()
        .await
        .ok()?;
    a.user?.email
}

pub async fn login(name: &str, client_file: Option<&Path>) -> Result<()> {
    check_name(name)?;
    migrate_legacy();
    let client = match client_file {
        Some(p) => {
            let c = read_client_file(p)?;
            write_atomic(&client_path(), &serde_json::to_string_pretty(&c)?)?;
            c
        }
        None => {
            let text = std::fs::read_to_string(client_path())
                .context("first login needs the OAuth client file: gdrive-nfs login <name> <client_secret.json>")?;
            serde_json::from_str(&text).context("parsing client.json")?
        }
    };

    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let redirect = format!("http://127.0.0.1:{}", listener.local_addr()?.port());
    let state = format!(
        "{:x}{:x}",
        std::process::id(),
        SystemTime::now().duration_since(SystemTime::UNIX_EPOCH)?.as_nanos()
    );
    // select_account lets you pick a different Google account for each drive.
    let url = format!(
        "https://accounts.google.com/o/oauth2/v2/auth?client_id={}&redirect_uri={}&response_type=code&scope={}&access_type=offline&prompt={}&state={}",
        encode(&client.client_id),
        encode(&redirect),
        encode(SCOPE),
        encode("consent select_account"),
        state
    );

    println!("Signing in account '{name}'. Opening Google sign-in in your browser; pick the Google account for this drive.");
    println!("If it does not open, visit:\n\n{url}\n");
    #[cfg(windows)]
    let _ = std::process::Command::new("rundll32").args(["url.dll,FileProtocolHandler", &url]).spawn();
    #[cfg(not(windows))]
    let _ = std::process::Command::new("xdg-open").arg(&url).spawn();

    let code = tokio::time::timeout(LOGIN_TIMEOUT, wait_for_code(&listener, &state))
        .await
        .context("timed out after 5 minutes waiting for the browser sign-in")??;

    let resp = http()
        .post("https://oauth2.googleapis.com/token")
        .form(&[
            ("code", code.as_str()),
            ("client_id", &client.client_id),
            ("client_secret", &client.client_secret),
            ("redirect_uri", &redirect),
            ("grant_type", "authorization_code"),
        ])
        .send()
        .await?;
    let t: TokenResponse = resp.json().await.context("unexpected reply from Google")?;
    let refresh_token = match t.refresh_token {
        Some(r) => r,
        None => bail!("token exchange failed: {} {}", t.error.unwrap_or_default(), t.error_description.unwrap_or_default()),
    };
    let email = match &t.access_token {
        Some(a) => email_of(a).await,
        None => None,
    };

    let creds = Credentials { client_id: client.client_id, client_secret: client.client_secret, refresh_token, email: email.clone() };
    let p = account_path(name);
    write_atomic(&p, &serde_json::to_string_pretty(&creds)?)?;
    println!(
        "Signed in '{name}'{}. Saved to {}",
        email.map(|e| format!(" as {e}")).unwrap_or_default(),
        p.display()
    );
    println!("A running gdrive-nfs server picks this up within a few seconds; no restart needed.");
    Ok(())
}

async fn wait_for_code(listener: &TcpListener, state: &str) -> Result<String> {
    loop {
        let (mut sock, _) = listener.accept().await?;
        let mut buf = vec![0u8; 8192];
        let n = match tokio::time::timeout(Duration::from_secs(10), sock.read(&mut buf)).await {
            Ok(Ok(n)) => n,
            _ => continue,
        };
        let req = String::from_utf8_lossy(&buf[..n]);
        let target = req.split_whitespace().nth(1).unwrap_or("");
        let query = target.split_once('?').map(|(_, q)| q).unwrap_or("");
        let params: Vec<(String, String)> =
            query.split('&').filter_map(|kv| kv.split_once('=')).map(|(k, v)| (k.to_string(), decode(v))).collect();
        let get = |k: &str| params.iter().find(|(pk, _)| pk == k).map(|(_, v)| v.clone());
        if get("state").as_deref() != Some(state) {
            let _ = sock.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n").await;
            continue; // e.g. a favicon request
        }
        let body = if get("code").is_some() {
            "Signed in. You can close this tab and go back to gdrive-nfs."
        } else {
            "Sign-in was cancelled or failed. You can close this tab."
        };
        let _ = sock
            .write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\n\r\n{body}", body.len()).as_bytes())
            .await;
        return match get("code") {
            Some(c) => Ok(c),
            None => match get("error").as_deref() {
                Some("access_denied") => bail!(
                    "Google denied access. If this is a different Google account, add it as a test user \
                     (Google Cloud console > Google Auth Platform > Audience > Test users), then try again."
                ),
                e => bail!("Google returned an error: {}", e.unwrap_or("unknown")),
            },
        };
    }
}

/// `gdrive-nfs accounts`: list accounts and check that each sign-in still works.
pub async fn show_accounts() -> Result<()> {
    let accounts = list_accounts()?;
    if accounts.is_empty() {
        println!("No accounts yet. Sign in with: gdrive-nfs login <name> <client_secret.json>");
        return Ok(());
    }
    for mut a in accounts {
        let status = match access_token(&a.creds).await {
            Ok(token) => {
                // Sign-ins from older versions did not record the email; fill it in once.
                if a.creds.email.is_none()
                    && let Some(e) = email_of(&token).await {
                        a.creds.email = Some(e);
                        let _ = write_atomic(&a.path, &serde_json::to_string_pretty(&a.creds)?);
                    }
                "signed in".to_string()
            }
            Err(e) => format!("NEEDS LOGIN ({e}): gdrive-nfs login {}", a.name),
        };
        println!("{:<16} {:<32} {status}", a.name, a.creds.email.as_deref().unwrap_or("-"));
    }
    Ok(())
}

/// `gdrive-nfs logout <name>`: revoke the sign-in at Google and delete the local file.
pub async fn logout(name: &str) -> Result<()> {
    check_name(name)?;
    let a = load_account(name)?.with_context(|| format!("no account named '{name}'"))?;
    let revoked = http()
        .post("https://oauth2.googleapis.com/revoke")
        .form(&[("token", a.creds.refresh_token.as_str())])
        .send()
        .await
        .map(|r| r.status().is_success())
        .unwrap_or(false);
    std::fs::remove_file(&a.path)?;
    println!(
        "Signed out '{name}'{}.",
        if revoked { " and revoked its access at Google" } else { " (Google did not confirm the revoke; the local sign-in is deleted)" }
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        assert!(check_name("work").is_ok());
        assert!(check_name("my_drive-2").is_ok());
        assert!(check_name("").is_err());
        assert!(check_name("a/b").is_err());
        assert!(check_name("..").is_err());
        assert!(check_name("x y").is_err());
    }

    #[test]
    fn decoding() {
        assert_eq!(decode("a%20b+c"), "a b c");
        assert_eq!(decode("4%2F0Ab"), "4/0Ab");
        assert_eq!(decode("bad%2"), "bad%2");
        assert_eq!(decode("%zz"), "?");
    }
}
