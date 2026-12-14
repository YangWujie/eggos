//! Sleeping locks.

use core::ffi::{c_int, c_void};
use core::ptr;

use crate::proc::{myproc, sleep, sleep_prepare, wakeup};
use crate::spinlock::{acquire, initlock, release, SpinLock};

/// Matches `struct sleeplock` in `kernel/sleeplock.h`.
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

const _: () = assert!(core::mem::size_of::<Sleeplock>() == 48);

#[no_mangle]
pub unsafe extern "C" fn initsleeplock(lk: *mut Sleeplock, name: *const u8) {
    unsafe {
        initlock(ptr::addr_of_mut!((*lk).lk), b"sleep lock\0".as_ptr());
        (*lk).name = name;
        (*lk).locked = 0;
        (*lk).pid = 0;
    }
}

#[no_mangle]
pub unsafe extern "C" fn acquiresleep(lk: *mut Sleeplock) {
    unsafe { acquire(ptr::addr_of_mut!((*lk).lk)) };
    while unsafe { (*lk).locked } != 0 {
        unsafe {
            sleep_prepare(lk.cast::<c_void>());
            release(ptr::addr_of_mut!((*lk).lk));
            sleep();
            acquire(ptr::addr_of_mut!((*lk).lk));
        }
    }
    unsafe {
        (*lk).locked = 1;
        (*lk).pid = (*myproc()).pid;
        release(ptr::addr_of_mut!((*lk).lk));
    }
}

#[no_mangle]
pub unsafe extern "C" fn releasesleep(lk: *mut Sleeplock) {
    unsafe {
        acquire(ptr::addr_of_mut!((*lk).lk));
        (*lk).locked = 0;
        (*lk).pid = 0;
        wakeup(lk.cast::<c_void>());
        release(ptr::addr_of_mut!((*lk).lk));
    }
}

#[no_mangle]
pub unsafe extern "C" fn holdingsleep(lk: *mut Sleeplock) -> c_int {
    unsafe {
        acquire(ptr::addr_of_mut!((*lk).lk));
        let r = ((*lk).locked != 0 && (*lk).pid == (*myproc()).pid) as c_int;
        release(ptr::addr_of_mut!((*lk).lk));
        r
    }
}
