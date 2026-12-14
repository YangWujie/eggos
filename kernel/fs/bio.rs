//! Buffer cache.

use core::cell::UnsafeCell;
use core::ffi::c_int;
use core::ptr;

use crate::dev::printk::panic;
use crate::dev::virtio_disk::virtio_disk_rw;
use crate::sync::sleeplock::{acquiresleep, holdingsleep, releasesleep, Sleeplock};
use crate::sync::spinlock::SpinLock;

const BSIZE: usize = 1024;
const NBUF: usize = 30;

/// 8-byte aligned sector buffer so on-disk struct casts (`Dinode`, `u32`,
/// `Logheader`) are always properly aligned regardless of `Buf` field layout.
#[repr(align(8))]
pub(crate) struct BlockData(pub(crate) [u8; BSIZE]);

pub struct Buf {
    pub(crate) valid: c_int,
    pub(crate) disk: c_int,
    pub(crate) dev: u32,
    pub(crate) blockno: u32,
    pub(crate) lock: Sleeplock,
    pub(crate) refcnt: u32,
    pub(crate) prev: *mut Buf,
    pub(crate) next: *mut Buf,
    pub(crate) data: UnsafeCell<BlockData>,
}

impl Buf {
    const fn new() -> Self {
        Self {
            valid: 0,
            disk: 0,
            dev: 0,
            blockno: 0,
            lock: Sleeplock::new(b"buffer\0"),
            refcnt: 0,
            prev: ptr::null_mut(),
            next: ptr::null_mut(),
            data: UnsafeCell::new(BlockData([0; BSIZE])),
        }
    }

    /// Raw pointer to the 8-byte-aligned block data buffer.
    #[inline]
    pub(crate) fn data_ptr(&self) -> *mut u8 {
        self.data.get().cast::<u8>()
    }
}

struct Bcache {
    lock: SpinLock,
    buf: [Buf; NBUF],
    head: Buf,
}

impl Bcache {
    const fn new() -> Self {
        Self {
            lock: SpinLock::new(b"bcache\0"),
            buf: [const { Buf::new() }; NBUF],
            head: Buf::new(),
        }
    }
}

static mut BCACHE: Bcache = Bcache::new();

#[no_mangle]
pub(crate) unsafe extern "C" fn binit() {
    let bc = ptr::addr_of_mut!(BCACHE);
    let head = unsafe { ptr::addr_of_mut!((*bc).head) };
    let bufs = unsafe { ptr::addr_of_mut!((*bc).buf).cast::<Buf>() };

    unsafe {
        (*head).prev = head;
        (*head).next = head;
    }

    let mut i = 0usize;
    while i < NBUF {
        let b = unsafe { bufs.add(i) };
        unsafe {
            (*b).next = (*head).next;
            (*b).prev = head;
            (*(*head).next).prev = b;
            (*head).next = b;
        }
        i += 1;
    }
}

unsafe fn bget(dev: u32, blockno: u32) -> *mut Buf {
    let bc = ptr::addr_of_mut!(BCACHE);
    let head = unsafe { ptr::addr_of_mut!((*bc).head) };
    let guard = unsafe { (*bc).lock.lock() };

    let mut b = unsafe { (*head).next };
    while b != head {
        if unsafe { (*b).dev == dev && (*b).blockno == blockno } {
            unsafe { (*b).refcnt += 1 };
            drop(guard);
            unsafe { acquiresleep(ptr::addr_of!((*b).lock)) };
            return b;
        }
        b = unsafe { (*b).next };
    }

    b = unsafe { (*head).prev };
    while b != head {
        if unsafe { (*b).refcnt == 0 } {
            unsafe {
                (*b).dev = dev;
                (*b).blockno = blockno;
                (*b).valid = 0;
                (*b).refcnt = 1;
            }
            drop(guard);
            unsafe { acquiresleep(ptr::addr_of!((*b).lock)) };
            return b;
        }
        b = unsafe { (*b).prev };
    }

    drop(guard);
    unsafe { panic(c"bget: no buffers".as_ptr()) };
}

/// A locked buffer returned by [`bread`].
///
/// Only exposes the sleeplock-protected block data (never `&mut Buf`), so
/// concurrent `bcache` metadata updates under `BCACHE.lock` never alias.
/// The buffer is released automatically when the guard is dropped.
#[must_use = "the buffer is released when the guard is dropped"]
pub(crate) struct BufGuard {
    b: *mut Buf,
}

impl BufGuard {
    pub(crate) fn as_ptr(&self) -> *mut Buf {
        self.b
    }

    /// Borrow the 8-byte-aligned block payload.
    #[inline]
    pub(crate) fn data(&self) -> &[u8; BSIZE] {
        unsafe { &(*(*self.b).data.get()).0 }
    }

    /// Mutably borrow the 8-byte-aligned block payload.
    #[inline]
    pub(crate) fn data_mut(&mut self) -> &mut [u8; BSIZE] {
        unsafe { &mut (*(*self.b).data.get()).0 }
    }
}

impl Drop for BufGuard {
    fn drop(&mut self) {
        unsafe { brelse(self.b) };
    }
}

pub(crate) fn bread(dev: u32, blockno: u32) -> BufGuard {
    let b = unsafe { bget(dev, blockno) };
    if unsafe { (*b).valid } == 0 {
        unsafe { virtio_disk_rw(b, 0) };
        unsafe { (*b).valid = 1 };
    }
    BufGuard { b }
}

pub(crate) unsafe fn bwrite(b: *mut Buf) {
    if !unsafe { holdingsleep(ptr::addr_of!((*b).lock)) } {
        unsafe { panic(c"bwrite".as_ptr()) };
    }
    unsafe { virtio_disk_rw(b, 1) };
}

pub(crate) unsafe fn brelse(b: *mut Buf) {
    if !unsafe { holdingsleep(ptr::addr_of!((*b).lock)) } {
        unsafe { panic(c"brelse".as_ptr()) };
    }

    unsafe { releasesleep(ptr::addr_of!((*b).lock)) };

    let bc = ptr::addr_of_mut!(BCACHE);
    let head = unsafe { ptr::addr_of_mut!((*bc).head) };
    let _guard = unsafe { (*bc).lock.lock() };

    unsafe {
        (*b).refcnt -= 1;
        if (*b).refcnt == 0 {
            (*(*b).next).prev = (*b).prev;
            (*(*b).prev).next = (*b).next;
            (*b).next = (*head).next;
            (*b).prev = head;
            (*(*head).next).prev = b;
            (*head).next = b;
        }
    }
}

pub(crate) unsafe fn bpin(b: *mut Buf) {
    let bc = ptr::addr_of_mut!(BCACHE);
    let _guard = unsafe { (*bc).lock.lock() };
    unsafe { (*b).refcnt += 1 };
}

pub(crate) unsafe fn bunpin(b: *mut Buf) {
    let bc = ptr::addr_of_mut!(BCACHE);
    let _guard = unsafe { (*bc).lock.lock() };
    unsafe { (*b).refcnt -= 1 };
}
