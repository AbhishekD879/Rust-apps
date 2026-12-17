//! End-to-end smoke test: talks raw ONC-RPC (portmap, mount, NFSv3) to a running gdrive-nfs
//! and checks the results against the folder it serves.
//!
//! Usage: cargo run --example smoke -- <server addr> <share> <its folder> <second share>
//! (server started with BACKEND=fs FS_DRIVES="<share>=<its folder>;<second share>=<other folder>")
//! The folder must contain hello.txt ("hello from disk\n") and big.bin (300000 bytes, byte i = i % 251).

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::time::Duration;

struct Rpc {
    s: TcpStream,
    xid: u32,
}

struct Buf(Vec<u8>);
impl Buf {
    fn u32(&mut self, v: u32) -> &mut Self { self.0.extend_from_slice(&v.to_be_bytes()); self }
    fn u64(&mut self, v: u64) -> &mut Self { self.0.extend_from_slice(&v.to_be_bytes()); self }
    fn opaque(&mut self, d: &[u8]) -> &mut Self {
        self.u32(d.len() as u32);
        self.0.extend_from_slice(d);
        while !self.0.len().is_multiple_of(4) { self.0.push(0); }
        self
    }
    /// sattr3 with nothing set.
    fn empty_sattr(&mut self) -> &mut Self { for _ in 0..6 { self.u32(0); } self }
}

struct Rd<'a> { d: &'a [u8], p: usize }
impl<'a> Rd<'a> {
    fn u32(&mut self) -> u32 { let v = u32::from_be_bytes(self.d[self.p..self.p + 4].try_into().unwrap()); self.p += 4; v }
    fn opaque(&mut self) -> Vec<u8> {
        let n = self.u32() as usize;
        let v = self.d[self.p..self.p + n].to_vec();
        self.p += (n + 3) & !3;
        v
    }
    fn post_op_attr(&mut self) -> Option<u64> {
        if self.u32() == 0 { return None; }
        let start = self.p;
        self.p += 84; // fattr3
        Some(u64::from_be_bytes(self.d[start + 20..start + 28].try_into().unwrap())) // size
    }
}

impl Rpc {
    fn call(&mut self, prog: u32, vers: u32, proc_: u32, args: &[u8]) -> Vec<u8> {
        self.xid += 1;
        let mut b = Buf(Vec::new());
        b.u32(self.xid).u32(0).u32(2).u32(prog).u32(vers).u32(proc_).u32(0).u32(0).u32(0).u32(0);
        b.0.extend_from_slice(args);
        let mut msg = ((b.0.len() as u32) | 0x8000_0000).to_be_bytes().to_vec();
        msg.extend_from_slice(&b.0);
        self.s.write_all(&msg).unwrap();

        let mut reply = Vec::new();
        loop {
            let mut hdr = [0u8; 4];
            self.s.read_exact(&mut hdr).unwrap();
            let h = u32::from_be_bytes(hdr);
            let mut frag = vec![0u8; (h & 0x7fff_ffff) as usize];
            self.s.read_exact(&mut frag).unwrap();
            reply.extend_from_slice(&frag);
            if h & 0x8000_0000 != 0 { break; }
        }
        let mut r = Rd { d: &reply, p: 0 };
        assert_eq!(r.u32(), self.xid, "xid");
        assert_eq!(r.u32(), 1, "msg type");
        assert_eq!(r.u32(), 0, "reply accepted");
        r.u32(); r.opaque(); // verifier
        assert_eq!(r.u32(), 0, "accept_stat SUCCESS");
        reply[r.p..].to_vec()
    }

    fn nfs(&mut self, proc_: u32, args: &mut Buf) -> Vec<u8> { self.call(100003, 3, proc_, &args.0) }
}

fn ok(name: &str, cond: bool) {
    println!("{} {name}", if cond { "PASS" } else { "FAIL" });
    if !cond { std::process::exit(1); }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let addr = &args[1];
    let share = &args[2];
    let dir = PathBuf::from(&args[3]);
    let other = &args[4];
    let mut rpc = Rpc { s: TcpStream::connect(addr).unwrap(), xid: 0 };
    rpc.s.set_read_timeout(Some(Duration::from_secs(60))).unwrap();

    // Portmapper GETPORT(nfs, v3, tcp) — what Windows does first.
    let port_reply = rpc.call(100000, 2, 3, &Buf(Vec::new()).u32(100003).u32(3).u32(6).u32(0).0.clone());
    let port = Rd { d: &port_reply, p: 0 }.u32();
    ok(&format!("portmapper answers (nfs on port {port})"), port == addr.rsplit(':').next().unwrap().parse::<u32>().unwrap());

    let mount = |rpc: &mut Rpc, path: &str| -> Option<Vec<u8>> {
        let m = rpc.call(100005, 3, 1, &Buf(Vec::new()).opaque(path.as_bytes()).0.clone());
        let mut r = Rd { d: &m, p: 0 };
        if r.u32() != 0 { return None; }
        Some(r.opaque())
    };

    // The export root lists every drive.
    let top = mount(&mut rpc, "/").expect("mount /");
    let rd = rpc.nfs(16, Buf(Vec::new()).opaque(&top).u64(0).u64(0).u32(65536));
    let has = |rd: &[u8], n: &[u8]| rd.windows(n.len()).any(|w| w == n);
    ok("export root lists both drives", rd[..4] == [0, 0, 0, 0] && has(&rd, share.as_bytes()) && has(&rd, other.as_bytes()));
    ok("unknown share is refused", mount(&mut rpc, "/no-such-drive").is_none());

    let root = mount(&mut rpc, &format!("/{share}")).expect("mount share");
    ok(&format!("mount /{share}"), true);
    let other_root = mount(&mut rpc, &format!("/{other}")).expect("mount second share");

    // READDIR (what Windows uses).
    let rd = rpc.nfs(16, Buf(Vec::new()).opaque(&root).u64(0).u64(0).u32(65536));
    ok("readdir lists hello.txt and big.bin", rd[..4] == [0, 0, 0, 0] && has(&rd, b"hello.txt") && has(&rd, b"big.bin"));

    let lookup = |rpc: &mut Rpc, dirfh: &[u8], name: &str| -> Option<(Vec<u8>, u64)> {
        let x = rpc.nfs(3, Buf(Vec::new()).opaque(dirfh).opaque(name.as_bytes()));
        let mut r = Rd { d: &x, p: 0 };
        if r.u32() != 0 { return None; }
        let fh = r.opaque();
        Some((fh, r.post_op_attr().unwrap_or(0)))
    };
    let read = |rpc: &mut Rpc, fh: &[u8], off: u64, n: u32| -> Vec<u8> {
        let x = rpc.nfs(6, Buf(Vec::new()).opaque(fh).u64(off).u32(n));
        let mut r = Rd { d: &x, p: 0 };
        assert_eq!(r.u32(), 0, "read status");
        r.post_op_attr();
        r.u32();
        r.u32(); // eof
        r.opaque()
    };
    let write = |rpc: &mut Rpc, fh: &[u8], off: u64, data: &[u8]| -> bool {
        let w = rpc.nfs(7, Buf(Vec::new()).opaque(fh).u64(off).u32(data.len() as u32).u32(2).opaque(data));
        w[..4] == [0, 0, 0, 0]
    };
    let create = |rpc: &mut Rpc, dirfh: &[u8], name: &str| -> Vec<u8> {
        let c = rpc.nfs(8, Buf(Vec::new()).opaque(dirfh).opaque(name.as_bytes()).u32(0).empty_sattr());
        let mut r = Rd { d: &c, p: 0 };
        assert_eq!(r.u32(), 0, "create {name}");
        r.u32();
        r.opaque()
    };
    let wait_for = |path: PathBuf, want: &dyn Fn(&[u8]) -> bool| -> bool {
        for _ in 0..40 {
            if std::fs::read(&path).ok().is_some_and(|d| want(&d)) { return true; }
            std::thread::sleep(Duration::from_millis(250));
        }
        false
    };

    let (hello, size) = lookup(&mut rpc, &root, "hello.txt").expect("lookup hello.txt");
    ok("lookup hello.txt reports correct size", size == 16);
    ok("read hello.txt", read(&mut rpc, &hello, 0, 4096) == b"hello from disk\n");
    ok("lookup .. of a drive root leads to the export root", lookup(&mut rpc, &root, "..").is_some());

    let (big, _) = lookup(&mut rpc, &root, "big.bin").unwrap();
    let chunk = read(&mut rpc, &big, 200_000, 1000);
    ok("ranged read at offset 200000", chunk.len() == 1000 && chunk.iter().enumerate().all(|(i, b)| *b as usize == (200_000 + i) % 251));
    ok("lookup of missing file fails", lookup(&mut rpc, &root, "nope.txt").is_none());

    // CREATE + two WRITEs + READ back.
    let newfh = create(&mut rpc, &root, "new.txt");
    ok("write at offset 0", write(&mut rpc, &newfh, 0, b"abc"));
    ok("write at offset 3", write(&mut rpc, &newfh, 3, b"def"));
    ok("read back before upload", read(&mut rpc, &newfh, 0, 100) == b"abcdef");
    ok("new.txt uploaded to backend", wait_for(dir.join("new.txt"), &|d| d == b"abcdef"));

    // Overwrite in the middle of an existing file.
    ok("partial overwrite", write(&mut rpc, &hello, 6, b"FROM"));
    ok("partial overwrite uploaded", wait_for(dir.join("hello.txt"), &|d| d == b"hello FROM disk\n"));
    ok("read after upload sees new content", read(&mut rpc, &hello, 0, 100) == b"hello FROM disk\n");

    // 20 MB file in 1 MB writes (like Windows with wsize=1024), crossing several 4 MB chunks.
    let pattern = |i: usize| ((i * 7 + i / 4096) % 253) as u8;
    let total = 20 * 1024 * 1024;
    let bigfh = create(&mut rpc, &root, "twenty.bin");
    let mut all_ok = true;
    for off in (0..total).step_by(1 << 20) {
        let data: Vec<u8> = (off..off + (1 << 20)).map(pattern).collect();
        all_ok &= write(&mut rpc, &bigfh, off as u64, &data);
    }
    ok("20 MB written in 1 MB pieces", all_ok);
    ok("20 MB file uploaded byte-exact", wait_for(dir.join("twenty.bin"), &|d| d.len() == total && d.iter().enumerate().all(|(i, b)| *b == pattern(i))));
    // Re-read through the chunk cache, straddling the 4 MB and 8 MB boundaries.
    let (bigfh, size) = lookup(&mut rpc, &root, "twenty.bin").unwrap();
    ok("20 MB file size", size == total as u64);
    let mut good = true;
    for off in [4 * 1024 * 1024 - 500, 8 * 1024 * 1024 - 1, total - 1000] {
        let d = read(&mut rpc, &bigfh, off as u64, 1 << 20);
        let want = (total - off).min(1 << 20);
        good &= d.len() == want && d.iter().enumerate().all(|(i, b)| *b == pattern(off + i));
    }
    ok("reads across chunk boundaries and at end of file", good);

    // Truncate (SETATTR size) to 10 bytes.
    let sa = rpc.nfs(2, Buf(Vec::new()).opaque(&bigfh).u32(0).u32(0).u32(0).u32(1).u64(10).u32(0).u32(0).u32(0));
    ok("truncate to 10 bytes", sa[..4] == [0, 0, 0, 0]);
    ok("truncate uploaded", wait_for(dir.join("twenty.bin"), &|d| d.len() == 10 && d.iter().enumerate().all(|(i, b)| *b == pattern(i))));

    // MKDIR, RENAME into it, REMOVE.
    let mk = rpc.nfs(9, Buf(Vec::new()).opaque(&root).opaque(b"sub").empty_sattr());
    ok("mkdir sub", mk[..4] == [0, 0, 0, 0] && dir.join("sub").is_dir());
    let (subfh, _) = lookup(&mut rpc, &root, "sub").expect("lookup sub");
    let rn = rpc.nfs(14, Buf(Vec::new()).opaque(&root).opaque(b"new.txt").opaque(&subfh).opaque(b"moved.txt"));
    ok("rename new.txt -> sub/moved.txt", rn[..4] == [0, 0, 0, 0] && dir.join("sub/moved.txt").exists() && !dir.join("new.txt").exists());
    let (moved, _) = lookup(&mut rpc, &subfh, "moved.txt").expect("lookup moved");
    ok("read moved file", read(&mut rpc, &moved, 0, 100) == b"abcdef");

    // Moving between two drives must be refused (NFS3ERR_XDEV = 18), not half-done.
    let x = rpc.nfs(14, Buf(Vec::new()).opaque(&subfh).opaque(b"moved.txt").opaque(&other_root).opaque(b"x.txt"));
    ok("rename across drives is refused", x[..4] == 18u32.to_be_bytes() && dir.join("sub/moved.txt").exists());

    let rm = rpc.nfs(12, Buf(Vec::new()).opaque(&subfh).opaque(b"moved.txt"));
    ok("remove sub/moved.txt", rm[..4] == [0, 0, 0, 0] && !dir.join("sub/moved.txt").exists());
    let rm = rpc.nfs(12, Buf(Vec::new()).opaque(&root).opaque(b"twenty.bin"));
    ok("remove twenty.bin", rm[..4] == [0, 0, 0, 0] && !dir.join("twenty.bin").exists());

    // Folders: rename one that has a subfolder (Explorer's "New folder" then typing a name),
    // never overwrite another folder, never move a folder into itself.
    let mk = rpc.nfs(9, Buf(Vec::new()).opaque(&subfh).opaque(b"deep").empty_sattr());
    ok("mkdir sub/deep", mk[..4] == [0, 0, 0, 0]);
    let rn = rpc.nfs(14, Buf(Vec::new()).opaque(&root).opaque(b"sub").opaque(&root).opaque(b"renamed"));
    ok("rename folder sub -> renamed", rn[..4] == [0, 0, 0, 0] && dir.join("renamed/deep").is_dir() && !dir.join("sub").exists());
    let (renamed, _) = lookup(&mut rpc, &root, "renamed").expect("lookup renamed");
    ok("renamed folder's contents reachable", lookup(&mut rpc, &renamed, "deep").is_some());
    rpc.nfs(9, Buf(Vec::new()).opaque(&root).opaque(b"other").empty_sattr());
    let x = rpc.nfs(14, Buf(Vec::new()).opaque(&root).opaque(b"renamed").opaque(&root).opaque(b"other"));
    ok("folder never overwrites a folder (EXIST)", x[..4] == 17u32.to_be_bytes() && dir.join("renamed").is_dir() && dir.join("other").is_dir());
    let (deep, _) = lookup(&mut rpc, &renamed, "deep").expect("lookup deep");
    let x = rpc.nfs(14, Buf(Vec::new()).opaque(&root).opaque(b"renamed").opaque(&deep).opaque(b"loop"));
    ok("folder cannot move into itself (INVAL)", x[..4] == 22u32.to_be_bytes() && dir.join("renamed").is_dir());

    // Create then delete before the upload: nothing may appear afterwards.
    let tmp = create(&mut rpc, &root, "ephemeral.txt");
    write(&mut rpc, &tmp, 0, b"x");
    let rm = rpc.nfs(12, Buf(Vec::new()).opaque(&root).opaque(b"ephemeral.txt"));
    std::thread::sleep(Duration::from_secs(4));
    ok("file deleted before upload never reaches the backend", rm[..4] == [0, 0, 0, 0] && !dir.join("ephemeral.txt").exists());

    println!("all checks passed");
}
