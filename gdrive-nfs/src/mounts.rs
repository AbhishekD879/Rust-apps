//! Windows drive letters: mount and unmount drives, and see which letters are in use.

use std::process::Command;

use anyhow::{bail, Context, Result};

/// Options for Windows' mount.exe. Each must be its own `-o`: a comma-separated list is not
/// applied, and the drive then gets Windows' defaults (a 1.6 s timeout with one retry, which
/// makes copies, moves and deletes fail whenever Google Drive takes a few seconds).
/// timeout is in seconds (Windows caps it at 10); with retry=10 a slow call may take ~100 s
/// before Windows reports an error. 1024 KB reads and writes per request.
pub const MOUNT_OPTS: &[&str] = &[
    "anon",
    "nolock",
    "mtype=soft",
    "timeout=60",
    "retry=10",
    "rsize=1024",
    "wsize=1024",
    "fileaccess=777",
    "casesensitive=no",
    "lang=ansi",
];

fn mount_args(name: &str, letter: &str) -> Vec<String> {
    let mut args: Vec<String> = MOUNT_OPTS.iter().flat_map(|o| ["-o".to_string(), o.to_string()]).collect();
    args.push(format!("\\\\127.0.0.1\\{name}"));
    args.push(letter.to_string());
    args
}

fn command(exe: &str) -> Command {
    let mut c = Command::new(exe);
    #[cfg(windows)]
    {
        // Don't flash a console window when called from the desktop app.
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        c.creation_flags(CREATE_NO_WINDOW);
    }
    c
}

fn run(exe: &str, args: &[&str]) -> Result<String> {
    let out = command(exe).args(args).output().with_context(|| format!("running {exe}"))?;
    let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    if !out.status.success() {
        let msg = text.lines().map(str::trim).filter(|l| !l.is_empty()).collect::<Vec<_>>().join(" ");
        bail!("{exe} failed: {msg}");
    }
    Ok(text)
}

/// "x", "X:", "X:\" -> "X:".
pub fn drive_letter(s: &str) -> Result<String> {
    let l = s.trim_end_matches(['\\', '/']).trim_end_matches(':');
    if l.len() != 1 || !l.chars().all(|c| c.is_ascii_alphabetic()) {
        bail!("'{s}' is not a drive letter like X:");
    }
    Ok(format!("{}:", l.to_ascii_uppercase()))
}

pub fn mount(name: &str, letter: &str) -> Result<()> {
    crate::login::check_name(name)?;
    let letter = drive_letter(letter)?;
    let args = mount_args(name, &letter);
    run("mount.exe", &args.iter().map(String::as_str).collect::<Vec<_>>())?;
    Ok(())
}

pub fn unmount(letter: &str) -> Result<()> {
    run("umount.exe", &["-f", &drive_letter(letter)?])?;
    Ok(())
}

/// (letter, share name) of every drive mounted from this server.
pub fn mounted() -> Vec<(String, String)> {
    let Ok(text) = run("mount.exe", &[]) else { return Vec::new() };
    parse_mounts(&text)
}

fn parse_mounts(text: &str) -> Vec<(String, String)> {
    text.lines()
        .filter_map(|l| {
            let mut parts = l.split_whitespace();
            let letter = parts.next()?;
            let remote = parts.next()?;
            let name = remote.strip_prefix("\\\\127.0.0.1\\")?;
            (letter.len() == 2 && letter.ends_with(':')).then(|| (letter.to_string(), name.trim_end_matches('\\').to_string()))
        })
        .collect()
}

/// Drive letters not used by any disk, share or mount, from Z: down to D:.
pub fn free_letters() -> Vec<String> {
    let used = mounted();
    ('D'..='Z')
        .rev()
        .map(|c| format!("{c}:"))
        .filter(|l| !std::path::Path::new(&format!("{l}\\")).exists() && !used.iter().any(|(m, _)| m == l))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn letters() {
        assert_eq!(drive_letter("x:").unwrap(), "X:");
        assert_eq!(drive_letter("Y").unwrap(), "Y:");
        assert_eq!(drive_letter("Z:\\").unwrap(), "Z:");
        assert!(drive_letter("XY:").is_err());
        assert!(drive_letter("1:").is_err());
    }

    #[test]
    fn each_option_gets_its_own_flag() {
        let a = mount_args("main", "X:");
        assert_eq!(&a[..4], ["-o", "anon", "-o", "nolock"]);
        assert!(a.iter().all(|s| !s.contains(',')));
        assert_eq!(a[a.len() - 2..], ["\\\\127.0.0.1\\main", "X:"]);
    }

    #[test]
    fn parses_mount_output() {
        let out = "Local    Remote                                 Properties\n\
                   -------------------------------------------------------------------------------\n\
                   X:       \\\\127.0.0.1\\main                       UID=-2, GID=-2\n\
                                                                    rsize=1048576, wsize=1048576\n\
                   Y:       \\\\127.0.0.1\\work                       UID=-2, GID=-2\n\
                   Z:       \\\\otherhost\\share                      UID=-2, GID=-2\n";
        assert_eq!(parse_mounts(out), vec![("X:".into(), "main".into()), ("Y:".into(), "work".into())]);
    }
}
