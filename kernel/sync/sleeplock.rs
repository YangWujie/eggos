//! Sleeping locks.

use core::cell::UnsafeCell;
use core::ffi::{c_int, c_void};
use core::marker::PhantomData;

use crate::proc::process::{myproc, sleep, sleep_prepare, wakeup};
use crate::sync::spinlock::SpinLock;

struct SleepState {
    locked: bool,
    pid: c_int,
}

/// A sleeping lock, optionally protecting a value.
///
/// The default `T = ()` keeps the existing embedded inode locks unchanged.
pub struct Sleeplock<T = ()> {
    state: SpinLock<SleepState>,
    #[allow(dead_code)]
    name: &'static [u8],
    data: UnsafeCell<T>,
}

// SAFETY: access to `data` is serialized by the sleeping lock, and `T: Send`
// ensures transferring access to `data` across processes/harts is sound.
unsafe impl<T: Send> Sync for Sleeplock<T> {}

impl Sleeplock<()> {
    pub(crate) const fn new(name: &'static [u8]) -> Self {
        Self::new_with(name, ())
    }
}

impl<T> Sleeplock<T> {
    /// Create a sleeping lock protecting `data`.
    pub(crate) const fn new_with(name: &'static [u8], data: T) -> Self {
        Self {
            state: SpinLock::new_with(
                b"sleep lock\0",
                SleepState {
                    locked: false,
                    pid: 0,
                },
            ),
            name,
            data: UnsafeCell::new(data),
        }
    }

    #[inline]
    fn chan(&self) -> *mut c_void {
        self as *const Self as *mut c_void
    }

    /// Acquire the lock and return a guard that releases it on drop.
    #[allow(dead_code)]
    #[must_use = "the lock is released when the guard is dropped"]
    pub fn lock(&self) -> SleepGuard<'_, T> {
        unsafe { self.acquire_raw() };
        SleepGuard {
            lock: self,
            _not_send: PhantomData,
        }
    }

    pub(crate) unsafe fn acquire_raw(&self) {
        let mut st = self.state.lock();
        while st.locked {
            unsafe { sleep_prepare(self.chan()) };
            drop(st);
            unsafe { sleep() };
            st = self.state.lock();
        }
        st.locked = true;
        st.pid = unsafe { (*myproc()).pid };
    }

    pub(crate) unsafe fn release_raw(&self) {
        let mut st = self.state.lock();
        st.locked = false;
        st.pid = 0;
        unsafe { wakeup(self.chan()) };
    }

    pub(crate) unsafe fn is_holding(&self) -> bool {
        let st = self.state.lock();
        st.locked && st.pid == unsafe { (*myproc()).pid }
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
        unsafe { self.lock.release_raw() };
    }
}

pub(crate) unsafe fn acquiresleep<T>(lk: *const Sleeplock<T>) {
    unsafe { (*lk).acquire_raw() };
}

pub(crate) unsafe fn releasesleep<T>(lk: *const Sleeplock<T>) {
    unsafe { (*lk).release_raw() };
}

pub(crate) unsafe fn holdingsleep<T>(lk: *const Sleeplock<T>) -> bool {
    unsafe { (*lk).is_holding() }
}
