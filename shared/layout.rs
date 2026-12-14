// On-disk xv6 filesystem layout.
//
// This file is included by both the kernel VFS and the host `mkfs` tool, so
// the on-disk structures and constants have a single definition.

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
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct Dinode {
    pub type_: i16,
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
