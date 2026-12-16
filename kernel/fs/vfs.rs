//! File system: blocks, inodes, directories, and path lookup.

#![warn(clippy::undocumented_unsafe_blocks)]

use core::cell::UnsafeCell;
use core::ffi::c_int;

use crate::abi::Stat;
use crate::error::{Errno, KResult};
use crate::fs::bio::bread;
use crate::fs::log::{initlog, log_write, Txn};
use crate::fs_layout::{
    compare_names, dinode_offset, fill_name, Dinode, Dirent, Superblock, BPB, BSIZE, DIRSIZ,
    MAXFILE, NDIRECT, NINDIRECT, ROOTDEV, ROOTINO, T_DIR,
};
use crate::kprintln;
use crate::mm::vm::UserAddr;
use crate::param::NINODE;
use crate::proc::process::CurrentProc;
use crate::string::{bytes_mut_of, bytes_of, c_str_len};
use crate::sync::sleeplock::Sleeplock;
use crate::sync::spinlock::SpinLock;

pub struct Inode {
    dev: u32,
    inum: u32,
    refs: c_int,
    lock: Sleeplock,
    valid: bool,
    kind: i16,
    major: i16,
    minor: i16,
    nlink: i16,
    size: u32,
    addrs: [u32; NDIRECT + 1],
}

impl Inode {
    const fn new() -> Self {
        Self {
            dev: 0,
            inum: 0,
            refs: 0,
            lock: Sleeplock::new(b"inode\0"),
            valid: false,
            kind: 0,
            major: 0,
            minor: 0,
            nlink: 0,
            size: 0,
            addrs: [0; NDIRECT + 1],
        }
    }
}

struct SbCell(UnsafeCell<Superblock>);

impl SbCell {
    /// Publish the superblock during single-hart boot initialization.
    ///
    /// # Safety
    ///
    /// Must run once before any other hart or process reads the superblock.
    unsafe fn init(&self, sb: Superblock) {
        // SAFETY: single-hart boot initialization publishes the superblock
        // before any other hart or process can read it.
        unsafe { *self.0.get() = sb };
    }
}

// SAFETY: `SB` is initialized once in `fsinit` before any process can perform
// filesystem operations, and is only read thereafter.
unsafe impl Sync for SbCell {}

/// Index of an inode slot in the global inode table.
#[derive(Clone, Copy, PartialEq, Eq)]
struct InodeId(usize);

impl InodeId {
    #[inline]
    fn ptr(self) -> *mut Inode {
        ITABLE.inodes[self.0].get()
    }
}

struct Itable {
    lock: SpinLock,
    inodes: [UnsafeCell<Inode>; NINODE],
}

// SAFETY: `lock` serializes slot allocation and `refs` updates; individual
// inodes are accessed via `UnsafeCell::get` without aliasing `&mut` arrays.
unsafe impl Sync for Itable {}

const _: () = assert!(core::mem::size_of::<Dinode>() == 64);
const _: () = assert!(core::mem::size_of::<Dirent>() == 16);

static SB: SbCell = SbCell(UnsafeCell::new(Superblock::new()));
static ITABLE: Itable = Itable {
    lock: SpinLock::new(b"itable\0"),
    inodes: [const { UnsafeCell::new(Inode::new()) }; NINODE],
};

#[inline]
fn sb() -> &'static Superblock {
    // SAFETY: `SB` is initialized once in `fsinit` before filesystem use and
    // remains immutable for the kernel lifetime.
    unsafe { &*SB.0.get() }
}

#[inline]
fn iblock(inum: u32) -> u32 {
    sb().inode_block(inum)
}

#[inline]
fn bblock(b: u32) -> u32 {
    sb().bitmap_block(b)
}

#[inline]
fn validate_data_block(block: u32, what: &'static str) {
    if block >= sb().size {
        panic!("{}: invalid block {}", what, block);
    }
}

fn readsb(dev: u32) -> Superblock {
    let bp = bread(dev, 1);
    bp.read_at::<Superblock>(0)
}

pub(crate) unsafe fn fsinit(dev: c_int) {
    let sbp = readsb(dev as u32);
    if !sbp.validate() {
        panic!("invalid file system");
    }
    // SAFETY: single-hart boot runs before any other hart or process reads SB.
    unsafe { SB.init(sbp) };

    initlog(dev, &sbp);
    ireclaim(dev);
}

fn bzero(dev: u32, bno: u32) {
    validate_data_block(bno, "bzero");
    let mut bp = bread(dev, bno);
    bp.zero();
    log_write(&mut bp);
}

fn balloc(dev: u32) -> Option<u32> {
    let sbp = sb();
    let mut b = 0u32;

    while b < sbp.size {
        let mut bp = bread(dev, bblock(b));
        let mut bi = 0u32;

        while bi < BPB && b + bi < sbp.size {
            let m = 1u8 << (bi % 8);
            let idx = (bi / 8) as usize;

            if bp.data()[idx] & m == 0 {
                bp.data_mut()[idx] |= m;
                log_write(&mut bp);
                drop(bp);
                bzero(dev, b + bi);
                return Some(b + bi);
            }
            bi += 1;
        }

        b += BPB;
    }

    kprintln!("balloc: out of blocks");
    None
}

fn bfree(dev: u32, b: u32) {
    validate_data_block(b, "bfree");
    let mut bp = bread(dev, bblock(b));
    let bi = b % BPB;
    let m = 1u8 << (bi % 8);
    let idx = (bi / 8) as usize;

    if bp.data()[idx] & m == 0 {
        panic!("freeing free block");
    }

    bp.data_mut()[idx] &= !m;
    log_write(&mut bp);
}

fn iget(dev: u32, inum: u32) -> Option<InodeRef> {
    let guard = ITABLE.lock.lock();
    let mut empty = None;

    for (index, slot) in ITABLE.inodes.iter().enumerate() {
        let ip = slot.get();
        // SAFETY: the static inode slot is valid; ITABLE lock serializes
        // refcount/identity inspection and updates.
        let (refs, ip_dev, ip_inum) = unsafe { ((*ip).refs, (*ip).dev, (*ip).inum) };
        if refs > 0 && ip_dev == dev && ip_inum == inum {
            // SAFETY: refs > 0 entry is owned while the ITABLE lock is held.
            unsafe { (*ip).refs += 1 };
            drop(guard);
            return Some(InodeRef { id: InodeId(index) });
        }
        if empty.is_none() && refs == 0 {
            empty = Some(InodeId(index));
        }
    }

    let Some(id) = empty else {
        panic!("iget: no inodes");
    };

    let ip = id.ptr();
    // SAFETY: refs == 0 slot is unowned while the ITABLE lock is held; its
    // static storage is valid for the kernel lifetime.
    unsafe {
        (*ip).dev = dev;
        (*ip).inum = inum;
        (*ip).refs = 1;
        (*ip).valid = false;
    }
    drop(guard);
    Some(InodeRef { id })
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

fn iupdate_raw(id: InodeId) {
    let ip = id.ptr();
    // SAFETY: inode fields are read from a live static slot while the caller
    // holds the inode sleeplock (or is the owning locked guard).
    let (dev, inum, dinode) = unsafe {
        (
            (*ip).dev,
            (*ip).inum,
            Dinode {
                kind: (*ip).kind,
                major: (*ip).major,
                minor: (*ip).minor,
                nlink: (*ip).nlink,
                size: (*ip).size,
                addrs: (*ip).addrs,
            },
        )
    };

    let mut bp = bread(dev, iblock(inum));
    bp.write_at(dinode_offset(inum), dinode);
    log_write(&mut bp);
}

fn idup(id: InodeId) -> InodeId {
    let _guard = ITABLE.lock.lock();
    let ip = id.ptr();
    // SAFETY: existing inode reference keeps slot live; ITABLE lock serializes
    // refcount updates.
    unsafe { (*ip).refs += 1 };
    id
}

fn ilock(id: InodeId) {
    let ip = id.ptr();
    // SAFETY: referenced inode slot is live; refcount/validity protected by
    // ITABLE/inode lock protocol.
    if unsafe { (*ip).refs } < 1 {
        panic!("ilock");
    }

    // SAFETY: acquires the inode's embedded sleeping lock for this reference.
    unsafe { (*ip).lock.acquire_raw() };

    // SAFETY: `valid` is only modified while holding the inode sleeplock.
    if !unsafe { (*ip).valid } {
        // SAFETY: dev/inum are immutable while an inode reference exists.
        let (dev, inum) = unsafe { ((*ip).dev, (*ip).inum) };
        let bp = bread(dev, iblock(inum));
        let dinode = bp.read_at::<Dinode>(dinode_offset(inum));
        if !dinode.is_valid_live() {
            panic!("ilock: invalid inode {}", inum);
        }

        // SAFETY: the inode sleeplock is held, so caching fields/validity is
        // synchronized with other lockers.
        unsafe {
            (*ip).kind = dinode.kind;
            (*ip).major = dinode.major;
            (*ip).minor = dinode.minor;
            (*ip).nlink = dinode.nlink;
            (*ip).size = dinode.size;
            (*ip).addrs = dinode.addrs;
            (*ip).valid = true;
        }
    }
}

fn iunlock(id: InodeId) {
    let ip = id.ptr();
    // SAFETY: the caller is unlocking a held inode lock; ownership check and
    // refcount are read on a live static slot.
    if !unsafe { (*ip).lock.is_holding() } || unsafe { (*ip).refs } < 1 {
        panic!("iunlock");
    }

    // SAFETY: balances the held inode sleeplock acquisition in ilock.
    unsafe { (*ip).lock.release_raw() };
}

/// An owned reference to an in-memory inode.
///
/// Calls `iput` automatically on drop (callers must ensure a `Txn` is active
/// when the last reference may drop).
#[must_use = "dropping an InodeRef releases its reference via iput"]
pub(crate) struct InodeRef {
    id: InodeId,
}

impl InodeRef {
    /// Increment this inode's reference count.
    pub(crate) fn dup(&self) -> Self {
        Self { id: idup(self.id) }
    }

    /// Lock this inode for the lifetime of the returned guard.
    pub(crate) fn lock(&self) -> LockedInode<'_> {
        ilock(self.id);
        LockedInode {
            id: self.id,
            _borrow: core::marker::PhantomData,
        }
    }

    /// Lock this inode while transferring ownership of the reference to the
    /// returned guard.
    pub(crate) fn lock_owned(self) -> LockedInodeRef {
        ilock(self.id);
        LockedInodeRef {
            lock: LockedInode {
                id: self.id,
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
    id: InodeId,
    _borrow: core::marker::PhantomData<&'a Inode>,
}

impl<'a> LockedInode<'a> {
    #[inline]
    fn ptr(&self) -> *mut Inode {
        self.id.ptr()
    }

    #[inline]
    pub(crate) fn dev(&self) -> u32 {
        // SAFETY: `LockedInode` guarantees the inode sleeplock is held and the
        // static inode slot is live.
        unsafe { (*self.ptr()).dev }
    }

    #[inline]
    pub(crate) fn inum(&self) -> u32 {
        // SAFETY: locked inode cache field protected by the held sleeplock.
        unsafe { (*self.ptr()).inum }
    }

    #[inline]
    pub(crate) fn kind(&self) -> i16 {
        // SAFETY: locked inode cache field protected by the held sleeplock.
        unsafe { (*self.ptr()).kind }
    }

    #[inline]
    pub(crate) fn major(&self) -> i16 {
        // SAFETY: locked inode cache field protected by the held sleeplock.
        unsafe { (*self.ptr()).major }
    }

    #[inline]
    pub(crate) fn nlink(&self) -> i16 {
        // SAFETY: locked inode cache field protected by the held sleeplock.
        unsafe { (*self.ptr()).nlink }
    }

    #[inline]
    pub(crate) fn size(&self) -> u32 {
        // SAFETY: locked inode cache field protected by the held sleeplock.
        unsafe { (*self.ptr()).size }
    }

    #[inline]
    pub(crate) fn set_nlink(&mut self, nlink: i16) {
        // SAFETY: `&mut self` holds the inode sleeplock and unique field access.
        unsafe { (*self.ptr()).nlink = nlink };
    }

    #[inline]
    pub(crate) fn set_device(&mut self, major: i16, minor: i16) {
        let ip = self.ptr();
        // SAFETY: `&mut self` holds the inode sleeplock and updates cached
        // device fields on a live static slot.
        unsafe {
            (*ip).major = major;
            (*ip).minor = minor;
        }
    }

    pub(crate) fn update(&self) {
        iupdate_raw(self.id);
    }

    pub(crate) fn truncate(&mut self) {
        itrunc_raw(self.id);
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
            let Some(addr) = bmap(self.id, off / BSIZE) else {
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
            let Some(addr) = bmap(self.id, off / BSIZE) else {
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
            // SAFETY: `&mut self` holds the inode sleeplock while caching the
            // updated file size.
            unsafe { (*self.ptr()).size = off };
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

impl Drop for LockedInode<'_> {
    fn drop(&mut self) {
        iunlock(self.id);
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
    let ip = id.ptr();
    let mut guard = ITABLE.lock.lock();

    // SAFETY: refs/valid/nlink are protected by the ITABLE lock for the
    // refcount transition and live static slot.
    let last = unsafe { (*ip).refs == 1 && (*ip).valid && (*ip).nlink == 0 };
    // SAFETY: dev/inum are immutable while the inode reference exists.
    let (dev, inum) = unsafe { ((*ip).dev, (*ip).inum) };

    if last {
        // SAFETY: last reference is taking the inode sleeplock before truncate.
        unsafe { (*ip).lock.acquire_raw() };
        drop(guard);

        itrunc_raw(id);
        // SAFETY: inode sleeplock is held while invalidating cache and
        // releasing the lock after truncation.
        unsafe {
            (*ip).valid = false;
            (*ip).lock.release_raw();
        }

        guard = ITABLE.lock.lock();
    }

    // SAFETY: refcount decrement is serialized by the ITABLE lock.
    unsafe { (*ip).refs -= 1 };
    drop(guard);

    if last {
        ifree(dev, inum);
    }
}

pub(crate) fn ireclaim(dev: c_int) {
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

fn bmap(id: InodeId, bn: u32) -> Option<u32> {
    let ip = id.ptr();
    // SAFETY: called from a locked inode guard; dev is stable while live.
    let dev = unsafe { (*ip).dev };

    if bn < NDIRECT as u32 {
        let idx = bn as usize;
        // SAFETY: inode sleeplock is held; direct-address array index checked
        // against NDIRECT.
        let mut addr = unsafe { (*ip).addrs[idx] };
        if addr == 0 {
            let a = balloc(dev)?;
            addr = a;
            // SAFETY: writing the newly allocated block address while holding
            // the inode sleeplock.
            unsafe { (*ip).addrs[idx] = addr };
        } else {
            validate_data_block(addr, "bmap");
        }
        return Some(addr);
    }

    let bn = bn - NDIRECT as u32;
    if bn < NINDIRECT as u32 {
        // SAFETY: inode sleeplock is held; reading the indirect block address.
        let mut addr = unsafe { (*ip).addrs[NDIRECT] };
        if addr == 0 {
            let a = balloc(dev)?;
            addr = a;
            // SAFETY: caching the newly allocated indirect block address under
            // the inode sleeplock.
            unsafe { (*ip).addrs[NDIRECT] = addr };
        } else {
            validate_data_block(addr, "bmap");
        }

        let mut bp = bread(dev, addr);
        let offset = bn as usize * core::mem::size_of::<u32>();
        let mut addr = bp.read_at::<u32>(offset);
        if addr == 0 {
            let new_addr = balloc(dev)?;
            addr = new_addr;
            bp.write_at(offset, addr);
            log_write(&mut bp);
        } else {
            validate_data_block(addr, "bmap");
        }
        return Some(addr);
    }

    panic!("bmap: out of range");
}

fn itrunc_raw(id: InodeId) {
    let ip = id.ptr();
    // SAFETY: called with the inode sleeplock held; dev is stable while live.
    let dev = unsafe { (*ip).dev };

    for i in 0..NDIRECT {
        // SAFETY: direct-address array index is bounded by NDIRECT and the
        // inode sleeplock is held.
        let addr = unsafe { (*ip).addrs[i] };
        if addr != 0 {
            bfree(dev, addr);
            // SAFETY: clearing the direct address under the inode sleeplock.
            unsafe { (*ip).addrs[i] = 0 };
        }
    }

    // SAFETY: reading the indirect block address while holding inode lock.
    let indirect = unsafe { (*ip).addrs[NDIRECT] };
    if indirect != 0 {
        validate_data_block(indirect, "itrunc");
        let bp = bread(dev, indirect);
        let mut j = 0usize;
        while j < NINDIRECT {
            let addr = bp.read_at::<u32>(j * core::mem::size_of::<u32>());
            if addr != 0 {
                bfree(dev, addr);
            }
            j += 1;
        }
        drop(bp);
        bfree(dev, indirect);
        // SAFETY: clearing the indirect address under the inode sleeplock.
        unsafe { (*ip).addrs[NDIRECT] = 0 };
    }

    // SAFETY: truncation resets the cached inode size under the inode lock.
    unsafe { (*ip).size = 0 };
    iupdate_raw(id);
}

#[inline]
fn path_prefix(path: &[u8]) -> &[u8] {
    &path[..c_str_len(path)]
}

fn namex(
    path: &[u8],
    current: Option<&CurrentProc>,
    parent_only: bool,
    name: &mut [u8; DIRSIZ],
) -> Option<InodeRef> {
    let path = path_prefix(path);
    let mut rest = path;
    let mut ip = if path.first() == Some(&b'/') {
        iget(ROOTDEV, ROOTINO)?
    } else {
        current?.dup_cwd()?
    };

    while !rest.is_empty() {
        while rest.first() == Some(&b'/') {
            rest = &rest[1..];
        }
        if rest.is_empty() {
            break;
        }

        let end = rest.iter().position(|&b| b == b'/').unwrap_or(rest.len());
        let component = &rest[..end];
        let mut after = &rest[end..];
        while after.first() == Some(&b'/') {
            after = &after[1..];
        }

        let mut ilock = ip.lock();
        if ilock.kind() != T_DIR || ilock.nlink() == 0 {
            return None;
        }
        if parent_only && after.is_empty() {
            fill_name(name, component);
            drop(ilock);
            return Some(ip);
        }

        let (next, _) = ilock.lookup(component)?;
        drop(ilock);
        ip = next;
        rest = after;
    }

    if parent_only {
        return None;
    }

    Some(ip)
}

pub(crate) fn namei(path: &[u8], current: &CurrentProc) -> Option<InodeRef> {
    let mut name = [0u8; DIRSIZ];
    namex(path, Some(current), false, &mut name)
}

pub(crate) fn nameiparent(
    path: &[u8],
    current: &CurrentProc,
    name: &mut [u8; DIRSIZ],
) -> Option<InodeRef> {
    namex(path, Some(current), true, name)
}

/// Resolve an absolute path without a current process (boot-time root lookup).
pub(crate) fn namei_root(path: &[u8]) -> Option<InodeRef> {
    let mut name = [0u8; DIRSIZ];
    namex(path, None, false, &mut name)
}
