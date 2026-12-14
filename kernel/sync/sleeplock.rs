//! Sleeping locks.

use core::cell::UnsafeCell;
use core::ffi::{c_char, c_int, c_void};
use core::marker::PhantomData;
use core::ptr;

use crate::proc::process::{myproc, sleep, sleep_prepare, wakeup};
use crate::sync::spinlock::{acquire, initlock, release, SpinLock};

/// A sleeping lock, optionally protecting a value.
///
/// The default `T = ()` keeps the embedded inode and buffer locks unchanged.
pub struct Sleeplock<T = ()> {
    locked: u32,
    lk: SpinLock,
    name: *const u8,
    pid: c_int,
    data: UnsafeCell<T>,
}

impl Sleeplock<()> {
    pub(crate) const fn new() -> Self {
        Self {
            locked: 0,
            lk: SpinLock::new(b"sleep lock\0"),
            name: ptr::null(),
            pid: 0,
            data: UnsafeCell::new(()),
        }
    }
}

impl<T> Sleeplock<T> {
    /// Create a sleeping lock protecting `data`.
    #[allow(dead_code)]
    pub(crate) const fn new_with(name: &'static [u8], data: T) -> Self {
        Self {
            locked: 0,
            lk: SpinLock::new(b"sleep lock\0"),
            name: name.as_ptr(),
            pid: 0,
            data: UnsafeCell::new(data),
        }
    }

    /// Acquire the lock and return a guard that releases it on drop.
    #[allow(dead_code)]
    #[must_use = "the lock is released when the guard is dropped"]
    pub fn lock(&self) -> SleepGuard<'_, T> {
        unsafe { acquiresleep(self as *const Sleeplock<T> as *mut Sleeplock<T>) };
        SleepGuard {
            lock: self,
            _not_send: PhantomData,
        }
    }
}

/// Releases its `Sleeplock` when dropped and dereferences to the protected data.
#[allow(dead_code)]
pub struct SleepGuard<'a, T = ()> {
    lock: &'a Sleeplock<T>,
    _not_send: PhantomData<*mut ()>,
}

impl<T> core::ops::Deref for SleepGuard<'_, T> {
    type Target = T;

    fn deref(&self) -> &T {
        unsafe { &*self.lock.data.get() }
    }
}

impl<T> core::ops::DerefMut for SleepGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        unsafe { &mut *self.lock.data.get() }
    }
}

impl<T> Drop for SleepGuard<'_, T> {
    fn drop(&mut self) {
        unsafe { releasesleep(self.lock as *const Sleeplock<T> as *mut Sleeplock<T>) };
    }
}

pub(crate) unsafe fn initsleeplock<T>(lk: *mut Sleeplock<T>, name: *const c_char) {
    unsafe {
        initlock(ptr::addr_of_mut!((*lk).lk), c"sleep lock".as_ptr());
        (*lk).name = name.cast::<u8>();
        (*lk).locked = 0;
        (*lk).pid = 0;
    }
}

pub(crate) unsafe fn acquiresleep<T>(lk: *mut Sleeplock<T>) {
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

pub(crate) unsafe fn releasesleep<T>(lk: *mut Sleeplock<T>) {
    unsafe {
        acquire(ptr::addr_of_mut!((*lk).lk));
        (*lk).locked = 0;
        (*lk).pid = 0;
        wakeup(lk.cast::<c_void>());
        release(ptr::addr_of_mut!((*lk).lk));
    }
}

pub(crate) unsafe fn holdingsleep<T>(lk: *mut Sleeplock<T>) -> bool {
    unsafe {
        acquire(ptr::addr_of_mut!((*lk).lk));
        let r = (*lk).locked != 0 && (*lk).pid == (*myproc()).pid;
        release(ptr::addr_of_mut!((*lk).lk));
        r
    }
}
