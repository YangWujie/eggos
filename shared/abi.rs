//! Shared user/kernel ABI definitions: syscall numbers, flags, and `Stat`.

pub const SYS_FORK: usize = 1;
pub const SYS_EXIT: usize = 2;
pub const SYS_WAIT: usize = 3;
pub const SYS_PIPE: usize = 4;
pub const SYS_READ: usize = 5;
pub const SYS_KILL: usize = 6;
pub const SYS_EXEC: usize = 7;
pub const SYS_FSTAT: usize = 8;
pub const SYS_CHDIR: usize = 9;
pub const SYS_DUP: usize = 10;
pub const SYS_GETPID: usize = 11;
pub const SYS_SBRK: usize = 12;
pub const SYS_PAUSE: usize = 13;
pub const SYS_UPTIME: usize = 14;
pub const SYS_OPEN: usize = 15;
pub const SYS_WRITE: usize = 16;
pub const SYS_MKNOD: usize = 17;
pub const SYS_UNLINK: usize = 18;
pub const SYS_LINK: usize = 19;
pub const SYS_MKDIR: usize = 20;
pub const SYS_CLOSE: usize = 21;
pub const SYS_SYNC: usize = 22;

pub const O_RDONLY: i32 = 0x000;
pub const O_WRONLY: i32 = 0x001;
pub const O_RDWR: i32 = 0x002;
pub const O_CREATE: i32 = 0x200;
pub const O_TRUNC: i32 = 0x400;

pub const SBRK_EAGER: i32 = 1;
pub const SBRK_LAZY: i32 = 2;

pub const CONSOLE: i32 = 1;

/// System-call error codes.
///
/// System calls return a non-negative value on success and `-errno`
/// (sign-extended into the return register) on failure. The numeric values
/// follow the conventional Linux errno assignments.
#[repr(i32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Errno {
    Fault = 14,
    BadFd = 9,
    NoMem = 12,
    Inval = 22,
    NoSys = 38,
}

impl Errno {
    /// Positive errno value.
    pub const fn code(self) -> i32 {
        self as i32
    }

    /// Negative value returned through the syscall ABI.
    pub const fn neg_code(self) -> i32 {
        -(self as i32)
    }
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct Stat {
    pub dev: i32,
    pub ino: u32,
    pub kind: i16,
    pub nlink: i16,
    pub size: u64,
}

pub const STAT_SIZE: usize = 24;
const _: () = assert!(core::mem::size_of::<Stat>() == STAT_SIZE);

impl Stat {
    /// Encode the ABI layout with explicit zero padding.
    pub fn to_bytes(self) -> [u8; STAT_SIZE] {
        let mut bytes = [0u8; STAT_SIZE];
        bytes[0..4].copy_from_slice(&self.dev.to_ne_bytes());
        bytes[4..8].copy_from_slice(&self.ino.to_ne_bytes());
        bytes[8..10].copy_from_slice(&self.kind.to_ne_bytes());
        bytes[10..12].copy_from_slice(&self.nlink.to_ne_bytes());
        bytes[16..24].copy_from_slice(&self.size.to_ne_bytes());
        bytes
    }
}
