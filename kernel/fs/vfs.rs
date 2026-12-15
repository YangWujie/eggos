//! File system: blocks, inodes, directories, and path lookup.

use core::cell::UnsafeCell;
use core::ffi::c_int;
use core::ptr;

use crate::abi::Stat;
use crate::error::{Errno, KResult};
use crate::fs::bio::bread;
use crate::fs::log::{initlog, log_write, Txn};
use crate::fs_layout::{
    Dinode, Dirent, Superblock, BPB, BSIZE, DIRSIZ, FSMAGIC, IPB, MAXFILE, NDIRECT, NINDIRECT,
    ROOTDEV, ROOTINO, T_DIR,
};
use crate::kprintln;
use crate::mm::vm::{CopySource, CopyTarget, UserAddr};
use crate::param::NINODE;
use crate::proc::process::{either_copyin, either_copyout, myproc};
use crate::string::c_str_len;
use crate::sync::sleeplock::{acquiresleep, holdingsleep, releasesleep, Sleeplock};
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
    unsafe { &*SB.0.get() }
}

#[inline]
fn iblock(inum: u32) -> u32 {
    inum / IPB + sb().inodestart
}

#[inline]
fn bblock(b: u32) -> u32 {
    b / BPB + sb().bmapstart
}

#[inline]
fn dinode_offset(inum: u32) -> usize {
    (inum % IPB) as usize * core::mem::size_of::<Dinode>()
}

fn readsb(dev: u32) -> Superblock {
    let bp = bread(dev, 1);
    bp.read_at::<Superblock>(0)
}

pub(crate) unsafe fn fsinit(dev: c_int) {
    let sbp = readsb(dev as u32);
    if sbp.magic != FSMAGIC {
        panic!("invalid file system");
    }
    unsafe { SB.init(sbp) };

    initlog(dev, &sbp);
    ireclaim(dev);
}

fn bzero(dev: u32, bno: u32) {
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
        let (refs, ip_dev, ip_inum) = unsafe { ((*ip).refs, (*ip).dev, (*ip).inum) };
        if refs > 0 && ip_dev == dev && ip_inum == inum {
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
    unsafe { (*ip).refs += 1 };
    id
}

fn ilock(id: InodeId) {
    let ip = id.ptr();
    if unsafe { (*ip).refs } < 1 {
        panic!("ilock");
    }

    unsafe { acquiresleep(ptr::addr_of_mut!((*ip).lock)) };

    if !unsafe { (*ip).valid } {
        let (dev, inum) = unsafe { ((*ip).dev, (*ip).inum) };
        let bp = bread(dev, iblock(inum));
        let dinode = bp.read_at::<Dinode>(dinode_offset(inum));

        unsafe {
            (*ip).kind = dinode.kind;
            (*ip).major = dinode.major;
            (*ip).minor = dinode.minor;
            (*ip).nlink = dinode.nlink;
            (*ip).size = dinode.size;
            (*ip).addrs = dinode.addrs;
            (*ip).valid = true;
        }

        if unsafe { (*ip).kind } == 0 {
            panic!("ilock: no type");
        }
    }
}

fn iunlock(id: InodeId) {
    let ip = id.ptr();
    if !unsafe { holdingsleep(ptr::addr_of_mut!((*ip).lock)) } || unsafe { (*ip).refs } < 1 {
        panic!("iunlock");
    }

    unsafe { releasesleep(ptr::addr_of_mut!((*ip).lock)) };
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
        unsafe { (*self.ptr()).dev }
    }

    #[inline]
    pub(crate) fn inum(&self) -> u32 {
        unsafe { (*self.ptr()).inum }
    }

    #[inline]
    pub(crate) fn kind(&self) -> i16 {
        unsafe { (*self.ptr()).kind }
    }

    #[inline]
    pub(crate) fn major(&self) -> i16 {
        unsafe { (*self.ptr()).major }
    }

    #[inline]
    pub(crate) fn nlink(&self) -> i16 {
        unsafe { (*self.ptr()).nlink }
    }

    #[inline]
    pub(crate) fn size(&self) -> u32 {
        unsafe { (*self.ptr()).size }
    }

    #[inline]
    pub(crate) fn set_nlink(&mut self, nlink: i16) {
        unsafe { (*self.ptr()).nlink = nlink };
    }

    #[inline]
    pub(crate) fn set_device(&mut self, major: i16, minor: i16) {
        let ip = self.ptr();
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

    fn read_impl(&mut self, mut dst: CopyTarget<'_>, mut off: u32, mut n: u32) -> KResult<u32> {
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

            let chunk_dst = match &mut dst {
                CopyTarget::User(addr) => CopyTarget::User(addr.wrapping_add(tot as u64)),
                CopyTarget::Kernel(buf) => {
                    let start = tot as usize;
                    let end = start + m as usize;
                    let Some(slot) = buf.get_mut(start..end) else {
                        return Err(Errno::Fault);
                    };
                    CopyTarget::Kernel(slot)
                }
            };

            if either_copyout(chunk_dst, src).is_err() {
                return Err(Errno::Fault);
            }

            tot += m;
            off += m;
        }

        Ok(tot)
    }

    fn write_impl(&mut self, src: CopySource<'_>, mut off: u32, n: u32) -> KResult<u32> {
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

            let chunk_src = match src {
                CopySource::User(addr) => CopySource::User(addr.wrapping_add(tot as u64)),
                CopySource::Kernel(bytes) => {
                    let start = tot as usize;
                    let end = start + m as usize;
                    let Some(part) = bytes.get(start..end) else {
                        return Err(Errno::Fault);
                    };
                    CopySource::Kernel(part)
                }
            };

            if either_copyin(chunk_src, dst).is_err() {
                log_write(&mut bp);
                break;
            }

            log_write(&mut bp);
            tot += m;
            off += m;
        }

        if off > self.size() {
            unsafe { (*self.ptr()).size = off };
        }
        self.update();

        Ok(tot)
    }

    pub(crate) fn read_kernel(&mut self, dst: &mut [u8], off: u32) -> KResult<u32> {
        let n = u32::try_from(dst.len()).map_err(|_| Errno::Inval)?;
        self.read_impl(CopyTarget::Kernel(dst), off, n)
    }

    pub(crate) fn read_user(&mut self, dst: UserAddr, off: u32, n: u32) -> KResult<u32> {
        self.read_impl(CopyTarget::User(dst), off, n)
    }

    pub(crate) fn write_kernel(&mut self, src: &[u8], off: u32) -> KResult<u32> {
        let n = u32::try_from(src.len()).map_err(|_| Errno::Inval)?;
        self.write_impl(CopySource::Kernel(src), off, n)
    }

    pub(crate) fn write_user(&mut self, src: UserAddr, off: u32, n: u32) -> KResult<u32> {
        self.write_impl(CopySource::User(src), off, n)
    }

    pub(crate) fn read_dirent(&mut self, off: u32) -> KResult<Dirent> {
        let mut de = Dirent::default();
        let n = core::mem::size_of::<Dirent>();
        let bytes =
            unsafe { core::slice::from_raw_parts_mut(&mut de as *mut Dirent as *mut u8, n) };
        if self.read_kernel(bytes, off)? != n as u32 {
            return Err(Errno::Fault);
        }
        Ok(de)
    }

    pub(crate) fn write_dirent(&mut self, de: &Dirent, off: u32) -> KResult<()> {
        let n = core::mem::size_of::<Dirent>();
        let bytes = unsafe { core::slice::from_raw_parts(de as *const Dirent as *const u8, n) };
        if self.write_kernel(bytes, off)? != n as u32 {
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
                return iget(self.dev(), de.inum as u32).map(|ip| (ip, off));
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
        let this = core::mem::ManuallyDrop::new(self);
        iunlock(this.ip.id);
        unsafe { ptr::read(&this.ip) }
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

    let last = unsafe { (*ip).refs == 1 && (*ip).valid && (*ip).nlink == 0 };
    let (dev, inum) = unsafe { ((*ip).dev, (*ip).inum) };

    if last {
        unsafe { acquiresleep(ptr::addr_of_mut!((*ip).lock)) };
        drop(guard);

        itrunc_raw(id);
        unsafe {
            (*ip).valid = false;
            releasesleep(ptr::addr_of_mut!((*ip).lock));
        }

        guard = ITABLE.lock.lock();
    }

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
    let dev = unsafe { (*ip).dev };

    if bn < NDIRECT as u32 {
        let idx = bn as usize;
        let mut addr = unsafe { (*ip).addrs[idx] };
        if addr == 0 {
            let a = balloc(dev)?;
            addr = a;
            unsafe { (*ip).addrs[idx] = addr };
        }
        return Some(addr);
    }

    let bn = bn - NDIRECT as u32;
    if bn < NINDIRECT as u32 {
        let mut addr = unsafe { (*ip).addrs[NDIRECT] };
        if addr == 0 {
            let a = balloc(dev)?;
            addr = a;
            unsafe { (*ip).addrs[NDIRECT] = addr };
        }

        let mut bp = bread(dev, addr);
        let offset = bn as usize * core::mem::size_of::<u32>();
        let mut addr = bp.read_at::<u32>(offset);
        if addr == 0 {
            let new_addr = balloc(dev)?;
            addr = new_addr;
            bp.write_at(offset, addr);
            log_write(&mut bp);
        }
        return Some(addr);
    }

    panic!("bmap: out of range");
}

fn itrunc_raw(id: InodeId) {
    let ip = id.ptr();
    let dev = unsafe { (*ip).dev };

    for i in 0..NDIRECT {
        let addr = unsafe { (*ip).addrs[i] };
        if addr != 0 {
            bfree(dev, addr);
            unsafe { (*ip).addrs[i] = 0 };
        }
    }

    let indirect = unsafe { (*ip).addrs[NDIRECT] };
    if indirect != 0 {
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
        unsafe { (*ip).addrs[NDIRECT] = 0 };
    }

    unsafe { (*ip).size = 0 };
    iupdate_raw(id);
}

#[inline]
fn name_byte(name: &[u8], index: usize) -> u8 {
    name.get(index).copied().unwrap_or(0)
}

fn compare_names(a: &[u8], b: &[u8]) -> core::cmp::Ordering {
    for i in 0..DIRSIZ {
        let x = name_byte(a, i);
        let y = name_byte(b, i);
        if x == 0 || x != y {
            return x.cmp(&y);
        }
    }
    core::cmp::Ordering::Equal
}

pub(crate) fn name_eq(a: &[u8], b: &[u8]) -> bool {
    compare_names(a, b).is_eq()
}

fn fill_name(dst: &mut [u8; DIRSIZ], src: &[u8]) {
    dst.fill(0);
    let len = core::cmp::min(src.len(), DIRSIZ);
    for (out, &byte) in dst[..len].iter_mut().zip(&src[..len]) {
        if byte == 0 {
            break;
        }
        *out = byte;
    }
}

fn path_prefix(path: &[u8]) -> &[u8] {
    &path[..c_str_len(path)]
}

fn namex(path: &[u8], nameiparent: bool, name: &mut [u8; DIRSIZ]) -> Option<InodeRef> {
    let path = path_prefix(path);
    let mut rest = path;
    let mut ip = if path.first() == Some(&b'/') {
        iget(ROOTDEV, ROOTINO)?
    } else {
        let current = unsafe { myproc() };
        current.dup_cwd()?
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
        if nameiparent && after.is_empty() {
            fill_name(name, component);
            drop(ilock);
            return Some(ip);
        }

        let (next, _) = ilock.lookup(component)?;
        drop(ilock);
        ip = next;
        rest = after;
    }

    if nameiparent {
        return None;
    }

    Some(ip)
}

pub(crate) fn namei(path: &[u8]) -> Option<InodeRef> {
    let mut name = [0u8; DIRSIZ];
    namex(path, false, &mut name)
}

pub(crate) fn nameiparent(path: &[u8], name: &mut [u8; DIRSIZ]) -> Option<InodeRef> {
    namex(path, true, name)
}
