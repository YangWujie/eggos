//! File descriptor table and file operations.

use core::cell::UnsafeCell;
use core::ffi::c_int;
use core::ptr::NonNull;

use crate::abi::Stat;
use crate::error::{Errno, KResult};
use crate::fs::log::Txn;
use crate::fs::pipe::{pipeclose, piperead, pipewrite, Pipe};
use crate::fs::vfs::{iput, readi, stati, writei, Inode, LockedInode};
use crate::fs_layout::{BSIZE as BSIZE_U32, MAXOPBLOCKS as MAXOPBLOCKS_U32};
use crate::mm::vm::copyout;
use crate::param::{NDEV, NFILE};
use crate::proc::process::myproc;
use crate::sync::spinlock::SpinLock;

const MAXOPBLOCKS: usize = MAXOPBLOCKS_U32 as usize;
const BSIZE: usize = BSIZE_U32 as usize;

pub(crate) type DevFn = unsafe fn(bool, u64, c_int) -> KResult<c_int>;

#[derive(Clone, Copy)]
pub(crate) struct Devsw {
    pub(crate) read: Option<DevFn>,
    pub(crate) write: Option<DevFn>,
}

struct DevTable([UnsafeCell<Devsw>; NDEV]);

// SAFETY: device drivers are registered once during single-hart boot before
// `STARTED` is released, and entries are only read thereafter.
unsafe impl Sync for DevTable {}

static DEVSW: DevTable = DevTable(
    [const {
        UnsafeCell::new(Devsw {
            read: None,
            write: None,
        })
    }; NDEV],
);

/// Register a character device during single-hart boot initialization.
pub(crate) unsafe fn register_dev(major: usize, dev: Devsw) {
    unsafe { *DEVSW.0[major].get() = dev };
}

#[inline]
fn get_dev(major: i16) -> Option<Devsw> {
    if major < 0 || major as usize >= NDEV {
        return None;
    }
    Some(unsafe { *DEVSW.0[major as usize].get() })
}

#[derive(Clone, Copy)]
pub(crate) enum FileKind {
    None,
    Pipe(*mut Pipe),
    Inode { ip: *mut Inode, off: u32 },
    Device { ip: *mut Inode, major: i16 },
}

#[derive(Clone, Copy)]
pub struct File {
    pub(crate) kind: FileKind,
    pub(crate) refs: c_int,
    pub(crate) readable: bool,
    pub(crate) writable: bool,
}

impl File {
    const fn new() -> Self {
        Self {
            kind: FileKind::None,
            refs: 0,
            readable: false,
            writable: false,
        }
    }
}

struct FileTable {
    lock: SpinLock,
    slots: [UnsafeCell<File>; NFILE],
}

// SAFETY: `lock` serializes slot allocation and `refs` updates; individual
// `File` slots are accessed via raw pointers from `UnsafeCell::get` without
// creating `&mut` references that alias active slots.
unsafe impl Sync for FileTable {}

static FTABLE: FileTable = FileTable {
    lock: SpinLock::new(b"ftable\0"),
    slots: [const { UnsafeCell::new(File::new()) }; NFILE],
};

pub(crate) unsafe fn filealloc() -> Option<NonNull<File>> {
    let _guard = FTABLE.lock.lock();
    for slot in &FTABLE.slots {
        let f = slot.get();
        if unsafe { (*f).refs } == 0 {
            unsafe { (*f).refs = 1 };
            return NonNull::new(f);
        }
    }

    None
}

pub(crate) unsafe fn filedup(f: *mut File) -> *mut File {
    let _guard = FTABLE.lock.lock();
    if unsafe { (*f).refs } < 1 {
        panic!("filedup");
    }
    unsafe { (*f).refs += 1 };
    f
}

pub(crate) unsafe fn fileclose(f: *mut File) {
    let guard = FTABLE.lock.lock();

    if unsafe { (*f).refs } < 1 {
        panic!("fileclose");
    }

    unsafe { (*f).refs -= 1 };
    if unsafe { (*f).refs } > 0 {
        drop(guard);
        return;
    }

    let ff = unsafe { *f };
    unsafe {
        (*f).refs = 0;
        (*f).kind = FileKind::None;
    }
    drop(guard);

    match ff.kind {
        FileKind::Pipe(pi) => unsafe { pipeclose(pi, ff.writable) },
        FileKind::Inode { ip, .. } | FileKind::Device { ip, .. } => {
            let _txn = Txn::begin();
            unsafe { iput(ip) };
        }
        FileKind::None => {}
    }
}

pub(crate) unsafe fn filestat(f: *mut File, addr: u64) -> KResult<()> {
    let p = unsafe { myproc() };

    let ip = match unsafe { (*f).kind } {
        FileKind::Inode { ip, .. } | FileKind::Device { ip, .. } => ip,
        FileKind::None | FileKind::Pipe(_) => return Err(Errno::Inval),
    };

    let mut st = Stat::default();
    unsafe {
        let _ilock = LockedInode::lock_raw(ip);
        stati(ip, &mut st);
    }

    if unsafe {
        copyout(
            (*p).pagetable,
            (*p).sz,
            addr,
            &st as *const Stat as *const u8,
            core::mem::size_of::<Stat>() as u64,
        )
    }
    .is_err()
    {
        return Err(Errno::Fault);
    }

    Ok(())
}

pub(crate) unsafe fn fileread(f: *mut File, addr: u64, n: c_int) -> KResult<c_int> {
    if !unsafe { (*f).readable } || n < 0 {
        return Err(Errno::BadFd);
    }

    match unsafe { (*f).kind } {
        FileKind::Pipe(pi) => unsafe { piperead(pi, addr, n) },
        FileKind::Device { major, .. } => {
            let Some(dev) = get_dev(major) else {
                return Err(Errno::Inval);
            };
            match dev.read {
                Some(read) => unsafe { read(true, addr, n) },
                None => Err(Errno::Inval),
            }
        }
        FileKind::Inode { ip, .. } => unsafe {
            let _ilock = LockedInode::lock_raw(ip);
            let off = match (*f).kind {
                FileKind::Inode { off, .. } => off,
                _ => unreachable!(),
            };
            let r = readi(ip, true, addr, off, n as u32)?;
            if r > 0 {
                if let FileKind::Inode { ref mut off, .. } = (*f).kind {
                    *off += r;
                }
            }
            Ok(r as c_int)
        },
        FileKind::None => panic!("fileread"),
    }
}

pub(crate) unsafe fn filewrite(f: *mut File, addr: u64, n: c_int) -> KResult<c_int> {
    if !unsafe { (*f).writable } || n < 0 {
        return Err(Errno::BadFd);
    }

    match unsafe { (*f).kind } {
        FileKind::Pipe(pi) => unsafe { pipewrite(pi, addr, n) },
        FileKind::Device { major, .. } => {
            let Some(dev) = get_dev(major) else {
                return Err(Errno::Inval);
            };
            match dev.write {
                Some(write) => unsafe { write(true, addr, n) },
                None => Err(Errno::Inval),
            }
        }
        FileKind::Inode { ip, .. } => {
            let max = ((MAXOPBLOCKS - 4) / 2) * BSIZE;
            let mut i = 0 as c_int;

            while i < n {
                let mut n1 = n - i;
                if n1 > max as c_int {
                    n1 = max as c_int;
                }

                let _txn = Txn::begin();
                let _ilock = unsafe { LockedInode::lock_raw(ip) };
                let off = match unsafe { (*f).kind } {
                    FileKind::Inode { off, .. } => off,
                    _ => unreachable!(),
                };
                let r = unsafe { writei(ip, true, addr.wrapping_add(i as u64), off, n1 as u32)? };
                if r > 0 {
                    unsafe {
                        if let FileKind::Inode { ref mut off, .. } = (*f).kind {
                            *off += r;
                        }
                    }
                }

                if r != n1 as u32 {
                    break;
                }
                i += r as c_int;
            }

            if i == n {
                Ok(n)
            } else {
                Err(Errno::Fault)
            }
        }
        FileKind::None => panic!("filewrite"),
    }
}
