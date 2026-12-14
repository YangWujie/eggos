//! File descriptor table and file operations.

use core::cell::UnsafeCell;
use core::ffi::{c_char, c_int};
use core::ptr::{self, NonNull};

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

pub(crate) const FD_NONE: c_int = 0;
pub(crate) const FD_PIPE: c_int = 1;
pub(crate) const FD_INODE: c_int = 2;
pub(crate) const FD_DEVICE: c_int = 3;

pub(crate) type DevFn = unsafe fn(c_int, u64, c_int) -> KResult<c_int>;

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
pub struct File {
    pub(crate) kind: c_int,
    pub(crate) refs: c_int,
    pub(crate) readable: c_char,
    pub(crate) writable: c_char,
    pub(crate) pipe: *mut Pipe,
    pub(crate) ip: *mut Inode,
    pub(crate) off: u32,
    pub(crate) major: i16,
}

impl File {
    const fn new() -> Self {
        Self {
            kind: FD_NONE,
            refs: 0,
            readable: 0,
            writable: 0,
            pipe: ptr::null_mut(),
            ip: ptr::null_mut(),
            off: 0,
            major: 0,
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

#[no_mangle]
pub(crate) unsafe fn fileinit() {
    // FTABLE is statically initialized.
}

#[no_mangle]
pub(crate) unsafe fn filealloc() -> Option<NonNull<File>> {
    let _guard = FTABLE.lock.lock();
    let mut i = 0usize;

    while i < NFILE {
        let f = unsafe { FTABLE.slots.get_unchecked(i) }.get();
        if unsafe { (*f).refs } == 0 {
            unsafe { (*f).refs = 1 };
            return NonNull::new(f);
        }
        i += 1;
    }

    None
}

#[no_mangle]
pub(crate) unsafe fn filedup(f: *mut File) -> *mut File {
    let _guard = FTABLE.lock.lock();
    if unsafe { (*f).refs } < 1 {
        panic!("filedup");
    }
    unsafe { (*f).refs += 1 };
    f
}

#[no_mangle]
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
        (*f).kind = FD_NONE;
    }
    drop(guard);

    if ff.kind == FD_PIPE {
        unsafe { pipeclose(ff.pipe, ff.writable as c_int) };
    } else if ff.kind == FD_INODE || ff.kind == FD_DEVICE {
        let _txn = Txn::begin();
        unsafe { iput(ff.ip) };
    }
}

pub(crate) unsafe fn filestat(f: *mut File, addr: u64) -> KResult<()> {
    let p = unsafe { myproc() };

    if unsafe { (*f).kind } != FD_INODE && unsafe { (*f).kind } != FD_DEVICE {
        return Err(Errno::Inval);
    }

    let mut st = Stat::default();
    unsafe {
        let _ilock = LockedInode::lock_raw((*f).ip);
        stati((*f).ip, &mut st);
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
    if unsafe { (*f).readable } == 0 || n < 0 {
        return Err(Errno::BadFd);
    }

    match unsafe { (*f).kind } {
        FD_PIPE => unsafe { piperead((*f).pipe, addr, n) },
        FD_DEVICE => {
            let Some(dev) = get_dev(unsafe { (*f).major }) else {
                return Err(Errno::Inval);
            };
            match dev.read {
                Some(read) => unsafe { read(1, addr, n) },
                None => Err(Errno::Inval),
            }
        }
        FD_INODE => unsafe {
            let _ilock = LockedInode::lock_raw((*f).ip);
            let r = readi((*f).ip, 1, addr, (*f).off, n as u32)?;
            if r > 0 {
                (*f).off += r;
            }
            Ok(r as c_int)
        },
        _ => panic!("fileread"),
    }
}

pub(crate) unsafe fn filewrite(f: *mut File, addr: u64, n: c_int) -> KResult<c_int> {
    if unsafe { (*f).writable } == 0 || n < 0 {
        return Err(Errno::BadFd);
    }

    match unsafe { (*f).kind } {
        FD_PIPE => unsafe { pipewrite((*f).pipe, addr, n) },
        FD_DEVICE => {
            let Some(dev) = get_dev(unsafe { (*f).major }) else {
                return Err(Errno::Inval);
            };
            match dev.write {
                Some(write) => unsafe { write(1, addr, n) },
                None => Err(Errno::Inval),
            }
        }
        FD_INODE => {
            let max = ((MAXOPBLOCKS - 4) / 2) * BSIZE;
            let mut i = 0 as c_int;

            while i < n {
                let mut n1 = n - i;
                if n1 > max as c_int {
                    n1 = max as c_int;
                }

                let _txn = Txn::begin();
                let _ilock = unsafe { LockedInode::lock_raw((*f).ip) };
                let r = unsafe {
                    writei((*f).ip, 1, addr.wrapping_add(i as u64), (*f).off, n1 as u32)?
                };
                if r > 0 {
                    unsafe { (*f).off += r };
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
        _ => panic!("filewrite"),
    }
}
