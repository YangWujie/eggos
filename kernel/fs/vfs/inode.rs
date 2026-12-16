//! In-memory inode table, references, locks, and directory inode operations.

use core::ffi::c_int;

use crate::abi::Stat;
use crate::error::{Errno, KResult};
use crate::fs::bio::bread;
use crate::fs::log::{log_write, Txn};
use crate::fs_layout::{
    compare_names, dinode_offset, fill_name, Dinode, Dirent, BSIZE, MAXFILE, NDIRECT, T_DIR,
};
use crate::kprintln;
use crate::mm::vm::UserAddr;
use crate::param::NINODE;
use crate::proc::process::CurrentProc;
use crate::string::{bytes_mut_of, bytes_of};
use crate::sync::sleeplock::{SleepGuard, Sleeplock};
use crate::sync::spinlock::SpinLock;

use super::blocks::{bmap_locked, iblock, itrunc_locked, sb};

#[derive(Clone, Copy)]
struct InodeMeta {
    dev: u32,
    inum: u32,
    refs: c_int,
}

pub(super) struct InodeData {
    pub(super) valid: bool,
    pub(super) dev: u32,
    pub(super) inum: u32,
    pub(super) kind: i16,
    pub(super) major: i16,
    pub(super) minor: i16,
    pub(super) nlink: i16,
    pub(super) size: u32,
    pub(super) addrs: [u32; NDIRECT + 1],
}

pub struct Inode {
    cache: Sleeplock<InodeData>,
}

impl Inode {
    const fn new() -> Self {
        Self {
            cache: Sleeplock::new_with(
                b"inode\0",
                InodeData {
                    valid: false,
                    dev: 0,
                    inum: 0,
                    kind: 0,
                    major: 0,
                    minor: 0,
                    nlink: 0,
                    size: 0,
                    addrs: [0; NDIRECT + 1],
                },
            ),
        }
    }
}

/// Index of an inode slot in the global inode table.
#[derive(Clone, Copy, PartialEq, Eq)]
struct InodeId(usize);

impl InodeId {
    #[inline]
    fn slot(self) -> &'static Inode {
        &ITABLE.inodes[self.0]
    }
}

struct Itable {
    lock: SpinLock<[InodeMeta; NINODE]>,
    inodes: [Inode; NINODE],
}

const _: () = assert!(core::mem::size_of::<Dinode>() == 64);
const _: () = assert!(core::mem::size_of::<Dirent>() == 16);

static ITABLE: Itable = Itable {
    lock: SpinLock::new_with(
        b"itable\0",
        [InodeMeta {
            dev: 0,
            inum: 0,
            refs: 0,
        }; NINODE],
    ),
    inodes: [const { Inode::new() }; NINODE],
};

pub(super) fn iget(dev: u32, inum: u32) -> Option<InodeRef> {
    let mut meta = ITABLE.lock.lock();
    let mut empty = None;

    for (index, entry) in meta.iter_mut().enumerate() {
        if entry.refs > 0 && entry.dev == dev && entry.inum == inum {
            entry.refs += 1;
            return Some(InodeRef {
                id: InodeId(index),
                dev,
                inum,
            });
        }
        if empty.is_none() && entry.refs == 0 {
            empty = Some(index);
        }
    }

    let Some(index) = empty else {
        panic!("iget: no inodes");
    };

    // Final-release `iput` invalidates the cache, so the reused slot starts
    // with `valid == false` and is reloaded under the sleeplock on first use.
    meta[index] = InodeMeta { dev, inum, refs: 1 };
    Some(InodeRef {
        id: InodeId(index),
        dev,
        inum,
    })
}

pub(crate) fn ialloc(dev: u32, kind: i16) -> Option<InodeRef> {
    let sbp = sb();
    let mut inum = 1u32;

    while inum < sbp.ninodes {
        let mut bp = bread(dev, iblock(inum));
        let offset = dinode_offset(inum);
        let dinode = bp.read_at::<Dinode>(offset);

        if dinode.kind == 0 {
            let fresh = Dinode {
                kind,
                ..Dinode::default()
            };
            bp.write_at(offset, fresh);
            log_write(&mut bp);
            drop(bp);
            return iget(dev, inum);
        }

        inum += 1;
    }

    kprintln!("ialloc: no inodes");
    None
}

pub(super) fn update_inode(cache: &InodeData) {
    let dinode = Dinode {
        kind: cache.kind,
        major: cache.major,
        minor: cache.minor,
        nlink: cache.nlink,
        size: cache.size,
        addrs: cache.addrs,
    };

    let mut bp = bread(cache.dev, iblock(cache.inum));
    bp.write_at(dinode_offset(cache.inum), dinode);
    log_write(&mut bp);
}

fn idup(id: InodeId) -> InodeId {
    let mut meta = ITABLE.lock.lock();
    let entry = &mut meta[id.0];
    if entry.refs < 1 {
        panic!("idup");
    }
    entry.refs += 1;
    id
}

fn lock_inode(id: InodeId, dev: u32, inum: u32) -> SleepGuard<'static, InodeData> {
    let mut guard = id.slot().cache.lock();

    if !guard.valid || guard.dev != dev || guard.inum != inum {
        let bp = bread(dev, iblock(inum));
        let dinode = bp.read_at::<Dinode>(dinode_offset(inum));
        if !dinode.is_valid_live() {
            panic!("ilock: invalid inode {}", inum);
        }

        guard.dev = dev;
        guard.inum = inum;
        guard.kind = dinode.kind;
        guard.major = dinode.major;
        guard.minor = dinode.minor;
        guard.nlink = dinode.nlink;
        guard.size = dinode.size;
        guard.addrs = dinode.addrs;
        guard.valid = true;
    }

    guard
}

/// An owned reference to an in-memory inode.
///
/// Calls `iput` automatically on drop (callers must ensure a `Txn` is active
/// when the last reference may drop).
#[must_use = "dropping an InodeRef releases its reference via iput"]
pub(crate) struct InodeRef {
    id: InodeId,
    dev: u32,
    inum: u32,
}

impl InodeRef {
    /// Increment this inode's reference count.
    pub(crate) fn dup(&self) -> Self {
        Self {
            id: idup(self.id),
            dev: self.dev,
            inum: self.inum,
        }
    }

    /// Lock this inode for the lifetime of the returned guard.
    pub(crate) fn lock(&self) -> LockedInode<'_> {
        LockedInode {
            lock: lock_inode(self.id, self.dev, self.inum),
            _borrow: core::marker::PhantomData,
        }
    }

    /// Lock this inode while transferring ownership of the reference to the
    /// returned guard.
    pub(crate) fn lock_owned(self) -> LockedInodeRef {
        let guard = lock_inode(self.id, self.dev, self.inum);
        LockedInodeRef {
            lock: LockedInode {
                lock: guard,
                _borrow: core::marker::PhantomData,
            },
            ip: self,
        }
    }
}

impl Drop for InodeRef {
    fn drop(&mut self) {
        iput(self.id);
    }
}

/// A locked inode guard; calls `iunlock` on drop.
#[must_use = "the inode is unlocked when the guard is dropped"]
pub(crate) struct LockedInode<'a> {
    lock: SleepGuard<'static, InodeData>,
    _borrow: core::marker::PhantomData<&'a Inode>,
}

impl<'a> LockedInode<'a> {
    #[inline]
    pub(crate) fn dev(&self) -> u32 {
        self.lock.dev
    }

    #[inline]
    pub(crate) fn inum(&self) -> u32 {
        self.lock.inum
    }

    #[inline]
    pub(crate) fn kind(&self) -> i16 {
        self.lock.kind
    }

    #[inline]
    pub(crate) fn major(&self) -> i16 {
        self.lock.major
    }

    #[inline]
    pub(crate) fn nlink(&self) -> i16 {
        self.lock.nlink
    }

    #[inline]
    pub(crate) fn size(&self) -> u32 {
        self.lock.size
    }

    #[inline]
    pub(crate) fn set_nlink(&mut self, nlink: i16) {
        self.lock.nlink = nlink;
    }

    #[inline]
    pub(crate) fn set_device(&mut self, major: i16, minor: i16) {
        self.lock.major = major;
        self.lock.minor = minor;
    }

    pub(crate) fn update(&self) {
        update_inode(&self.lock);
    }

    pub(crate) fn truncate(&mut self) {
        itrunc_locked(&mut self.lock);
    }

    pub(crate) fn stat(&self, st: &mut Stat) {
        st.dev = self.dev() as c_int;
        st.ino = self.inum();
        st.kind = self.kind();
        st.nlink = self.nlink();
        st.size = self.size() as u64;
    }

    fn read_impl<F>(&mut self, mut off: u32, mut n: u32, mut copy_out: F) -> KResult<u32>
    where
        F: FnMut(usize, &[u8]) -> KResult<()>,
    {
        let size = self.size();
        let end = match off.checked_add(n) {
            Some(end) => end,
            None => return Ok(0),
        };
        if off > size {
            return Ok(0);
        }
        if end > size {
            n = size - off;
        }

        let mut tot = 0u32;
        while tot < n {
            let Some(addr) = bmap_locked(&mut self.lock, off / BSIZE) else {
                break;
            };
            let bp = bread(self.dev(), addr);
            let m = core::cmp::min(n - tot, BSIZE - off % BSIZE);
            let start = (off % BSIZE) as usize;
            let end = start + m as usize;
            let Some(src) = bp.data().get(start..end) else {
                break;
            };

            if copy_out(tot as usize, src).is_err() {
                return Err(Errno::Fault);
            }

            tot += m;
            off += m;
        }

        Ok(tot)
    }

    fn write_impl<F>(&mut self, mut off: u32, n: u32, mut copy_in: F) -> KResult<u32>
    where
        F: FnMut(usize, &mut [u8]) -> KResult<()>,
    {
        let size = self.size();
        let end = match off.checked_add(n) {
            Some(end) => end,
            None => return Err(Errno::Inval),
        };
        if off > size || end > MAXFILE * BSIZE {
            return Err(Errno::Inval);
        }

        let mut tot = 0u32;
        while tot < n {
            let Some(addr) = bmap_locked(&mut self.lock, off / BSIZE) else {
                break;
            };
            let mut bp = bread(self.dev(), addr);
            let m = core::cmp::min(n - tot, BSIZE - off % BSIZE);
            let start = (off % BSIZE) as usize;
            let end = start + m as usize;
            let Some(dst) = bp.data_mut().get_mut(start..end) else {
                break;
            };

            if copy_in(tot as usize, dst).is_err() {
                log_write(&mut bp);
                break;
            }

            log_write(&mut bp);
            tot += m;
            off += m;
        }

        if off > self.size() {
            self.lock.size = off;
        }
        self.update();

        Ok(tot)
    }

    pub(crate) fn read_kernel(&mut self, dst: &mut [u8], off: u32) -> KResult<u32> {
        let n = u32::try_from(dst.len()).map_err(|_| Errno::Inval)?;
        self.read_impl(off, n, |copied, src| {
            let end = copied.checked_add(src.len()).ok_or(Errno::Fault)?;
            let Some(slot) = dst.get_mut(copied..end) else {
                return Err(Errno::Fault);
            };
            slot.copy_from_slice(src);
            Ok(())
        })
    }

    pub(crate) fn read_user(
        &mut self,
        current: &mut CurrentProc,
        dst: UserAddr,
        off: u32,
        n: u32,
    ) -> KResult<u32> {
        self.read_impl(off, n, |copied, src| {
            current.copyout(dst.wrapping_add(copied as u64), src)
        })
    }

    pub(crate) fn write_kernel(&mut self, src: &[u8], off: u32) -> KResult<u32> {
        let n = u32::try_from(src.len()).map_err(|_| Errno::Inval)?;
        self.write_impl(off, n, |copied, dst| {
            let end = copied.checked_add(dst.len()).ok_or(Errno::Fault)?;
            let Some(part) = src.get(copied..end) else {
                return Err(Errno::Fault);
            };
            dst.copy_from_slice(part);
            Ok(())
        })
    }

    pub(crate) fn write_user(
        &mut self,
        current: &mut CurrentProc,
        src: UserAddr,
        off: u32,
        n: u32,
    ) -> KResult<u32> {
        self.write_impl(off, n, |copied, dst| {
            current.copyin(src.wrapping_add(copied as u64), dst)
        })
    }

    pub(crate) fn read_dirent(&mut self, off: u32) -> KResult<Dirent> {
        let mut de = Dirent::default();
        let n = core::mem::size_of::<Dirent>();
        // SAFETY: `Dirent` is a fixed-size POD on-disk struct with no padding.
        if self.read_kernel(unsafe { bytes_mut_of(&mut de) }, off)? != n as u32 {
            return Err(Errno::Fault);
        }
        Ok(de)
    }

    pub(crate) fn write_dirent(&mut self, de: &Dirent, off: u32) -> KResult<()> {
        let n = core::mem::size_of::<Dirent>();
        // SAFETY: `Dirent` is fully initialized POD with no padding bytes.
        if self.write_kernel(unsafe { bytes_of(de) }, off)? != n as u32 {
            return Err(Errno::Fault);
        }
        Ok(())
    }

    pub(crate) fn lookup(&mut self, name: &[u8]) -> Option<(InodeRef, u32)> {
        if self.kind() != T_DIR {
            panic!("dirlookup not DIR");
        }

        let size = self.size();
        let mut off = 0u32;
        while off < size {
            let de = match self.read_dirent(off) {
                Ok(de) => de,
                Err(_) => panic!("dirlookup read"),
            };

            if de.inum != 0 && compare_names(name, &de.name).is_eq() {
                let inum = de.inum as u32;
                if inum >= sb().ninodes {
                    return None;
                }
                return iget(self.dev(), inum).map(|ip| (ip, off));
            }

            off += core::mem::size_of::<Dirent>() as u32;
        }

        None
    }

    pub(crate) fn link(&mut self, name: &[u8], inum: u32) -> KResult<()> {
        if self.lookup(name).is_some() {
            return Err(Errno::Fault);
        }

        let mut de = Dirent::default();
        let mut off = 0u32;
        let size = self.size();
        let n = core::mem::size_of::<Dirent>() as u32;
        while off < size {
            de = match self.read_dirent(off) {
                Ok(de) => de,
                Err(_) => panic!("dirlink read"),
            };
            if de.inum == 0 {
                break;
            }
            off += n;
        }

        fill_name(&mut de.name, name);
        de.inum = inum as u16;

        if self.write_dirent(&de, off).is_err() {
            return Err(Errno::Fault);
        }

        Ok(())
    }
}

/// An owned inode reference that remains locked until dropped.
///
/// The field order matters: `lock` is dropped first (unlocking the inode),
/// then `ip` releases the reference.
pub(crate) struct LockedInodeRef {
    lock: LockedInode<'static>,
    ip: InodeRef,
}

impl core::ops::Deref for LockedInodeRef {
    type Target = LockedInode<'static>;

    fn deref(&self) -> &Self::Target {
        &self.lock
    }
}

impl core::ops::DerefMut for LockedInodeRef {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.lock
    }
}

impl LockedInodeRef {
    /// Unlock the inode and return its owned reference without releasing it.
    pub(crate) fn into_inode_ref(self) -> InodeRef {
        let Self { lock, ip } = self;
        drop(lock);
        ip
    }
}

fn ifree(dev: u32, inum: u32) {
    let mut bp = bread(dev, iblock(inum));
    let offset = dinode_offset(inum);
    let mut dinode = bp.read_at::<Dinode>(offset);
    dinode.kind = 0;
    bp.write_at(offset, dinode);
    log_write(&mut bp);
}

fn iput(id: InodeId) {
    let mut meta = ITABLE.lock.lock();
    let entry = &mut meta[id.0];
    if entry.refs > 1 {
        entry.refs -= 1;
        return;
    }
    if entry.refs != 1 {
        panic!("iput");
    }
    let (dev, inum) = (entry.dev, entry.inum);

    // Non-sleeping acquisition: inspect the cache under a real guard without
    // ever sleeping while holding the ITABLE spinlock. When this is the last
    // reference, no other InodeRef can hold or wait on the inode sleeplock,
    // so dropping it below cannot call wakeup() while ITABLE.lock is held.
    let mut cache = id
        .slot()
        .cache
        .try_lock()
        .expect("iput: inode locked on last reference");
    let last = cache.valid && cache.dev == dev && cache.inum == inum && cache.nlink == 0;

    if !last {
        // Keep this transition atomic under ITABLE.lock so a concurrent iget
        // cannot attach while refs is still 1 and reload/leave valid == true
        // for this slot before it is released back to the table.
        cache.valid = false;
        drop(cache);
        entry.refs = 0;
        return;
    }

    drop(meta);

    itrunc_locked(&mut cache);
    cache.valid = false;
    drop(cache);

    let became_empty = {
        let mut meta = ITABLE.lock.lock();
        let entry = &mut meta[id.0];
        if entry.refs < 1 {
            panic!("iput");
        }
        entry.refs -= 1;
        entry.refs == 0
    };

    if became_empty {
        ifree(dev, inum);
    }
}

pub(super) fn ireclaim(dev: c_int) {
    let sbp = sb();
    let mut inum = 1u32;

    while inum < sbp.ninodes {
        let bp = bread(dev as u32, iblock(inum));
        let dinode = bp.read_at::<Dinode>(dinode_offset(inum));

        let ip = if dinode.kind != 0 && dinode.nlink == 0 {
            kprintln!("ireclaim: orphaned inode {}", inum);
            iget(dev as u32, inum)
        } else {
            None
        };

        drop(bp);

        if let Some(ip) = ip {
            let _txn = Txn::begin();
            let _ilock = ip.lock();
            drop(_ilock);
            drop(ip);
        }

        inum += 1;
    }
}
