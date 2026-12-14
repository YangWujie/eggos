//! Buffer cache.

use core::ffi::{c_char, c_int};
use core::ptr;

use crate::printk::panic;
use crate::spinlock::SpinLock;

const BSIZE: usize = 1024;
const NBUF: usize = 30;

#[repr(C)]
pub struct Sleeplock {
    locked: u32,
    lk: SpinLock,
    name: *const u8,
    pid: c_int,
}

impl Sleeplock {
    pub(crate) const fn new() -> Self {
        Self {
            locked: 0,
            lk: SpinLock::new(b"sleep lock\0"),
            name: ptr::null(),
            pid: 0,
        }
    }
}

#[repr(C)]
pub struct Buf {
    pub(crate) valid: c_int,
    pub(crate) disk: c_int,
    pub(crate) dev: u32,
    pub(crate) blockno: u32,
    pub(crate) lock: Sleeplock,
    pub(crate) refcnt: u32,
    pub(crate) prev: *mut Buf,
    pub(crate) next: *mut Buf,
    pub(crate) data: [u8; BSIZE],
}

impl Buf {
    const fn new() -> Self {
        Self {
            valid: 0,
            disk: 0,
            dev: 0,
            blockno: 0,
            lock: Sleeplock::new(),
            refcnt: 0,
            prev: ptr::null_mut(),
            next: ptr::null_mut(),
            data: [0; BSIZE],
        }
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

const _: () = assert!(core::mem::size_of::<Sleeplock>() == 48);
const _: () = assert!(core::mem::size_of::<Buf>() == 1112);

static mut BCACHE: Bcache = Bcache::new();

extern "C" {
    pub(crate) fn initsleeplock(lk: *mut Sleeplock, name: *const u8);
    pub(crate) fn acquiresleep(lk: *mut Sleeplock);
    pub(crate) fn releasesleep(lk: *mut Sleeplock);
    pub(crate) fn holdingsleep(lk: *mut Sleeplock) -> c_int;
    fn virtio_disk_rw(b: *mut Buf, write: c_int);
}

#[no_mangle]
pub unsafe extern "C" fn binit() {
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
            initsleeplock(ptr::addr_of_mut!((*b).lock), b"buffer\0".as_ptr());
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
            unsafe { acquiresleep(ptr::addr_of_mut!((*b).lock)) };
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
            unsafe { acquiresleep(ptr::addr_of_mut!((*b).lock)) };
            return b;
        }
        b = unsafe { (*b).prev };
    }

    drop(guard);
    unsafe { panic(b"bget: no buffers\0".as_ptr() as *const c_char) };
}

#[no_mangle]
pub unsafe extern "C" fn bread(dev: u32, blockno: u32) -> *mut Buf {
    let b = unsafe { bget(dev, blockno) };
    if unsafe { (*b).valid } == 0 {
        unsafe { virtio_disk_rw(b, 0) };
        unsafe { (*b).valid = 1 };
    }
    b
}

#[no_mangle]
pub unsafe extern "C" fn bwrite(b: *mut Buf) {
    if unsafe { holdingsleep(ptr::addr_of_mut!((*b).lock)) } == 0 {
        unsafe { panic(b"bwrite\0".as_ptr() as *const c_char) };
    }
    unsafe { virtio_disk_rw(b, 1) };
}

#[no_mangle]
pub unsafe extern "C" fn brelse(b: *mut Buf) {
    if unsafe { holdingsleep(ptr::addr_of_mut!((*b).lock)) } == 0 {
        unsafe { panic(b"brelse\0".as_ptr() as *const c_char) };
    }

    unsafe { releasesleep(ptr::addr_of_mut!((*b).lock)) };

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

#[no_mangle]
pub unsafe extern "C" fn bpin(b: *mut Buf) {
    let bc = ptr::addr_of_mut!(BCACHE);
    let _guard = unsafe { (*bc).lock.lock() };
    unsafe { (*b).refcnt += 1 };
}

#[no_mangle]
pub unsafe extern "C" fn bunpin(b: *mut Buf) {
    let bc = ptr::addr_of_mut!(BCACHE);
    let _guard = unsafe { (*bc).lock.lock() };
    unsafe { (*b).refcnt -= 1 };
}
