//! Sleeping locks.

use core::ffi::{c_char, c_int, c_void};
use core::ptr;

use crate::proc::{myproc, sleep, sleep_prepare, wakeup};
use crate::spinlock::{acquire, initlock, release, SpinLock};

/// Matches the xv6 `struct sleeplock` layout.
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
pub(crate) unsafe extern "C" fn initsleeplock(lk: *mut Sleeplock, name: *const c_char) {
    unsafe {
        initlock(ptr::addr_of_mut!((*lk).lk), c"sleep lock".as_ptr());
        (*lk).name = name.cast::<u8>();
        (*lk).locked = 0;
        (*lk).pid = 0;
    }
}

#[no_mangle]
pub(crate) unsafe extern "C" fn acquiresleep(lk: *mut Sleeplock) {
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
pub(crate) unsafe extern "C" fn releasesleep(lk: *mut Sleeplock) {
    unsafe {
        acquire(ptr::addr_of_mut!((*lk).lk));
        (*lk).locked = 0;
        (*lk).pid = 0;
        wakeup(lk.cast::<c_void>());
        release(ptr::addr_of_mut!((*lk).lk));
    }
}

#[no_mangle]
pub(crate) unsafe extern "C" fn holdingsleep(lk: *mut Sleeplock) -> c_int {
    unsafe {
        acquire(ptr::addr_of_mut!((*lk).lk));
        let r = ((*lk).locked != 0 && (*lk).pid == (*myproc()).pid) as c_int;
        release(ptr::addr_of_mut!((*lk).lk));
        r
    }
}
