//! Build an xv6 file-system image.
//!
//! Disk layout:
//! [ boot block | sb block | log | inode blocks | free bit map | data blocks ]

use std::env;
use std::fs::{self, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::process;

use xv6_shared::layout::*;

struct Disk<F> {
    file: F,
}

impl<F: Read + Write + Seek> Disk<F> {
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

fn winode(disk: &mut Disk<impl Read + Write + Seek>, sb: &Superblock, inum: u32, din: &Dinode) {
    let bn = inum / IPB + sb.inodestart;
    let mut buf = disk.rsect(bn);
    let off = (inum as usize % IPB as usize) * DINODE_SIZE;
    buf[off..off + DINODE_SIZE].copy_from_slice(&dinode_to_bytes(din));
    disk.wsect(bn, &buf);
}

fn rinode(disk: &mut Disk<impl Read + Write + Seek>, sb: &Superblock, inum: u32) -> Dinode {
    let bn = inum / IPB + sb.inodestart;
    let buf = disk.rsect(bn);
    let off = (inum as usize % IPB as usize) * DINODE_SIZE;
    dinode_from_bytes(&buf[off..off + DINODE_SIZE])
}

fn ialloc(
    disk: &mut Disk<impl Read + Write + Seek>,
    sb: &Superblock,
    freeinode: &mut u32,
    kind: i16,
) -> u32 {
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

fn balloc(disk: &mut Disk<impl Read + Write + Seek>, sb: &Superblock, used: u32) {
    println!("balloc: first {} blocks have been allocated", used);
    assert!(used < BPB);

    let mut buf = [0u8; BSIZE as usize];
    for i in 0..used as usize {
        buf[i / 8] |= 1u8 << (i % 8);
    }
    println!("balloc: write bitmap block at sector {}", sb.bmapstart);
    disk.wsect(sb.bmapstart, &buf);
}

fn iappend(
    disk: &mut Disk<impl Read + Write + Seek>,
    sb: &Superblock,
    freeblock: &mut u32,
    inum: u32,
    data: &[u8],
) {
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
    disk: &mut Disk<impl Read + Write + Seek>,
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

struct ImageFile {
    name: String,
    data: Vec<u8>,
}

fn build_image<F: Read + Write + Seek>(disk: &mut Disk<F>, files: &[ImageFile]) {
    assert_eq!(BSIZE as usize % DINODE_SIZE, 0);
    assert_eq!(BSIZE as usize % DIRENT_SIZE, 0);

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
    let rootino = ialloc(disk, &sb, &mut freeinode, T_DIR);
    assert_eq!(rootino, ROOTINO);

    append_dirent(disk, &sb, &mut freeblock, rootino, rootino, b".");
    append_dirent(disk, &sb, &mut freeblock, rootino, rootino, b"..");

    for f in files {
        assert!(
            !f.name.contains('/'),
            "image entry name must not contain '/'"
        );
        assert!(f.name.len() <= DIRSIZ);

        let inum = ialloc(disk, &sb, &mut freeinode, T_FILE);
        append_dirent(disk, &sb, &mut freeblock, rootino, inum, f.name.as_bytes());
        iappend(disk, &sb, &mut freeblock, inum, &f.data);
    }

    // Fix size of root inode dir.
    let mut din = rinode(disk, &sb, rootino);
    let off = (din.size / BSIZE + 1) * BSIZE;
    din.size = off;
    winode(disk, &sb, rootino, &din);

    balloc(disk, &sb, freeblock);
}

fn main() {
    let args: Vec<String> = env::args().collect();
    if args.len() < 2 {
        eprintln!("Usage: mkfs fs.img files...");
        process::exit(1);
    }

    let mut files = Vec::new();
    for arg in &args[2..] {
        // Get rid of "user/".
        let shortname = arg.strip_prefix("user/").unwrap_or(arg);
        assert!(!shortname.contains('/'), "{}", shortname);

        // Skip leading _ in name when writing to file system.
        // The binaries are named _rm, _cat, etc. to keep the
        // build operating system from trying to execute them
        // in place of system binaries like rm and cat.
        let shortname = shortname.strip_prefix('_').unwrap_or(shortname);
        assert!(shortname.len() <= DIRSIZ);

        let data = fs::read(arg).unwrap_or_else(|e| die(arg, e));
        files.push(ImageFile {
            name: shortname.to_string(),
            data,
        });
    }

    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(&args[1])
        .unwrap_or_else(|e| die(&args[1], e));
    let mut disk = Disk { file };
    build_image(&mut disk, &files);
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

    fn parse_superblock(image: &[u8]) -> Superblock {
        let b = &image[BSIZE as usize..2 * BSIZE as usize];
        Superblock {
            magic: get_u32(b, 0),
            size: get_u32(b, 4),
            nblocks: get_u32(b, 8),
            ninodes: get_u32(b, 12),
            nlog: get_u32(b, 16),
            logstart: get_u32(b, 20),
            inodestart: get_u32(b, 24),
            bmapstart: get_u32(b, 28),
        }
    }

    fn read_inode_from_image(image: &[u8], sb: &Superblock, inum: u32) -> Dinode {
        let bn = sb.inode_block(inum);
        let start = bn as usize * BSIZE as usize;
        let off = (inum as usize % IPB as usize) * DINODE_SIZE;
        dinode_from_bytes(&image[start + off..start + off + DINODE_SIZE])
    }

    fn read_inode_data(image: &[u8], din: &Dinode) -> Vec<u8> {
        let bs = BSIZE as usize;
        let mut out = Vec::new();
        let mut left = din.size as usize;
        let mut index = 0usize;
        while left > 0 {
            let blockno = if index < NDIRECT {
                din.addrs[index]
            } else {
                let indirect = din.addrs[NDIRECT];
                assert_ne!(indirect, 0);
                let start = indirect as usize * bs;
                let off = (index - NDIRECT) * 4;
                get_u32(&image[start..start + bs], off)
            };
            assert_ne!(blockno, 0);
            let start = blockno as usize * bs;
            let n = left.min(bs);
            out.extend_from_slice(&image[start..start + n]);
            left -= n;
            index += 1;
        }
        out
    }

    fn bitmap_used(image: &[u8], sb: &Superblock) -> u32 {
        let mut used = 0u32;
        for block in 0..sb.size {
            let bit = block % BPB;
            let bitmap_block = block / BPB + sb.bmapstart;
            let byte = image[bitmap_block as usize * BSIZE as usize + (bit / 8) as usize];
            if byte & (1 << (bit % 8)) != 0 {
                used += 1;
            }
        }
        used
    }

    #[test]
    fn image_round_trip_with_indirect_file() {
        let big_len = NDIRECT * BSIZE as usize + 1500;
        let big: Vec<u8> = (0..big_len).map(|i| (i * 37 % 251) as u8).collect();
        let small = b"hello xv6".to_vec();
        let files = vec![
            ImageFile {
                name: "small".to_string(),
                data: small.clone(),
            },
            ImageFile {
                name: "big".to_string(),
                data: big.clone(),
            },
        ];

        let mut disk = Disk {
            file: std::io::Cursor::new(Vec::new()),
        };
        build_image(&mut disk, &files);
        let image = disk.file.into_inner();
        let bb = BSIZE as usize;
        assert_eq!(image.len(), FSSIZE as usize * bb);

        let sb = parse_superblock(&image);
        assert!(sb.validate());

        let root = read_inode_from_image(&image, &sb, ROOTINO);
        assert!(root.is_valid_live());
        assert_eq!(root.kind, T_DIR);
        let root_data = read_inode_data(&image, &root);

        let mut small_inum = None;
        let mut big_inum = None;
        for chunk in root_data.chunks_exact(DIRENT_SIZE) {
            let inum = get_u16(chunk, 0) as u32;
            if inum == 0 {
                continue;
            }
            let name = &chunk[2..2 + DIRSIZ];
            let len = name.iter().position(|&b| b == 0).unwrap_or(DIRSIZ);
            match &name[..len] {
                b"small" => small_inum = Some(inum),
                b"big" => big_inum = Some(inum),
                b"." | b".." => {}
                _ => {}
            }
        }
        let small_inum = small_inum.expect("small entry");
        let big_inum = big_inum.expect("big entry");

        let small_dinode = read_inode_from_image(&image, &sb, small_inum);
        let big_dinode = read_inode_from_image(&image, &sb, big_inum);
        assert!(small_dinode.is_valid_live());
        assert!(big_dinode.is_valid_live());
        assert_eq!(small_dinode.kind, T_FILE);
        assert_eq!(big_dinode.kind, T_FILE);
        assert_eq!(small_dinode.size as usize, small.len());
        assert_eq!(big_dinode.size as usize, big.len());
        assert_ne!(big_dinode.addrs[NDIRECT], 0);
        assert_eq!(read_inode_data(&image, &small_dinode), small);
        assert_eq!(read_inode_data(&image, &big_dinode), big);

        let nbitmap = sb.size / BPB + 1;
        let ninodeblocks = sb.ninodes / IPB + 1;
        let nmeta = 2 + sb.nlog + ninodeblocks + nbitmap;
        let root_blocks = root.size.div_ceil(BSIZE);
        let small_blocks = small_dinode.size.div_ceil(BSIZE);
        let big_blocks = big_dinode.size.div_ceil(BSIZE);
        let indirect_blocks = u32::from(big_blocks > NDIRECT as u32);
        let expected_used = nmeta + root_blocks + small_blocks + big_blocks + indirect_blocks;
        assert_eq!(bitmap_used(&image, &sb), expected_used);
    }
}
