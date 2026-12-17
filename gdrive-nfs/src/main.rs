//! `gdrive-nfs` command line: sign in accounts, serve them over NFS, mount drive letters.

use anyhow::{bail, Context, Result};
use gdrive_nfs::server::{Backend, Server, DEFAULT_BIND};
use gdrive_nfs::{login, mounts};

const USAGE: &str = "\
gdrive-nfs: mount Google Drives as NFS shares

  gdrive-nfs login <name> [client_secret.json]   sign in a Google account as drive <name>
                                                 (the client file is only needed the first time)
  gdrive-nfs accounts                            list accounts and check their sign-ins
  gdrive-nfs logout <name>                       sign out and forget an account
  gdrive-nfs serve                               serve every account (the default)
  gdrive-nfs mount <name> <X:>                   mount drive <name> as a drive letter
  gdrive-nfs unmount <X:>                        unmount a drive letter

Settings (environment): BIND (default 127.0.0.1:111), RUST_LOG (default info,nfsserve=error).
Testing without Google: BACKEND=fs FS_DRIVES=\"a=C:\\dir1;b=C:\\dir2\"";

fn backend_from_env() -> Result<Backend> {
    match std::env::var("BACKEND").unwrap_or_else(|_| "gdrive".into()).as_str() {
        "gdrive" => Ok(Backend::Gdrive),
        "fs" => {
            let spec = std::env::var("FS_DRIVES").context("BACKEND=fs needs FS_DRIVES=\"name=C:\\dir;name2=C:\\dir2\"")?;
            let mut dirs = Vec::new();
            for part in spec.split(';').filter(|p| !p.trim().is_empty()) {
                let (name, dir) = part.split_once('=').context("FS_DRIVES entries look like name=C:\\dir")?;
                dirs.push((name.to_string(), dir.to_string()));
            }
            Ok(Backend::Local(dirs))
        }
        other => bail!("unknown BACKEND '{other}' (use gdrive or fs)"),
    }
}

async fn serve() -> Result<()> {
    let bind = std::env::var("BIND").unwrap_or_else(|_| DEFAULT_BIND.into());
    let mut server = Server::start(&bind, backend_from_env()?).await?;
    tracing::info!("mount a drive with: gdrive-nfs mount <name> X:");
    tokio::select! {
        r = server.failed() => return r,
        _ = tokio::signal::ctrl_c() => {}
    }
    tracing::info!("stopping: uploading pending changes (press Ctrl+C again to quit without waiting)");
    tokio::select! {
        _ = server.stop() => {}
        _ = tokio::signal::ctrl_c() => tracing::warn!("quit without finishing uploads"),
    }
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info,nfsserve=error".into()),
        )
        .init();

    let args: Vec<String> = std::env::args().skip(1).collect();
    let a: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
    match a.as_slice() {
        [] | ["serve"] => serve().await,
        ["login", name] => login::login(name, None).await,
        ["login", name, file] => login::login(name, Some(std::path::Path::new(file))).await,
        ["login"] => bail!("give the account a name, e.g.: gdrive-nfs login work <client_secret.json>"),
        ["accounts"] => login::show_accounts().await,
        ["logout", name] => login::logout(name).await,
        ["mount", name, letter] => {
            mounts::mount(name, letter)?;
            println!("{} is now drive {name}", mounts::drive_letter(letter)?);
            Ok(())
        }
        ["unmount", letter] | ["umount", letter] => {
            mounts::unmount(letter)?;
            println!("{} unmounted", mounts::drive_letter(letter)?);
            Ok(())
        }
        ["help"] | ["-h"] | ["--help"] => {
            println!("{USAGE}");
            Ok(())
        }
        _ => bail!("unknown command\n\n{USAGE}"),
    }
}
