//! File system: blocks, inodes, directories, and path lookup.

use core::ffi::{c_char, c_int, c_void};
use core::ptr::{self, NonNull};

use crate::bio::bread;
use crate::error::{Errno, KResult};
use crate::file::Stat;
use crate::log::{initlog, log_write, Superblock, Txn};
use crate::printk::{panic, printk};
use crate::proc::{either_copyin, either_copyout, myproc};
use crate::sleeplock::{acquiresleep, holdingsleep, initsleeplock, releasesleep, Sleeplock};
use crate::spinlock::SpinLock;
use crate::string::{copy_fixed_raw, copy_raw, fill_raw, strncmp};

const BSIZE: u32 = 1024;
const NINODE: usize = 50;
const NDIRECT: usize = 12;
const NINDIRECT: usize = 256;
const MAXFILE: u32 = (NDIRECT + NINDIRECT) as u32;
const DIRSIZ: usize = 14;
const IPB: u32 = 16;
const BPB: u32 = BSIZE * 8;
const FSMAGIC: u32 = 0x1020_3040;
const ROOTDEV: u32 = 1;
const ROOTINO: u32 = 1;

const T_DIR: i16 = 1;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Dinode {
    type_: i16,
    major: i16,
    minor: i16,
    nlink: i16,
    size: u32,
    addrs: [u32; NDIRECT + 1],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(crate) struct Dirent {
    pub(crate) inum: u16,
    pub(crate) name: [u8; DIRSIZ],
}

#[repr(C)]
pub struct Inode {
    pub(crate) dev: u32,
    pub(crate) inum: u32,
    pub(crate) ref_: c_int,
    pub(crate) lock: Sleeplock,
    pub(crate) valid: c_int,
    pub(crate) type_: i16,
    pub(crate) major: i16,
    pub(crate) minor: i16,
    pub(crate) nlink: i16,
    pub(crate) size: u32,
    pub(crate) addrs: [u32; NDIRECT + 1],
}

impl Inode {
    const fn new() -> Self {
        Self {
            dev: 0,
            inum: 0,
            ref_: 0,
            lock: Sleeplock::new(),
            valid: 0,
            type_: 0,
            major: 0,
            minor: 0,
            nlink: 0,
            size: 0,
            addrs: [0; NDIRECT + 1],
        }
    }
}

struct Itable {
    lock: SpinLock,
    inode: [Inode; NINODE],
}

impl Itable {
    const fn new() -> Self {
        Self {
            lock: SpinLock::new(b"itable\0"),
            inode: [const { Inode::new() }; NINODE],
        }
    }
}

const _: () = assert!(core::mem::size_of::<Dinode>() == 64);
const _: () = assert!(core::mem::size_of::<Dirent>() == 16);
const _: () = assert!(core::mem::size_of::<Inode>() == 136);

static mut SB: Superblock = Superblock::new();
static mut ITABLE: Itable = Itable::new();

#[inline]
fn sb() -> *const Superblock {
    ptr::addr_of!(SB)
}

#[inline]
fn itable() -> *mut Itable {
    ptr::addr_of_mut!(ITABLE)
}

#[inline]
fn iblock(inum: u32) -> u32 {
    inum / IPB + unsafe { (*sb()).inodestart }
}

#[inline]
fn bblock(b: u32) -> u32 {
    b / BPB + unsafe { (*sb()).bmapstart }
}

unsafe fn readsb(dev: u32, out: *mut Superblock) {
    let bp = bread(dev, 1);
    unsafe {
        copy_raw(
            out.cast::<u8>(),
            bp.data.as_ptr(),
            core::mem::size_of::<Superblock>(),
        );
    }
}

#[no_mangle]
pub(crate) unsafe extern "C" fn fsinit(dev: c_int) {
    let sbp = ptr::addr_of_mut!(SB);
    unsafe { readsb(dev as u32, sbp) };

    if unsafe { (*sbp).magic } != FSMAGIC {
        unsafe { panic(c"invalid file system".as_ptr()) };
    }

    unsafe { initlog(dev, sbp) };
    unsafe { ireclaim(dev) };
}

unsafe fn bzero(dev: u32, bno: u32) {
    let mut bp = bread(dev, bno);
    unsafe {
        fill_raw(bp.data.as_mut_ptr(), 0, BSIZE as usize);
        log_write(bp.as_ptr());
    }
}

unsafe fn balloc(dev: u32) -> u32 {
    let sbp = sb();
    let mut b = 0u32;

    while b < unsafe { (*sbp).size } {
        let mut bp = bread(dev, bblock(b));
        let mut bi = 0u32;

        while bi < BPB && b + bi < unsafe { (*sbp).size } {
            let m = 1u8 << (bi % 8);
            let idx = (bi / 8) as usize;

            if bp.data[idx] & m == 0 {
                unsafe {
                    bp.data[idx] |= m;
                    log_write(bp.as_ptr());
                }
                drop(bp);
                unsafe { bzero(dev, b + bi) };
                return b + bi;
            }
            bi += 1;
        }

        b += BPB;
    }

    unsafe { printk(c"balloc: out of blocks\n".as_ptr()) };
    0
}

unsafe fn bfree(dev: u32, b: u32) {
    let mut bp = bread(dev, bblock(b));
    let bi = b % BPB;
    let m = 1u8 << (bi % 8);
    let idx = (bi / 8) as usize;

    if bp.data[idx] & m == 0 {
        unsafe { panic(c"freeing free block".as_ptr()) };
    }

    unsafe {
        bp.data[idx] &= !m;
        log_write(bp.as_ptr());
    }
}

#[no_mangle]
pub(crate) unsafe extern "C" fn iinit() {
    let it = itable();
    let base = unsafe { ptr::addr_of_mut!((*it).inode).cast::<Inode>() };
    let mut i = 0usize;

    while i < NINODE {
        let ip = unsafe { base.add(i) };
        unsafe { initsleeplock(ptr::addr_of_mut!((*ip).lock), c"inode".as_ptr()) };
        i += 1;
    }
}

unsafe fn iget(dev: u32, inum: u32) -> *mut Inode {
    let it = itable();
    let base = unsafe { ptr::addr_of_mut!((*it).inode).cast::<Inode>() };
    let guard = unsafe { (*it).lock.lock() };
    let mut empty: *mut Inode = ptr::null_mut();

    let mut i = 0usize;
    while i < NINODE {
        let ip = unsafe { base.add(i) };
        if unsafe { (*ip).ref_ } > 0 && unsafe { (*ip).dev == dev && (*ip).inum == inum } {
            unsafe { (*ip).ref_ += 1 };
            drop(guard);
            return ip;
        }
        if empty.is_null() && unsafe { (*ip).ref_ == 0 } {
            empty = ip;
        }
        i += 1;
    }

    if empty.is_null() {
        unsafe { panic(c"iget: no inodes".as_ptr()) };
    }

    unsafe {
        (*empty).dev = dev;
        (*empty).inum = inum;
        (*empty).ref_ = 1;
        (*empty).valid = 0;
    }
    drop(guard);
    empty
}

#[no_mangle]
pub(crate) unsafe extern "C" fn ialloc(dev: u32, type_: i16) -> *mut Inode {
    let sbp = sb();
    let mut inum = 1u32;

    while inum < unsafe { (*sbp).ninodes } {
        let mut bp = bread(dev, iblock(inum));
        let dip = unsafe {
            bp.data
                .as_mut_ptr()
                .cast::<Dinode>()
                .add((inum % IPB) as usize)
        };

        if unsafe { (*dip).type_ } == 0 {
            unsafe {
                fill_raw(dip.cast::<u8>(), 0, core::mem::size_of::<Dinode>());
                (*dip).type_ = type_;
                log_write(bp.as_ptr());
            }
            drop(bp);
            return unsafe { iget(dev, inum) };
        }

        inum += 1;
    }

    unsafe { printk(c"ialloc: no inodes\n".as_ptr()) };
    ptr::null_mut()
}

#[no_mangle]
pub(crate) unsafe extern "C" fn iupdate(ip: *mut Inode) {
    let mut bp = bread(unsafe { (*ip).dev }, iblock(unsafe { (*ip).inum }));
    let dip = unsafe {
        bp.data
            .as_mut_ptr()
            .cast::<Dinode>()
            .add(((*ip).inum % IPB) as usize)
    };

    unsafe {
        (*dip).type_ = (*ip).type_;
        (*dip).major = (*ip).major;
        (*dip).minor = (*ip).minor;
        (*dip).nlink = (*ip).nlink;
        (*dip).size = (*ip).size;
        copy_raw(
            (*dip).addrs.as_mut_ptr().cast::<u8>(),
            (*ip).addrs.as_ptr().cast::<u8>(),
            core::mem::size_of_val(&(*ip).addrs),
        );
        log_write(bp.as_ptr());
    }
}

#[no_mangle]
pub(crate) unsafe extern "C" fn idup(ip: *mut Inode) -> *mut Inode {
    let it = itable();
    let _guard = unsafe { (*it).lock.lock() };
    unsafe { (*ip).ref_ += 1 };
    ip
}

#[no_mangle]
pub(crate) unsafe extern "C" fn ilock(ip: *mut Inode) {
    if ip.is_null() || unsafe { (*ip).ref_ } < 1 {
        unsafe { panic(c"ilock".as_ptr()) };
    }

    unsafe { acquiresleep(ptr::addr_of_mut!((*ip).lock)) };

    if unsafe { (*ip).valid } == 0 {
        let bp = bread(unsafe { (*ip).dev }, iblock(unsafe { (*ip).inum }));
        let dip = unsafe {
            bp.data
                .as_ptr()
                .cast::<Dinode>()
                .add(((*ip).inum % IPB) as usize)
        };

        unsafe {
            (*ip).type_ = (*dip).type_;
            (*ip).major = (*dip).major;
            (*ip).minor = (*dip).minor;
            (*ip).nlink = (*dip).nlink;
            (*ip).size = (*dip).size;
            copy_raw(
                (*ip).addrs.as_mut_ptr().cast::<u8>(),
                (*dip).addrs.as_ptr().cast::<u8>(),
                core::mem::size_of_val(&(*ip).addrs),
            );
            (*ip).valid = 1;
        }

        if unsafe { (*ip).type_ } == 0 {
            unsafe { panic(c"ilock: no type".as_ptr()) };
        }
    }
}

#[no_mangle]
pub(crate) unsafe extern "C" fn iunlock(ip: *mut Inode) {
    if ip.is_null()
        || unsafe { holdingsleep(ptr::addr_of_mut!((*ip).lock)) } == 0
        || unsafe { (*ip).ref_ } < 1
    {
        unsafe { panic(c"iunlock".as_ptr()) };
    }

    unsafe { releasesleep(ptr::addr_of_mut!((*ip).lock)) };
}

/// A locked inode.
///
/// Unlocks the inode when the guard is dropped. This guard does not own a
/// reference; callers that hold one must still call `iput`.
#[must_use = "the inode is unlocked when the guard is dropped"]
pub(crate) struct InodeGuard {
    ip: *mut Inode,
    put: bool,
}

impl InodeGuard {
    pub(crate) fn lock(ip: *mut Inode) -> InodeGuard {
        unsafe { ilock(ip) };
        InodeGuard { ip, put: false }
    }

    /// Lock an inode and drop its reference when the guard is released.
    pub(crate) fn lock_put(ip: *mut Inode) -> InodeGuard {
        unsafe { ilock(ip) };
        InodeGuard { ip, put: true }
    }

    /// Take ownership of an already-locked inode and unlock it on release.
    ///
    /// # Safety
    ///
    /// `ip` must be locked.
    pub(crate) unsafe fn from_locked(ip: *mut Inode) -> InodeGuard {
        InodeGuard { ip, put: false }
    }

    /// Take ownership of an already-locked inode and drop its reference on
    /// release.
    ///
    /// # Safety
    ///
    /// `ip` must be locked and hold a reference.
    pub(crate) unsafe fn from_locked_put(ip: *mut Inode) -> InodeGuard {
        InodeGuard { ip, put: true }
    }

    /// Relinquish the guard without unlocking, transferring the lock to the
    /// caller.
    ///
    /// # Safety
    ///
    /// The caller must eventually unlock and release the inode reference.
    pub(crate) unsafe fn into_raw(self) -> *mut Inode {
        let ip = self.ip;
        core::mem::forget(self);
        ip
    }
}

impl Drop for InodeGuard {
    fn drop(&mut self) {
        unsafe {
            if self.put {
                iunlockput(self.ip);
            } else {
                iunlock(self.ip);
            }
        }
    }
}

unsafe fn ifree(dev: u32, inum: u32) {
    let mut bp = bread(dev, iblock(inum));
    let dip = unsafe {
        bp.data
            .as_mut_ptr()
            .cast::<Dinode>()
            .add((inum % IPB) as usize)
    };
    unsafe {
        (*dip).type_ = 0;
        log_write(bp.as_ptr());
    }
}

#[no_mangle]
pub(crate) unsafe extern "C" fn iput(ip: *mut Inode) {
    let it = itable();
    let mut guard = unsafe { (*it).lock.lock() };

    let last = unsafe { (*ip).ref_ == 1 && (*ip).valid != 0 && (*ip).nlink == 0 };
    let dev = unsafe { (*ip).dev };
    let inum = unsafe { (*ip).inum };

    if last {
        unsafe { acquiresleep(ptr::addr_of_mut!((*ip).lock)) };
        drop(guard);

        unsafe {
            itrunc(ip);
            (*ip).valid = 0;
            releasesleep(ptr::addr_of_mut!((*ip).lock));
        }

        guard = unsafe { (*it).lock.lock() };
    }

    unsafe { (*ip).ref_ -= 1 };
    drop(guard);

    if last {
        unsafe { ifree(dev, inum) };
    }
}

#[no_mangle]
pub(crate) unsafe extern "C" fn iunlockput(ip: *mut Inode) {
    unsafe {
        iunlock(ip);
        iput(ip);
    }
}

#[no_mangle]
pub(crate) unsafe extern "C" fn ireclaim(dev: c_int) {
    let sbp = sb();
    let mut inum = 1u32;

    while inum < unsafe { (*sbp).ninodes } {
        let bp = bread(dev as u32, iblock(inum));
        let dip = unsafe { bp.data.as_ptr().cast::<Dinode>().add((inum % IPB) as usize) };

        let mut ip: *mut Inode = ptr::null_mut();
        if unsafe { (*dip).type_ } != 0 && unsafe { (*dip).nlink } == 0 {
            unsafe {
                printk(c"ireclaim: orphaned inode %d\n".as_ptr(), inum);
            }
            ip = unsafe { iget(dev as u32, inum) };
        }

        drop(bp);

        if !ip.is_null() {
            let _txn = Txn::begin();
            {
                let _ilock = InodeGuard::lock(ip);
            }
            unsafe { iput(ip) };
        }

        inum += 1;
    }
}

unsafe fn bmap(ip: *mut Inode, bn: u32) -> u32 {
    if bn < NDIRECT as u32 {
        let mut addr = unsafe { *(*ip).addrs.get_unchecked(bn as usize) };
        if addr == 0 {
            addr = unsafe { balloc((*ip).dev) };
            if addr == 0 {
                return 0;
            }
            unsafe { *(*ip).addrs.get_unchecked_mut(bn as usize) = addr };
        }
        return addr;
    }

    let bn = bn - NDIRECT as u32;
    if bn < NINDIRECT as u32 {
        let mut addr = unsafe { *(*ip).addrs.get_unchecked(NDIRECT) };
        if addr == 0 {
            addr = unsafe { balloc((*ip).dev) };
            if addr == 0 {
                return 0;
            }
            unsafe { *(*ip).addrs.get_unchecked_mut(NDIRECT) = addr };
        }

        let mut bp = bread(unsafe { (*ip).dev }, addr);
        let a = bp.data.as_mut_ptr().cast::<u32>();
        let mut addr = unsafe { *a.add(bn as usize) };
        if addr == 0 {
            addr = unsafe { balloc((*ip).dev) };
            if addr != 0 {
                unsafe {
                    *a.add(bn as usize) = addr;
                    log_write(bp.as_ptr());
                }
            }
        }
        return addr;
    }

    unsafe { panic(c"bmap: out of range".as_ptr()) };
}

#[no_mangle]
pub(crate) unsafe extern "C" fn itrunc(ip: *mut Inode) {
    let mut i = 0usize;
    while i < NDIRECT {
        let addr = unsafe { *(*ip).addrs.get_unchecked(i) };
        if addr != 0 {
            unsafe {
                bfree((*ip).dev, addr);
                *(*ip).addrs.get_unchecked_mut(i) = 0;
            }
        }
        i += 1;
    }

    let indirect = unsafe { *(*ip).addrs.get_unchecked(NDIRECT) };
    if indirect != 0 {
        let bp = bread(unsafe { (*ip).dev }, indirect);
        let a = bp.data.as_ptr().cast::<u32>();
        let mut j = 0usize;
        while j < NINDIRECT {
            let addr = unsafe { *a.add(j) };
            if addr != 0 {
                unsafe { bfree((*ip).dev, addr) };
            }
            j += 1;
        }
        drop(bp);
        unsafe {
            bfree((*ip).dev, indirect);
            *(*ip).addrs.get_unchecked_mut(NDIRECT) = 0;
        }
    }

    unsafe {
        (*ip).size = 0;
        iupdate(ip);
    }
}

#[no_mangle]
pub(crate) unsafe extern "C" fn stati(ip: *mut Inode, st: *mut Stat) {
    unsafe {
        (*st).dev = (*ip).dev as c_int;
        (*st).ino = (*ip).inum;
        (*st).type_ = (*ip).type_;
        (*st).nlink = (*ip).nlink;
        (*st).size = (*ip).size as u64;
    }
}

#[no_mangle]
pub(crate) unsafe fn readi(
    ip: *mut Inode,
    user_dst: c_int,
    mut dst: u64,
    mut off: u32,
    mut n: u32,
) -> KResult<u32> {
    let size = unsafe { (*ip).size };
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
        let addr = unsafe { bmap(ip, off / BSIZE) };
        if addr == 0 {
            break;
        }
        let mut bp = bread(unsafe { (*ip).dev }, addr);
        let m = core::cmp::min(n - tot, BSIZE - off % BSIZE);
        let src = unsafe {
            bp.data
                .as_mut_ptr()
                .add((off % BSIZE) as usize)
                .cast::<c_void>()
        };

        if unsafe { either_copyout(user_dst, dst, src, m as u64) }.is_err() {
            return Err(Errno::Fault);
        }

        tot += m;
        off += m;
        dst += m as u64;
    }

    Ok(tot)
}

pub(crate) unsafe fn writei(
    ip: *mut Inode,
    user_src: c_int,
    mut src: u64,
    mut off: u32,
    n: u32,
) -> KResult<u32> {
    let size = unsafe { (*ip).size };
    let end = match off.checked_add(n) {
        Some(end) => end,
        None => return Err(Errno::Inval),
    };
    if off > size || end > MAXFILE * BSIZE {
        return Err(Errno::Inval);
    }

    let mut tot = 0u32;
    while tot < n {
        let addr = unsafe { bmap(ip, off / BSIZE) };
        if addr == 0 {
            break;
        }
        let mut bp = bread(unsafe { (*ip).dev }, addr);
        let m = core::cmp::min(n - tot, BSIZE - off % BSIZE);
        let dst = unsafe {
            bp.data
                .as_mut_ptr()
                .add((off % BSIZE) as usize)
                .cast::<c_void>()
        };

        if unsafe { either_copyin(dst, user_src, src, m as u64) }.is_err() {
            unsafe { log_write(bp.as_ptr()) };
            break;
        }

        unsafe { log_write(bp.as_ptr()) };
        tot += m;
        off += m;
        src += m as u64;
    }

    if off > unsafe { (*ip).size } {
        unsafe { (*ip).size = off };
    }
    unsafe { iupdate(ip) };

    Ok(tot)
}

#[no_mangle]
pub(crate) unsafe extern "C" fn namecmp(s: *const c_char, t: *const c_char) -> c_int {
    unsafe { strncmp(s.cast::<u8>(), t.cast::<u8>(), DIRSIZ) }
}

pub(crate) unsafe fn dirlookup(
    dp: *mut Inode,
    name: *const c_char,
    poff: *mut u32,
) -> Option<NonNull<Inode>> {
    if unsafe { (*dp).type_ } != T_DIR {
        unsafe { panic(c"dirlookup not DIR".as_ptr()) };
    }

    let mut off = 0u32;
    while off < unsafe { (*dp).size } {
        let mut de = Dirent::default();
        if unsafe {
            readi(
                dp,
                0,
                &mut de as *mut Dirent as u64,
                off,
                core::mem::size_of::<Dirent>() as u32,
            )
        } != Ok(core::mem::size_of::<Dirent>() as u32)
        {
            unsafe { panic(c"dirlookup read".as_ptr()) };
        }

        if de.inum != 0 && unsafe { namecmp(name, de.name.as_ptr().cast::<c_char>()) } == 0 {
            if !poff.is_null() {
                unsafe { *poff = off };
            }
            return NonNull::new(unsafe { iget((*dp).dev, de.inum as u32) });
        }

        off += core::mem::size_of::<Dirent>() as u32;
    }

    None
}

pub(crate) unsafe fn dirlink(dp: *mut Inode, name: *const c_char, inum: u32) -> KResult<()> {
    if let Some(ip) = unsafe { dirlookup(dp, name, ptr::null_mut()) } {
        unsafe { iput(ip.as_ptr()) };
        return Err(Errno::Fault);
    }

    let mut de = Dirent::default();
    let mut off = 0u32;
    while off < unsafe { (*dp).size } {
        if unsafe {
            readi(
                dp,
                0,
                &mut de as *mut Dirent as u64,
                off,
                core::mem::size_of::<Dirent>() as u32,
            )
        } != Ok(core::mem::size_of::<Dirent>() as u32)
        {
            unsafe { panic(c"dirlink read".as_ptr()) };
        }
        if de.inum == 0 {
            break;
        }
        off += core::mem::size_of::<Dirent>() as u32;
    }

    unsafe {
        copy_fixed_raw(de.name.as_mut_ptr(), name.cast::<u8>(), DIRSIZ);
        de.inum = inum as u16;
    }

    if unsafe {
        writei(
            dp,
            0,
            &de as *const Dirent as u64,
            off,
            core::mem::size_of::<Dirent>() as u32,
        )
    } != Ok(core::mem::size_of::<Dirent>() as u32)
    {
        return Err(Errno::Fault);
    }

    Ok(())
}

unsafe fn skipelem(path: *const c_char, name: *mut c_char) -> *const c_char {
    let mut path = path;
    while unsafe { *path } == b'/' as c_char {
        path = unsafe { path.add(1) };
    }
    if unsafe { *path } == 0 {
        return ptr::null();
    }

    let s = path;
    while unsafe { *path } != b'/' as c_char && unsafe { *path } != 0 {
        path = unsafe { path.add(1) };
    }
    let len = path as usize - s as usize;

    unsafe {
        if len >= DIRSIZ {
            copy_raw(name.cast::<u8>(), s.cast::<u8>(), DIRSIZ);
        } else {
            copy_raw(name.cast::<u8>(), s.cast::<u8>(), len);
            *name.add(len) = 0;
        }
    }

    while unsafe { *path } == b'/' as c_char {
        path = unsafe { path.add(1) };
    }

    path
}

unsafe fn namex(
    path: *const c_char,
    nameiparent: c_int,
    name: *mut c_char,
) -> Option<NonNull<Inode>> {
    let mut path = path;
    let mut ip = if unsafe { *path } == b'/' as c_char {
        unsafe { iget(ROOTDEV, ROOTINO) }
    } else {
        unsafe { idup((*myproc()).cwd) }
    };

    loop {
        path = unsafe { skipelem(path, name) };
        if path.is_null() {
            break;
        }

        let _ilock = InodeGuard::lock(ip);
        if unsafe { (*ip).type_ } != T_DIR {
            drop(_ilock);
            unsafe { iput(ip) };
            return None;
        }
        if unsafe { (*ip).nlink } == 0 {
            drop(_ilock);
            unsafe { iput(ip) };
            return None;
        }
        if nameiparent != 0 && unsafe { *path } == 0 {
            drop(_ilock);
            return NonNull::new(ip);
        }

        let Some(next) = (unsafe { dirlookup(ip, name, ptr::null_mut()) }) else {
            drop(_ilock);
            unsafe { iput(ip) };
            return None;
        };
        drop(_ilock);
        unsafe { iput(ip) };
        ip = next.as_ptr();
    }

    if nameiparent != 0 {
        unsafe { iput(ip) };
        return None;
    }

    NonNull::new(ip)
}

pub(crate) unsafe fn namei(path: *const c_char) -> Option<NonNull<Inode>> {
    let mut name = [0u8; DIRSIZ];
    unsafe { namex(path, 0, name.as_mut_ptr().cast::<c_char>()) }
}

pub(crate) unsafe fn nameiparent(path: *const c_char, name: *mut c_char) -> Option<NonNull<Inode>> {
    unsafe { namex(path, 1, name) }
}
