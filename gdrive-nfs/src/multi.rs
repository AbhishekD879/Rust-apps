//! Several drives behind one NFS server.
//!
//! Windows only talks to the NFS portmapper on port 111, so all drives share one server. The
//! export root is a virtual folder with one subfolder per account; `\\127.0.0.1\<name>` mounts
//! one drive. File ids carry the drive number in their top bits.

use std::sync::{Arc, RwLock};

use async_trait::async_trait;
use nfsserve::nfs::{fattr3, fileid3, filename3, ftype3, nfspath3, nfsstat3, nfstime3, sattr3, specdata3};
use nfsserve::vfs::{DirEntry, NFSFileSystem, ReadDirResult, VFSCapabilities};

use crate::fs::DriveFs;

const ROOT: fileid3 = 1;
const SHIFT: u32 = 40;
const LOCAL_MASK: u64 = (1 << SHIFT) - 1;
const DRIVE_ROOT_LOCAL: fileid3 = 1;

/// Drives are only ever appended, so a drive's number (and every file id) stays valid.
#[derive(Default)]
pub struct MultiFs {
    drives: RwLock<Vec<Arc<DriveFs>>>,
}

enum Target {
    Root,
    Drive(Arc<DriveFs>, usize, fileid3),
}

impl MultiFs {
    pub fn add(&self, fs: Arc<DriveFs>) {
        self.drives.write().unwrap().push(fs);
    }

    pub fn drives(&self) -> Vec<Arc<DriveFs>> {
        self.drives.read().unwrap().clone()
    }

    pub fn get(&self, name: &str) -> Option<Arc<DriveFs>> {
        self.drives.read().unwrap().iter().find(|d| d.name == name).cloned()
    }

    fn split(&self, id: fileid3) -> Result<Target, nfsstat3> {
        if id == ROOT {
            return Ok(Target::Root);
        }
        let d = (id >> SHIFT) as usize;
        let drives = self.drives.read().unwrap();
        if d == 0 || d > drives.len() {
            return Err(nfsstat3::NFS3ERR_STALE);
        }
        Ok(Target::Drive(drives[d - 1].clone(), d, id & LOCAL_MASK))
    }

    fn global(d: usize, local: fileid3) -> Result<fileid3, nfsstat3> {
        if local > LOCAL_MASK {
            return Err(nfsstat3::NFS3ERR_SERVERFAULT);
        }
        Ok(((d as u64) << SHIFT) | local)
    }

    fn fix(d: usize, mut a: fattr3) -> Result<fattr3, nfsstat3> {
        a.fileid = Self::global(d, a.fileid)?;
        Ok(a)
    }

    fn root_attr() -> fattr3 {
        // Fixed time: a changing mtime would make clients keep re-reading the folder.
        let t = nfstime3 { seconds: 0, nseconds: 0 };
        fattr3 {
            ftype: ftype3::NF3DIR,
            mode: 0o555,
            nlink: 2,
            uid: 0,
            gid: 0,
            size: 0,
            used: 0,
            rdev: specdata3::default(),
            fsid: 0,
            fileid: ROOT,
            atime: t,
            mtime: t,
            ctime: t,
        }
    }

    fn same_drive(&self, a: fileid3, b: fileid3) -> Result<(Arc<DriveFs>, usize, fileid3, fileid3), nfsstat3> {
        match (self.split(a)?, self.split(b)?) {
            (Target::Drive(fa, da, la), Target::Drive(_, db, lb)) if da == db => Ok((fa, da, la, lb)),
            (Target::Drive(..), Target::Drive(..)) => Err(nfsstat3::NFS3ERR_XDEV),
            _ => Err(nfsstat3::NFS3ERR_ACCES),
        }
    }
}

#[async_trait]
impl NFSFileSystem for MultiFs {
    fn capabilities(&self) -> VFSCapabilities {
        VFSCapabilities::ReadWrite
    }

    fn root_dir(&self) -> fileid3 {
        ROOT
    }

    async fn lookup(&self, dirid: fileid3, filename: &filename3) -> Result<fileid3, nfsstat3> {
        match self.split(dirid)? {
            Target::Root => {
                if &filename.0[..] == b"." || &filename.0[..] == b".." {
                    return Ok(ROOT);
                }
                let i = self.drives.read().unwrap().iter().position(|d| d.name.as_bytes() == &filename.0[..]).ok_or(nfsstat3::NFS3ERR_NOENT)?;
                Self::global(i + 1, DRIVE_ROOT_LOCAL)
            }
            Target::Drive(fs, d, local) => {
                if local == DRIVE_ROOT_LOCAL && &filename.0[..] == b".." {
                    return Ok(ROOT);
                }
                Self::global(d, fs.lookup(local, filename).await?)
            }
        }
    }

    async fn getattr(&self, id: fileid3) -> Result<fattr3, nfsstat3> {
        match self.split(id)? {
            Target::Root => Ok(Self::root_attr()),
            Target::Drive(fs, d, local) => Self::fix(d, fs.getattr(local).await?),
        }
    }

    async fn setattr(&self, id: fileid3, a: sattr3) -> Result<fattr3, nfsstat3> {
        match self.split(id)? {
            Target::Root => Ok(Self::root_attr()),
            Target::Drive(fs, d, local) => Self::fix(d, fs.setattr(local, a).await?),
        }
    }

    async fn read(&self, id: fileid3, offset: u64, count: u32) -> Result<(Vec<u8>, bool), nfsstat3> {
        match self.split(id)? {
            Target::Root => Err(nfsstat3::NFS3ERR_ISDIR),
            Target::Drive(fs, _, local) => fs.read(local, offset, count).await,
        }
    }

    async fn write(&self, id: fileid3, offset: u64, data: &[u8]) -> Result<fattr3, nfsstat3> {
        match self.split(id)? {
            Target::Root => Err(nfsstat3::NFS3ERR_ISDIR),
            Target::Drive(fs, d, local) => Self::fix(d, fs.write(local, offset, data).await?),
        }
    }

    async fn create(&self, dirid: fileid3, name: &filename3, a: sattr3) -> Result<(fileid3, fattr3), nfsstat3> {
        match self.split(dirid)? {
            Target::Root => Err(nfsstat3::NFS3ERR_ACCES),
            Target::Drive(fs, d, local) => {
                let (id, attr) = fs.create(local, name, a).await?;
                Ok((Self::global(d, id)?, Self::fix(d, attr)?))
            }
        }
    }

    async fn create_exclusive(&self, dirid: fileid3, name: &filename3) -> Result<fileid3, nfsstat3> {
        match self.split(dirid)? {
            Target::Root => Err(nfsstat3::NFS3ERR_ACCES),
            Target::Drive(fs, d, local) => Self::global(d, fs.create_exclusive(local, name).await?),
        }
    }

    async fn mkdir(&self, dirid: fileid3, name: &filename3) -> Result<(fileid3, fattr3), nfsstat3> {
        match self.split(dirid)? {
            Target::Root => Err(nfsstat3::NFS3ERR_ACCES),
            Target::Drive(fs, d, local) => {
                let (id, attr) = fs.mkdir(local, name).await?;
                Ok((Self::global(d, id)?, Self::fix(d, attr)?))
            }
        }
    }

    async fn remove(&self, dirid: fileid3, name: &filename3) -> Result<(), nfsstat3> {
        match self.split(dirid)? {
            Target::Root => Err(nfsstat3::NFS3ERR_ACCES),
            Target::Drive(fs, _, local) => fs.remove(local, name).await,
        }
    }

    async fn rename(&self, from_dir: fileid3, from: &filename3, to_dir: fileid3, to: &filename3) -> Result<(), nfsstat3> {
        let (fs, _, lf, lt) = self.same_drive(from_dir, to_dir)?;
        fs.rename(lf, from, lt, to).await
    }

    async fn readdir(&self, dirid: fileid3, start_after: fileid3, max_entries: usize) -> Result<ReadDirResult, nfsstat3> {
        match self.split(dirid)? {
            Target::Root => {
                let mut entries = Vec::new();
                let mut end = true;
                for (i, fs) in self.drives().iter().enumerate() {
                    let id = Self::global(i + 1, DRIVE_ROOT_LOCAL)?;
                    if id <= start_after {
                        continue;
                    }
                    if entries.len() == max_entries {
                        end = false;
                        break;
                    }
                    let attr = match fs.getattr(DRIVE_ROOT_LOCAL).await {
                        Ok(a) => Self::fix(i + 1, a)?,
                        Err(_) => continue,
                    };
                    entries.push(DirEntry { fileid: id, name: fs.name.as_bytes().into(), attr });
                }
                Ok(ReadDirResult { end, entries })
            }
            Target::Drive(fs, d, local) => {
                let after = if start_after == 0 { 0 } else { start_after & LOCAL_MASK };
                let mut r = fs.readdir(local, after, max_entries).await?;
                for e in &mut r.entries {
                    e.fileid = Self::global(d, e.fileid)?;
                    e.attr.fileid = e.fileid;
                }
                Ok(r)
            }
        }
    }

    async fn symlink(&self, _: fileid3, _: &filename3, _: &nfspath3, _: &sattr3) -> Result<(fileid3, fattr3), nfsstat3> {
        Err(nfsstat3::NFS3ERR_NOTSUPP)
    }

    async fn readlink(&self, _: fileid3) -> Result<nfspath3, nfsstat3> {
        Err(nfsstat3::NFS3ERR_NOTSUPP)
    }
}

/// nfsserve takes the filesystem by value; this keeps a handle for the rest of the program.
pub struct Shared(pub Arc<MultiFs>);

#[async_trait]
impl NFSFileSystem for Shared {
    fn capabilities(&self) -> VFSCapabilities { self.0.capabilities() }
    fn root_dir(&self) -> fileid3 { self.0.root_dir() }
    async fn lookup(&self, d: fileid3, n: &filename3) -> Result<fileid3, nfsstat3> { self.0.lookup(d, n).await }
    async fn getattr(&self, id: fileid3) -> Result<fattr3, nfsstat3> { self.0.getattr(id).await }
    async fn setattr(&self, id: fileid3, a: sattr3) -> Result<fattr3, nfsstat3> { self.0.setattr(id, a).await }
    async fn read(&self, id: fileid3, o: u64, c: u32) -> Result<(Vec<u8>, bool), nfsstat3> { self.0.read(id, o, c).await }
    async fn write(&self, id: fileid3, o: u64, d: &[u8]) -> Result<fattr3, nfsstat3> { self.0.write(id, o, d).await }
    async fn create(&self, d: fileid3, n: &filename3, a: sattr3) -> Result<(fileid3, fattr3), nfsstat3> { self.0.create(d, n, a).await }
    async fn create_exclusive(&self, d: fileid3, n: &filename3) -> Result<fileid3, nfsstat3> { self.0.create_exclusive(d, n).await }
    async fn mkdir(&self, d: fileid3, n: &filename3) -> Result<(fileid3, fattr3), nfsstat3> { self.0.mkdir(d, n).await }
    async fn remove(&self, d: fileid3, n: &filename3) -> Result<(), nfsstat3> { self.0.remove(d, n).await }
    async fn rename(&self, fd: fileid3, f: &filename3, td: fileid3, t: &filename3) -> Result<(), nfsstat3> { self.0.rename(fd, f, td, t).await }
    async fn readdir(&self, d: fileid3, s: fileid3, m: usize) -> Result<ReadDirResult, nfsstat3> { self.0.readdir(d, s, m).await }
    async fn symlink(&self, d: fileid3, n: &filename3, l: &nfspath3, a: &sattr3) -> Result<(fileid3, fattr3), nfsstat3> { self.0.symlink(d, n, l, a).await }
    async fn readlink(&self, id: fileid3) -> Result<nfspath3, nfsstat3> { self.0.readlink(id).await }
}
