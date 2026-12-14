//! Build an xv6 file-system image.
//!
//! Disk layout:
//! [ boot block | sb block | log | inode blocks | free bit map | data blocks ]

use std::env;
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::process;

use xv6_shared::layout::*;

struct Disk {
    file: File,
}

impl Disk {
    fn wsect(&mut self, sec: u32, buf: &[u8; BSIZE as usize]) {
        let offset = sec as u64 * BSIZE as u64;
        self.file
            .seek(SeekFrom::Start(offset))
            .unwrap_or_else(|e| die("lseek", e));
        self.file.write_all(buf).unwrap_or_else(|e| die("write", e));
    }

    fn rsect(&mut self, sec: u32) -> [u8; BSIZE as usize] {
        let offset = sec as u64 * BSIZE as u64;
        self.file
            .seek(SeekFrom::Start(offset))
            .unwrap_or_else(|e| die("lseek", e));
        let mut buf = [0u8; BSIZE as usize];
        self.file
            .read_exact(&mut buf)
            .unwrap_or_else(|e| die("read", e));
        buf
    }
}

fn die(msg: &str, err: std::io::Error) -> ! {
    eprintln!("{}: {}", msg, err);
    process::exit(1);
}

fn put_u16(buf: &mut [u8], off: usize, value: u16) {
    buf[off..off + 2].copy_from_slice(&value.to_le_bytes());
}

fn put_u32(buf: &mut [u8], off: usize, value: u32) {
    buf[off..off + 4].copy_from_slice(&value.to_le_bytes());
}

fn get_u16(buf: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([buf[off], buf[off + 1]])
}

fn get_u32(buf: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]])
}

fn superblock_to_bytes(sb: &Superblock) -> [u8; 32] {
    let mut buf = [0u8; 32];
    put_u32(&mut buf, 0, sb.magic);
    put_u32(&mut buf, 4, sb.size);
    put_u32(&mut buf, 8, sb.nblocks);
    put_u32(&mut buf, 12, sb.ninodes);
    put_u32(&mut buf, 16, sb.nlog);
    put_u32(&mut buf, 20, sb.logstart);
    put_u32(&mut buf, 24, sb.inodestart);
    put_u32(&mut buf, 28, sb.bmapstart);
    buf
}

fn dinode_to_bytes(din: &Dinode) -> [u8; DINODE_SIZE] {
    let mut buf = [0u8; DINODE_SIZE];
    put_u16(&mut buf, 0, din.kind as u16);
    put_u16(&mut buf, 2, din.major as u16);
    put_u16(&mut buf, 4, din.minor as u16);
    put_u16(&mut buf, 6, din.nlink as u16);
    put_u32(&mut buf, 8, din.size);
    for (i, addr) in din.addrs.iter().enumerate() {
        put_u32(&mut buf, 12 + i * 4, *addr);
    }
    buf
}

fn dinode_from_bytes(buf: &[u8]) -> Dinode {
    let mut din = Dinode {
        kind: get_u16(buf, 0) as i16,
        major: get_u16(buf, 2) as i16,
        minor: get_u16(buf, 4) as i16,
        nlink: get_u16(buf, 6) as i16,
        size: get_u32(buf, 8),
        ..Default::default()
    };
    for (i, addr) in din.addrs.iter_mut().enumerate() {
        *addr = get_u32(buf, 12 + i * 4);
    }
    din
}

fn dirent_to_bytes(de: &Dirent) -> [u8; DIRENT_SIZE] {
    let mut buf = [0u8; DIRENT_SIZE];
    put_u16(&mut buf, 0, de.inum);
    buf[2..2 + DIRSIZ].copy_from_slice(&de.name);
    buf
}

fn winode(disk: &mut Disk, sb: &Superblock, inum: u32, din: &Dinode) {
    let bn = inum / IPB + sb.inodestart;
    let mut buf = disk.rsect(bn);
    let off = (inum as usize % IPB as usize) * DINODE_SIZE;
    buf[off..off + DINODE_SIZE].copy_from_slice(&dinode_to_bytes(din));
    disk.wsect(bn, &buf);
}

fn rinode(disk: &mut Disk, sb: &Superblock, inum: u32) -> Dinode {
    let bn = inum / IPB + sb.inodestart;
    let buf = disk.rsect(bn);
    let off = (inum as usize % IPB as usize) * DINODE_SIZE;
    dinode_from_bytes(&buf[off..off + DINODE_SIZE])
}

fn ialloc(disk: &mut Disk, sb: &Superblock, freeinode: &mut u32, kind: i16) -> u32 {
    let inum = *freeinode;
    *freeinode += 1;

    let din = Dinode {
        kind,
        nlink: 1,
        ..Default::default()
    };
    winode(disk, sb, inum, &din);
    inum
}

fn balloc(disk: &mut Disk, sb: &Superblock, used: u32) {
    println!("balloc: first {} blocks have been allocated", used);
    assert!(used < BPB);

    let mut buf = [0u8; BSIZE as usize];
    for i in 0..used as usize {
        buf[i / 8] |= 1u8 << (i % 8);
    }
    println!("balloc: write bitmap block at sector {}", sb.bmapstart);
    disk.wsect(sb.bmapstart, &buf);
}

fn iappend(disk: &mut Disk, sb: &Superblock, freeblock: &mut u32, inum: u32, data: &[u8]) {
    let mut din = rinode(disk, sb, inum);
    let mut off = din.size as usize;
    let mut n = data.len();
    let mut pos = 0usize;

    while n > 0 {
        let fbn = off / BSIZE as usize;
        assert!(fbn < MAXFILE as usize);

        let x = if fbn < NDIRECT {
            if din.addrs[fbn] == 0 {
                din.addrs[fbn] = *freeblock;
                *freeblock += 1;
            }
            din.addrs[fbn]
        } else {
            if din.addrs[NDIRECT] == 0 {
                din.addrs[NDIRECT] = *freeblock;
                *freeblock += 1;
            }

            let bn = din.addrs[NDIRECT];
            let mut indirect = disk.rsect(bn);
            let idx = fbn - NDIRECT;
            if get_u32(&indirect, idx * 4) == 0 {
                put_u32(&mut indirect, idx * 4, *freeblock);
                *freeblock += 1;
                disk.wsect(bn, &indirect);
            }
            get_u32(&indirect, idx * 4)
        };

        let n1 = n.min((fbn + 1) * BSIZE as usize - off);
        let mut buf = disk.rsect(x);
        let dst = off - fbn * BSIZE as usize;
        buf[dst..dst + n1].copy_from_slice(&data[pos..pos + n1]);
        disk.wsect(x, &buf);

        n -= n1;
        off += n1;
        pos += n1;
    }

    din.size = off as u32;
    winode(disk, sb, inum, &din);
}

fn append_dirent(
    disk: &mut Disk,
    sb: &Superblock,
    freeblock: &mut u32,
    dirino: u32,
    inum: u32,
    name: &[u8],
) {
    let mut de = Dirent {
        inum: inum as u16,
        name: [0u8; DIRSIZ],
    };
    let len = name.len().min(DIRSIZ);
    de.name[..len].copy_from_slice(&name[..len]);

    iappend(disk, sb, freeblock, dirino, &dirent_to_bytes(&de));
}

fn main() {
    let args: Vec<String> = env::args().collect();
    if args.len() < 2 {
        eprintln!("Usage: mkfs fs.img files...");
        process::exit(1);
    }

    assert_eq!(BSIZE as usize % DINODE_SIZE, 0);
    assert_eq!(BSIZE as usize % DIRENT_SIZE, 0);

    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(&args[1])
        .unwrap_or_else(|e| die(&args[1], e));
    let mut disk = Disk { file };

    // 1 fs block = 1 disk sector
    let nbitmap = FSSIZE / BPB + 1;
    let ninodeblocks = NINODES / IPB + 1;
    let nlog = LOGBLOCKS + 1; // Header followed by LOGBLOCKS data blocks.
    let nmeta = 2 + nlog + ninodeblocks + nbitmap;
    let nblocks = FSSIZE - nmeta;

    let sb = Superblock {
        magic: FSMAGIC,
        size: FSSIZE,
        nblocks,
        ninodes: NINODES,
        nlog,
        logstart: 2,
        inodestart: 2 + nlog,
        bmapstart: 2 + nlog + ninodeblocks,
    };

    println!(
        "nmeta {} (boot, super, log blocks {}, inode blocks {}, bitmap blocks {}) blocks {} total {}",
        nmeta, nlog, ninodeblocks, nbitmap, nblocks, FSSIZE
    );

    let mut freeblock = nmeta; // the first free block that we can allocate

    let zeroes = [0u8; BSIZE as usize];
    for sec in 0..FSSIZE {
        disk.wsect(sec, &zeroes);
    }

    let mut buf = [0u8; BSIZE as usize];
    buf[..32].copy_from_slice(&superblock_to_bytes(&sb));
    disk.wsect(1, &buf);

    let mut freeinode = 1;
    let rootino = ialloc(&mut disk, &sb, &mut freeinode, T_DIR);
    assert_eq!(rootino, ROOTINO);

    append_dirent(&mut disk, &sb, &mut freeblock, rootino, rootino, b".");
    append_dirent(&mut disk, &sb, &mut freeblock, rootino, rootino, b"..");

    for arg in &args[2..] {
        // Get rid of "user/".
        let shortname = arg.strip_prefix("user/").unwrap_or(arg);
        assert!(!shortname.contains('/'), "{}", shortname);

        let mut f = File::open(arg).unwrap_or_else(|e| die(arg, e));

        // Skip leading _ in name when writing to file system.
        // The binaries are named _rm, _cat, etc. to keep the
        // build operating system from trying to execute them
        // in place of system binaries like rm and cat.
        let shortname = shortname.strip_prefix('_').unwrap_or(shortname);
        assert!(shortname.len() <= DIRSIZ);

        let inum = ialloc(&mut disk, &sb, &mut freeinode, T_FILE);
        append_dirent(
            &mut disk,
            &sb,
            &mut freeblock,
            rootino,
            inum,
            shortname.as_bytes(),
        );

        let mut buf = [0u8; BSIZE as usize];
        loop {
            let cc = f.read(&mut buf).unwrap_or_else(|e| die(arg, e));
            if cc == 0 {
                break;
            }
            iappend(&mut disk, &sb, &mut freeblock, inum, &buf[..cc]);
        }
    }

    // Fix size of root inode dir.
    let mut din = rinode(&mut disk, &sb, rootino);
    let off = (din.size / BSIZE + 1) * BSIZE;
    din.size = off;
    winode(&mut disk, &sb, rootino, &din);

    balloc(&mut disk, &sb, freeblock);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dinode_round_trip() {
        let mut addrs = [0u32; NDIRECT + 1];
        for (i, slot) in addrs.iter_mut().enumerate() {
            *slot = 100 + i as u32;
        }
        let original = Dinode {
            kind: T_FILE,
            major: 1,
            minor: 2,
            nlink: 3,
            size: 12345,
            addrs,
        };
        let bytes = dinode_to_bytes(&original);
        let decoded = dinode_from_bytes(&bytes);
        assert_eq!(decoded.kind, original.kind);
        assert_eq!(decoded.major, original.major);
        assert_eq!(decoded.minor, original.minor);
        assert_eq!(decoded.nlink, original.nlink);
        assert_eq!(decoded.size, original.size);
        assert_eq!(decoded.addrs, original.addrs);
    }

    #[test]
    fn superblock_and_dirent_encoding() {
        let sb = Superblock {
            magic: FSMAGIC,
            size: FSSIZE,
            nblocks: 1953,
            ninodes: NINODES,
            nlog: LOGBLOCKS + 1,
            logstart: 2,
            inodestart: 33,
            bmapstart: 46,
        };
        let raw = superblock_to_bytes(&sb);
        assert_eq!(get_u32(&raw, 0), FSMAGIC);
        assert_eq!(get_u32(&raw, 4), FSSIZE);
        assert_eq!(get_u32(&raw, 28), 46);

        let mut name = [0u8; DIRSIZ];
        name[..4].copy_from_slice(b"init");
        let de = Dirent { inum: 7, name };
        let de_raw = dirent_to_bytes(&de);
        assert_eq!(get_u16(&de_raw, 0), 7);
        assert_eq!(&de_raw[2..6], b"init");
        assert_eq!(&de_raw[6..], &[0u8; DIRSIZ - 4]);
    }
}
