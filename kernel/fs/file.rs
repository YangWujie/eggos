//! File descriptor table and file operations.

#![warn(clippy::undocumented_unsafe_blocks)]

use core::cell::UnsafeCell;
use core::ffi::c_int;
use core::ptr::{self, NonNull};

use crate::abi::Stat;
use crate::error::{Errno, KResult};
use crate::fs::log::Txn;
use crate::fs::pipe::PipeEnd;
use crate::fs::vfs::InodeRef;
use crate::fs_layout::{BSIZE as BSIZE_U32, MAXOPBLOCKS as MAXOPBLOCKS_U32};
use crate::mm::vm::UserAddr;
use crate::param::{NDEV, NFILE};
use crate::proc::process::myproc;
use crate::sync::spinlock::SpinLock;

const MAXOPBLOCKS: usize = MAXOPBLOCKS_U32 as usize;
const BSIZE: usize = BSIZE_U32 as usize;

pub(crate) type DevFn = unsafe fn(UserAddr, c_int) -> KResult<c_int>;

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
    // SAFETY: registration happens once during single-hart boot before
    // `STARTED` is published; the `major < NDEV` index is a boot constant.
    unsafe { *DEVSW.0[major].get() = dev };
}

#[inline]
fn get_dev(major: i16) -> Option<Devsw> {
    if major < 0 || major as usize >= NDEV {
        return None;
    }
    // SAFETY: device table entries are immutable after boot and this copy does
    // not hold a reference across calls.
    Some(unsafe { *DEVSW.0[major as usize].get() })
}

pub(crate) enum FileKind {
    None,
    Pipe(PipeEnd),
    Inode(InodeRef),
    Device { ip: InodeRef, major: i16 },
}

struct File {
    kind: FileKind,
    refs: c_int,
    readable: bool,
    writable: bool,
    off: u32,
}

impl File {
    const fn new() -> Self {
        Self {
            kind: FileKind::None,
            refs: 0,
            readable: false,
            writable: false,
            off: 0,
        }
    }
}

/// An owned reference to an open file-table slot.
pub(crate) struct FileRef {
    f: NonNull<File>,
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

pub(crate) unsafe fn filealloc() -> Option<FileRef> {
    let _guard = FTABLE.lock.lock();
    for slot in &FTABLE.slots {
        let f = slot.get();
        // SAFETY: FTABLE lock serializes slot allocation/refcount changes and
        // the static slot pointer is valid for the kernel lifetime.
        if unsafe { (*f).refs } == 0 {
            // SAFETY: refs == 0 proves no live FileRef owns this slot while the
            // FTABLE lock is held.
            unsafe {
                (*f).kind = FileKind::None;
                (*f).refs = 1;
                (*f).readable = false;
                (*f).writable = false;
                (*f).off = 0;
            }
            return NonNull::new(f).map(|f| FileRef { f });
        }
    }

    None
}

impl FileRef {
    /// Give this file one extra reference to the same open-file slot.
    pub(crate) fn dup(&self) -> Self {
        let _guard = FTABLE.lock.lock();
        let f = self.f.as_ptr();
        // SAFETY: the existing `FileRef` keeps the static slot alive and the
        // FTABLE lock serializes refcount updates.
        if unsafe { (*f).refs } < 1 {
            panic!("filedup");
        }
        // SAFETY: as above, refcount is updated under the FTABLE lock.
        unsafe { (*f).refs += 1 };
        Self { f: self.f }
    }

    /// Initialize a freshly allocated file slot with its resource.
    pub(crate) fn init(&mut self, kind: FileKind, readable: bool, writable: bool) {
        let f = self.f.as_ptr();
        let _guard = FTABLE.lock.lock();
        // SAFETY: this `&mut FileRef` uniquely owns the freshly allocated slot
        // while the FTABLE lock serializes refcount inspection.
        if unsafe { (*f).refs } != 1 || !matches!(unsafe { &(*f).kind }, FileKind::None) {
            panic!("FileRef::init");
        }
        // SAFETY: refs == 1 ensures no other reference observes this slot while
        // the FTABLE lock is held.
        unsafe {
            (*f).kind = kind;
            (*f).readable = readable;
            (*f).writable = writable;
            (*f).off = 0;
        }
    }

    pub(crate) unsafe fn stat(&self, addr: UserAddr) -> KResult<()> {
        // SAFETY: file syscall runs in current process context.
        let p = unsafe { myproc() };
        let f = self.f.as_ptr();
        let mut st = Stat::default();

        // SAFETY: `FileRef` keeps the slot alive; kind is stable while a
        // reference exists and is read here before dropping any lock.
        match unsafe { &(*f).kind } {
            FileKind::Inode(ip) | FileKind::Device { ip, .. } => {
                let ilock = ip.lock();
                ilock.stat(&mut st);
            }
            FileKind::None | FileKind::Pipe(_) => return Err(Errno::Inval),
        }

        if p.pagetable().copyout(p.sz(), addr, &st.to_bytes()).is_err() {
            return Err(Errno::Fault);
        }

        Ok(())
    }

    pub(crate) unsafe fn read(&self, addr: UserAddr, n: c_int) -> KResult<c_int> {
        let f = self.f.as_ptr();
        // SAFETY: `FileRef` keeps the slot alive; flags are immutable while the
        // reference exists.
        if !unsafe { (*f).readable } || n < 0 {
            return Err(Errno::BadFd);
        }

        // SAFETY: kind is stable while this `FileRef` exists; resource-specific
        // operations below rely on the slot's reference lifetime.
        match unsafe { &(*f).kind } {
            // SAFETY: the pipe end owns the same pipe page for the call.
            FileKind::Pipe(end) => unsafe { end.read(addr, n) },
            FileKind::Device { major, .. } => {
                let Some(dev) = get_dev(*major) else {
                    return Err(Errno::Inval);
                };
                match dev.read {
                    // SAFETY: registered device read callback expects user
                    // address and syscall context.
                    Some(read) => unsafe { read(addr, n) },
                    None => Err(Errno::Inval),
                }
            }
            // SAFETY: `FileRef` keeps the inode reference alive and the inode
            // lock serializes offset/data access.
            FileKind::Inode(ip) => unsafe {
                let mut ilock = ip.lock();
                let off = (*f).off;
                let r = ilock.read_user(addr, off, n as u32)?;
                if r > 0 {
                    (*f).off = off + r;
                }
                Ok(r as c_int)
            },
            FileKind::None => panic!("fileread"),
        }
    }

    pub(crate) unsafe fn write(&self, addr: UserAddr, n: c_int) -> KResult<c_int> {
        let f = self.f.as_ptr();
        // SAFETY: `FileRef` keeps the slot alive; flags are immutable while the
        // reference exists.
        if !unsafe { (*f).writable } || n < 0 {
            return Err(Errno::BadFd);
        }

        // SAFETY: kind is stable while this `FileRef` exists; resource-specific
        // operations below rely on the slot's reference lifetime.
        match unsafe { &(*f).kind } {
            // SAFETY: the pipe end owns the same pipe page for the call.
            FileKind::Pipe(end) => unsafe { end.write(addr, n) },
            FileKind::Device { major, .. } => {
                let Some(dev) = get_dev(*major) else {
                    return Err(Errno::Inval);
                };
                match dev.write {
                    // SAFETY: registered device write callback expects user
                    // address and syscall context.
                    Some(write) => unsafe { write(addr, n) },
                    None => Err(Errno::Inval),
                }
            }
            FileKind::Inode(ip) => {
                let max = ((MAXOPBLOCKS - 4) / 2) * BSIZE;
                let mut i = 0 as c_int;

                while i < n {
                    let mut n1 = n - i;
                    if n1 > max as c_int {
                        n1 = max as c_int;
                    }

                    let _txn = Txn::begin();
                    let mut ilock = ip.lock();
                    // SAFETY: `FileRef` keeps slot alive; inode lock serializes
                    // shared open-file offset updates for inode files.
                    let off = unsafe { (*f).off };
                    let r = ilock.write_user(addr.wrapping_add(i as u64), off, n1 as u32)?;
                    if r > 0 {
                        // SAFETY: as above, offset updated under the inode lock.
                        unsafe {
                            (*f).off = off + r;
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
}

impl Drop for FileRef {
    fn drop(&mut self) {
        let f = self.f.as_ptr();
        let guard = FTABLE.lock.lock();

        // SAFETY: `FileRef` owns one reference to this static slot; FTABLE lock
        // serializes refcount updates.
        let refs = unsafe { (*f).refs };
        if refs < 1 {
            panic!("fileclose");
        }
        // SAFETY: refs >= 1 and updated under the FTABLE lock.
        unsafe { (*f).refs = refs - 1 };
        if refs > 1 {
            drop(guard);
            return;
        }

        // SAFETY: refs == 1 means this is the last reference; FTABLE lock is
        // held while removing the resource from the slot.
        let kind = unsafe { ptr::replace(ptr::addr_of_mut!((*f).kind), FileKind::None) };
        // SAFETY: last reference is being cleared under the FTABLE lock.
        unsafe {
            (*f).readable = false;
            (*f).writable = false;
            (*f).off = 0;
        }
        drop(guard);

        if matches!(&kind, FileKind::Inode(_) | FileKind::Device { .. }) {
            let _txn = Txn::begin();
            drop(kind);
        } else {
            drop(kind);
        }
    }
}
