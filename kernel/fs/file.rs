//! File descriptor table and file operations.

#![warn(clippy::undocumented_unsafe_blocks)]

use core::cell::UnsafeCell;
use core::ptr;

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

pub(crate) type DevFn = fn(&mut CurrentProc, UserAddr, usize) -> KResult<usize>;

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

/// The immutable-while-live contents of a file-table slot.
struct LiveFile {
    kind: FileKind,
    readable: bool,
    writable: bool,
}

/// Lifecycle and refcount metadata for a file-table slot.
///
/// This is kept separate from the slot payload so that refcount updates never
/// create a mutable reference to a live payload.
#[derive(Clone, Copy)]
enum SlotMeta {
    Empty,
    Reserved,
    Live(u32),
}

struct File {
    payload: UnsafeCell<Option<LiveFile>>,
    off: UnsafeCell<u32>,
}

impl File {
    const fn new() -> Self {
        Self {
            payload: UnsafeCell::new(None),
            off: UnsafeCell::new(0),
        }
    }
}

/// An owned reference to a live file-table slot.
pub(crate) struct FileRef {
    idx: usize,
}

/// An owned reservation for a file-table slot.
///
/// Dropping the reservation returns the slot to the table; committing it
/// turns the slot into a live [`FileRef`].
#[must_use = "dropping a FileReservation returns the reserved slot"]
pub(crate) struct FileReservation {
    idx: usize,
}

struct FileTable {
    meta: SpinLock<[SlotMeta; NFILE]>,
    // Both fields of `File` are `UnsafeCell`s, so slots themselves need no
    // outer `UnsafeCell`: `meta` serializes lifecycle transitions and
    // refcounts, the payload is mutated only while Reserved (commit) or
    // during final extraction under the same meta lock and is read-only
    // while Live, and `off` is accessed only under the inode lock (or while
    // Reserved).
    slots: [File; NFILE],
}

// SAFETY: `meta` serializes slot lifecycle transitions and refcount updates.
// The payload is mutated only while Reserved (commit) or during final
// extraction under the same meta lock, and is strictly read-only while Live;
// `off` is accessed only under the inode lock (or while Reserved).
unsafe impl Sync for FileTable {}

static FTABLE: FileTable = FileTable {
    meta: SpinLock::new_with(b"ftable\0", [SlotMeta::Empty; NFILE]),
    slots: [const { File::new() }; NFILE],
};

/// Reserve a free file-table slot.
///
/// The returned [`FileReservation`] owns the slot until it is committed into
/// a [`FileRef`] or dropped.
pub(crate) fn reserve_file_slot() -> Option<FileReservation> {
    let mut meta = FTABLE.meta.lock();
    for (idx, slot) in meta.iter_mut().enumerate() {
        if matches!(slot, SlotMeta::Empty) {
            *slot = SlotMeta::Reserved;
            return Some(FileReservation { idx });
        }
    }

    None
}

impl FileReservation {
    /// Commit this reservation with its file resource and access flags.
    pub(crate) fn commit(self, kind: FileKind, readable: bool, writable: bool) -> FileRef {
        let idx = self.idx;
        {
            let mut meta = FTABLE.meta.lock();
            if !matches!(meta[idx], SlotMeta::Reserved) {
                panic!("FileReservation::commit: slot not reserved");
            }
            let slot = &FTABLE.slots[idx];
            // SAFETY: the slot is Reserved and its payload is None, so no
            // live reference exists; the meta lock excludes other transitions.
            unsafe {
                ptr::write(
                    slot.payload.get(),
                    Some(LiveFile {
                        kind,
                        readable,
                        writable,
                    }),
                )
            };
            // SAFETY: as above; resetting the offset while Reserved.
            unsafe { *slot.off.get() = 0 };
            meta[idx] = SlotMeta::Live(1);
        }
        core::mem::forget(self);
        FileRef { idx }
    }
}

impl Drop for FileReservation {
    fn drop(&mut self) {
        let mut meta = FTABLE.meta.lock();
        if !matches!(meta[self.idx], SlotMeta::Reserved) {
            panic!("FileReservation::drop: slot not reserved");
        }
        meta[self.idx] = SlotMeta::Empty;
    }
}

impl FileRef {
    /// Give this file one extra reference to the same open-file slot.
    pub(crate) fn dup(&self) -> Self {
        let mut meta = FTABLE.meta.lock();
        match &mut meta[self.idx] {
            SlotMeta::Live(refs) if *refs >= 1 => {
                *refs = refs.checked_add(1).expect("filedup overflow");
            }
            _ => panic!("filedup"),
        }
        Self { idx: self.idx }
    }

    fn slot(&self) -> &'static File {
        &FTABLE.slots[self.idx]
    }

    fn live(&self) -> &LiveFile {
        let slot = self.slot();
        // SAFETY: `FileRef` keeps the slot Live and its payload is Some and
        // read-only for the lifetime of this borrow.
        let payload = unsafe { &*slot.payload.get() };
        match payload {
            Some(live) => live,
            None => panic!("FileRef: slot not live"),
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
        let slot = self.slot();
        // SAFETY: `FileRef` keeps the slot live; callers read the offset only
        // while holding the inode lock that serializes it.
        unsafe { *slot.off.get() }
    }

    fn set_offset(&self, off: u32) {
        let slot = self.slot();
        // SAFETY: `FileRef` keeps the slot live; callers update the offset
        // only while holding the inode lock that serializes it. Writing
        // through the UnsafeCell pointer creates no mutable reference to the
        // payload.
        unsafe { *slot.off.get() = off };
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
        n: usize,
    ) -> KResult<usize> {
        if !self.readable() {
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
                let n = u32::try_from(n).map_err(|_| Errno::Inval)?;
                let mut ilock = ip.lock();
                let off = self.offset();
                let r = ilock.read_user(current, addr, off, n)?;
                if r > 0 {
                    self.set_offset(off + r);
                }
                Ok(r as usize)
            }
        }
    }

    pub(crate) fn write(
        &self,
        current: &mut CurrentProc,
        addr: UserAddr,
        n: usize,
    ) -> KResult<usize> {
        if !self.writable() {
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
                let mut i = 0usize;

                while i < n {
                    let chunk = core::cmp::min(n - i, max);
                    let chunk_u32 = u32::try_from(chunk).map_err(|_| Errno::Inval)?;

                    let _txn = Txn::begin();
                    let mut ilock = ip.lock();
                    let off = self.offset();
                    let r =
                        ilock.write_user(current, addr.wrapping_add(i as u64), off, chunk_u32)?;
                    if r > 0 {
                        self.set_offset(off + r);
                    }

                    if r != chunk_u32 {
                        break;
                    }
                    i += r as usize;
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
        let slot = self.slot();
        let live = {
            let mut meta = FTABLE.meta.lock();
            match meta[self.idx] {
                SlotMeta::Live(1) => {
                    // Extract the payload while still holding the meta lock
                    // so the slot cannot be reused until extraction is done.
                    meta[self.idx] = SlotMeta::Empty;
                    // SAFETY: refs == 1 and the meta lock is held, so no
                    // other FileRef can observe or use the payload; the
                    // payload is Some while Live.
                    let payload = unsafe { ptr::replace(slot.payload.get(), None) };
                    // SAFETY: as above; resetting the offset while the slot
                    // is being returned to the table.
                    unsafe { *slot.off.get() = 0 };
                    match payload {
                        Some(live) => live,
                        None => panic!("fileclose"),
                    }
                }
                SlotMeta::Live(refs @ 2..) => {
                    meta[self.idx] = SlotMeta::Live(refs - 1);
                    return;
                }
                SlotMeta::Live(0) | SlotMeta::Empty | SlotMeta::Reserved => panic!("fileclose"),
            }
        };

        if matches!(&live.kind, FileKind::Inode(_) | FileKind::Device { .. }) {
            let _txn = Txn::begin();
            drop(live.kind);
        } else {
            drop(live.kind);
        }
    }
}
