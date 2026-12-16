// On-disk xv6 filesystem layout.
//
// Used by the kernel VFS and log, the userspace runtime, and the host `mkfs`
// tool, so the on-disk structures and constants have a single definition.

use core::cmp::Ordering;
use core::ffi::c_int;

pub const BSIZE: u32 = 1024;
pub const FSSIZE: u32 = 2000;
pub const MAXOPBLOCKS: u32 = 10;
pub const LOGBLOCKS: u32 = MAXOPBLOCKS * 3;
pub const NINODES: u32 = 200;
pub const ROOTINO: u32 = 1;
pub const ROOTDEV: u32 = 1;
pub const FSMAGIC: u32 = 0x1020_3040;
pub const NDIRECT: usize = 12;
pub const NINDIRECT: usize = BSIZE as usize / 4;
pub const MAXFILE: u32 = (NDIRECT + NINDIRECT) as u32;
pub const DIRSIZ: usize = 14;

pub const T_DIR: i16 = 1;
pub const T_FILE: i16 = 2;
pub const T_DEVICE: i16 = 3;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Superblock {
    pub magic: u32,
    pub size: u32,
    pub nblocks: u32,
    pub ninodes: u32,
    pub nlog: u32,
    pub logstart: u32,
    pub inodestart: u32,
    pub bmapstart: u32,
}

impl Default for Superblock {
    fn default() -> Self {
        Self::new()
    }
}

impl Superblock {
    pub const fn new() -> Self {
        Self {
            magic: 0,
            size: 0,
            nblocks: 0,
            ninodes: 0,
            nlog: 0,
            logstart: 0,
            inodestart: 0,
            bmapstart: 0,
        }
    }

    /// Block containing inode `inum`'s `Dinode`.
    #[inline]
    pub const fn inode_block(&self, inum: u32) -> u32 {
        inum / IPB + self.inodestart
    }

    /// Block containing bitmap word for data block `block`.
    #[inline]
    pub const fn bitmap_block(&self, block: u32) -> u32 {
        block / BPB + self.bmapstart
    }

    /// Check the superblock magic, geometry, and region bounds.
    pub fn validate(&self) -> bool {
        if self.magic != FSMAGIC
            || self.size == 0
            || self.size > FSSIZE
            || self.ninodes == 0
            || self.ninodes > NINODES
            || self.nblocks > self.size
        {
            return false;
        }
        if self.logstart < 2 || self.nlog < LOGBLOCKS + 1 {
            return false;
        }
        let Some(inodestart_min) = self.logstart.checked_add(self.nlog) else {
            return false;
        };
        if self.inodestart < inodestart_min {
            return false;
        }
        let inode_blocks = self.ninodes.div_ceil(IPB);
        let Some(bmapstart_min) = self.inodestart.checked_add(inode_blocks) else {
            return false;
        };
        if self.bmapstart < bmapstart_min {
            return false;
        }
        let bitmap_blocks = self.size / BPB + 1;
        let Some(bmap_end) = self.bmapstart.checked_add(bitmap_blocks) else {
            return false;
        };
        bmap_end <= self.size
    }
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct Dinode {
    pub kind: i16,
    pub major: i16,
    pub minor: i16,
    pub nlink: i16,
    pub size: u32,
    pub addrs: [u32; NDIRECT + 1],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct Dirent {
    pub inum: u16,
    pub name: [u8; DIRSIZ],
}

pub const DINODE_SIZE: usize = core::mem::size_of::<Dinode>();
pub const DIRENT_SIZE: usize = core::mem::size_of::<Dirent>();
pub const IPB: u32 = (BSIZE as usize / DINODE_SIZE) as u32;
pub const BPB: u32 = BSIZE * 8;

/// Byte offset of inode `inum`'s `Dinode` within its inode block.
#[inline]
pub const fn dinode_offset(inum: u32) -> usize {
    (inum % IPB) as usize * DINODE_SIZE
}

impl Dinode {
    /// Check that a loaded inode has a valid type, link count, and size.
    pub fn is_valid_live(&self) -> bool {
        matches!(self.kind, T_DIR | T_FILE | T_DEVICE)
            && self.nlink >= 0
            && (self.size as u64) <= MAXFILE as u64 * BSIZE as u64
    }
}

/// Return one byte of a directory name, treating missing bytes as NUL.
#[inline]
pub fn name_byte(name: &[u8], index: usize) -> u8 {
    name.get(index).copied().unwrap_or(0)
}

/// Lexicographically compare two NUL-padded directory names.
pub fn compare_names(a: &[u8], b: &[u8]) -> Ordering {
    for i in 0..DIRSIZ {
        let x = name_byte(a, i);
        let y = name_byte(b, i);
        if x == 0 || x != y {
            return x.cmp(&y);
        }
    }
    Ordering::Equal
}

/// Compare two directory names for equality.
pub fn name_eq(a: &[u8], b: &[u8]) -> bool {
    compare_names(a, b).is_eq()
}

/// Store a NUL-padded directory name in a fixed-size field.
pub fn fill_name(dst: &mut [u8; DIRSIZ], src: &[u8]) {
    dst.fill(0);
    let len = core::cmp::min(src.len(), DIRSIZ);
    for (out, &byte) in dst[..len].iter_mut().zip(&src[..len]) {
        if byte == 0 {
            break;
        }
        *out = byte;
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Logheader {
    pub n: c_int,
    pub block: [c_int; LOGBLOCKS as usize],
}

impl Logheader {
    pub const fn empty() -> Self {
        Self {
            n: 0,
            block: [0; LOGBLOCKS as usize],
        }
    }

    /// Number of log entries if the on-disk count is within bounds.
    pub fn checked_len(&self) -> Option<usize> {
        if self.n < 0 || self.n > LOGBLOCKS as c_int {
            None
        } else {
            Some(self.n as usize)
        }
    }

    /// Validate the entry count and every referenced block number.
    pub fn validate(&self, max_blocks: u32) -> bool {
        let Some(count) = self.checked_len() else {
            return false;
        };
        self.block[..count]
            .iter()
            .all(|&block| block >= 0 && (block as u32) < max_blocks)
    }
}
