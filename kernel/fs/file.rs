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
use crate::proc::process::CurrentProc;
use crate::sync::spinlock::SpinLock;

const MAXOPBLOCKS: usize = MAXOPBLOCKS_U32 as usize;
const BSIZE: usize = BSIZE_U32 as usize;

pub(crate) type DevFn = fn(&mut CurrentProc, UserAddr, c_int) -> KResult<c_int>;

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
    Pipe(PipeEnd),
    Inode(InodeRef),
    Device { ip: InodeRef, major: i16 },
}

/// The contents of a live file-table slot.
struct LiveFile {
    kind: FileKind,
    refs: c_int,
    readable: bool,
    writable: bool,
    off: u32,
}

enum FileSlotState {
    Empty,
    Reserved,
    Live(LiveFile),
}

struct File {
    state: FileSlotState,
}

impl File {
    const fn new() -> Self {
        Self {
            state: FileSlotState::Empty,
        }
    }
}

/// An owned reference to a live file-table slot.
pub(crate) struct FileRef {
    f: NonNull<File>,
}

/// An owned reservation for a file-table slot.
///
/// Dropping the reservation returns the slot to the table; committing it
/// turns the slot into a live [`FileRef`].
#[must_use = "dropping a FileReservation returns the reserved slot"]
pub(crate) struct FileReservation {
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

/// Reserve a free file-table slot.
///
/// The returned [`FileReservation`] owns the slot until it is committed into
/// a [`FileRef`] or dropped.
pub(crate) fn reserve_file_slot() -> Option<FileReservation> {
    let _guard = FTABLE.lock.lock();
    for slot in &FTABLE.slots {
        let f = slot.get();
        // SAFETY: FTABLE lock serializes slot allocation/refcount changes and
        // the static slot pointer is valid for the kernel lifetime.
        let state = unsafe { &(*f).state };
        if matches!(state, FileSlotState::Empty) {
            // SAFETY: Empty proves no reservation or FileRef owns this slot
            // while the FTABLE lock is held.
            unsafe { (*f).state = FileSlotState::Reserved };
            return NonNull::new(f).map(|f| FileReservation { f });
        }
    }

    None
}

impl FileReservation {
    /// Commit this reservation with its file resource and access flags.
    pub(crate) fn commit(self, kind: FileKind, readable: bool, writable: bool) -> FileRef {
        let f = self.f.as_ptr();
        {
            let _guard = FTABLE.lock.lock();
            // SAFETY: the FTABLE lock serializes slot state transitions and
            // this reservation owns the slot.
            let state = unsafe { &mut (*f).state };
            if !matches!(state, FileSlotState::Reserved) {
                panic!("FileReservation::commit: slot not reserved");
            }
            // SAFETY: as above, replacing Reserved with the live contents
            // while the FTABLE lock is held.
            unsafe {
                (*f).state = FileSlotState::Live(LiveFile {
                    kind,
                    refs: 1,
                    readable,
                    writable,
                    off: 0,
                });
            }
        }
        core::mem::forget(self);
        FileRef {
            f: NonNull::new(f).expect("reserved file slot"),
        }
    }
}

impl Drop for FileReservation {
    fn drop(&mut self) {
        let f = self.f.as_ptr();
        let _guard = FTABLE.lock.lock();
        // SAFETY: this reservation owns the slot and the FTABLE lock
        // serializes the transition back to Empty.
        let state = unsafe { &mut (*f).state };
        if !matches!(state, FileSlotState::Reserved) {
            panic!("FileReservation::drop: slot not reserved");
        }
        // SAFETY: as above.
        unsafe { (*f).state = FileSlotState::Empty };
    }
}

impl FileRef {
    /// Give this file one extra reference to the same open-file slot.
    pub(crate) fn dup(&self) -> Self {
        let _guard = FTABLE.lock.lock();
        let f = self.f.as_ptr();
        // SAFETY: the existing `FileRef` keeps the static slot live and the
        // FTABLE lock serializes refcount updates.
        let state = unsafe { &mut (*f).state };
        match state {
            FileSlotState::Live(live) if live.refs >= 1 => live.refs += 1,
            _ => panic!("filedup"),
        }
        Self { f: self.f }
    }

    fn live(&self) -> &LiveFile {
        let f = self.f.as_ptr();
        // SAFETY: `FileRef` keeps the static slot live for this borrow.
        let state = unsafe { &(*f).state };
        match state {
            FileSlotState::Live(live) => live,
            FileSlotState::Empty | FileSlotState::Reserved => panic!("FileRef: slot not live"),
        }
    }

    fn kind(&self) -> &FileKind {
        &self.live().kind
    }

    fn readable(&self) -> bool {
        self.live().readable
    }

    fn writable(&self) -> bool {
        self.live().writable
    }

    fn offset(&self) -> u32 {
        self.live().off
    }

    fn set_offset(&self, off: u32) {
        let f = self.f.as_ptr();
        // SAFETY: `FileRef` keeps the static slot live; callers update the
        // offset only while holding the inode lock that serializes it.
        let state = unsafe { &mut (*f).state };
        match state {
            FileSlotState::Live(live) => live.off = off,
            FileSlotState::Empty | FileSlotState::Reserved => panic!("FileRef: slot not live"),
        }
    }

    pub(crate) fn stat(&self, current: &mut CurrentProc, addr: UserAddr) -> KResult<()> {
        let mut st = Stat::default();

        match self.kind() {
            FileKind::Inode(ip) | FileKind::Device { ip, .. } => {
                let ilock = ip.lock();
                ilock.stat(&mut st);
            }
            FileKind::Pipe(_) => return Err(Errno::Inval),
        }

        if current.copyout(addr, &st.to_bytes()).is_err() {
            return Err(Errno::Fault);
        }

        Ok(())
    }

    pub(crate) fn read(
        &self,
        current: &mut CurrentProc,
        addr: UserAddr,
        n: c_int,
    ) -> KResult<c_int> {
        if !self.readable() || n < 0 {
            return Err(Errno::BadFd);
        }

        match self.kind() {
            FileKind::Pipe(end) => end.read(current, addr, n),
            FileKind::Device { major, .. } => {
                let Some(dev) = get_dev(*major) else {
                    return Err(Errno::Inval);
                };
                match dev.read {
                    Some(read) => read(current, addr, n),
                    None => Err(Errno::Inval),
                }
            }
            FileKind::Inode(ip) => {
                let mut ilock = ip.lock();
                let off = self.offset();
                let r = ilock.read_user(current, addr, off, n as u32)?;
                if r > 0 {
                    self.set_offset(off + r);
                }
                Ok(r as c_int)
            }
        }
    }

    pub(crate) fn write(
        &self,
        current: &mut CurrentProc,
        addr: UserAddr,
        n: c_int,
    ) -> KResult<c_int> {
        if !self.writable() || n < 0 {
            return Err(Errno::BadFd);
        }

        match self.kind() {
            FileKind::Pipe(end) => end.write(current, addr, n),
            FileKind::Device { major, .. } => {
                let Some(dev) = get_dev(*major) else {
                    return Err(Errno::Inval);
                };
                match dev.write {
                    Some(write) => write(current, addr, n),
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
                    let off = self.offset();
                    let r =
                        ilock.write_user(current, addr.wrapping_add(i as u64), off, n1 as u32)?;
                    if r > 0 {
                        self.set_offset(off + r);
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
        }
    }
}

impl Drop for FileRef {
    fn drop(&mut self) {
        let f = self.f.as_ptr();
        let guard = FTABLE.lock.lock();

        // SAFETY: `FileRef` owns one reference to this static slot; the
        // FTABLE lock serializes refcount updates and slot transitions.
        let state_ptr = unsafe { ptr::addr_of_mut!((*f).state) };
        // SAFETY: as above, the slot is live while this reference is dropped.
        let refs = match unsafe { &*state_ptr } {
            FileSlotState::Live(live) => live.refs,
            FileSlotState::Empty | FileSlotState::Reserved => panic!("fileclose"),
        };
        if refs < 1 {
            panic!("fileclose");
        }
        if refs > 1 {
            // SAFETY: as above, the live refcount is decremented under the
            // FTABLE lock.
            match unsafe { &mut *state_ptr } {
                FileSlotState::Live(live) => live.refs -= 1,
                FileSlotState::Empty | FileSlotState::Reserved => panic!("fileclose"),
            }
            return;
        }

        // SAFETY: refs == 1 means this is the last reference; replacing the
        // live state with Empty under the FTABLE lock is unobservable by any
        // other FileRef.
        let old = unsafe { ptr::replace(state_ptr, FileSlotState::Empty) };
        drop(guard);

        let FileSlotState::Live(live) = old else {
            panic!("fileclose");
        };
        if matches!(&live.kind, FileKind::Inode(_) | FileKind::Device { .. }) {
            let _txn = Txn::begin();
            drop(live.kind);
        } else {
            drop(live.kind);
        }
    }
}
