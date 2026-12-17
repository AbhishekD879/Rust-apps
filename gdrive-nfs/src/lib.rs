//! gdrive-nfs: serve one or more Google Drives (or local folders, for testing) as NFSv3 shares.
//!
//! Storage access goes through Apache OpenDAL; the NFS protocol is handled by nfsserve.
//! Every signed-in account is a share: `\\127.0.0.1\<name>`. Used by the `gdrive-nfs` command
//! line tool and by the desktop app in `gui/`.

pub mod cache;
pub mod fs;
pub mod login;
pub mod mounts;
pub mod multi;
pub mod server;
