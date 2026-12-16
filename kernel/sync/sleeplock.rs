//! Sleeping locks.

#![warn(clippy::undocumented_unsafe_blocks)]

use core::cell::UnsafeCell;
use core::ffi::c_int;
use core::marker::PhantomData;

use crate::proc::process::{myproc, wakeup};
use crate::sync::spinlock::SpinLock;
use crate::sync::wait::WaitChannel;

struct SleepState {
    locked: bool,
    pid: c_int,
}

/// A sleeping lock, optionally protecting a value.
///
/// The default `T = ()` keeps the existing embedded inode locks unchanged.
pub struct Sleeplock<T = ()> {
    state: SpinLock<SleepState>,
    // Retained for diagnostics; not read on the lock hot path.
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
    fn chan(&self) -> WaitChannel {
        WaitChannel::from_ref(self)
    }

    /// Acquire the lock and return a guard that releases it on drop.
    #[must_use = "the lock is released when the guard is dropped"]
    pub fn lock(&self) -> SleepGuard<'_, T> {
        // SAFETY: `SleepGuard` releases the lock exactly once on drop.
        unsafe { self.acquire_raw() };
        SleepGuard {
            lock: self,
            _not_send: PhantomData,
        }
    }

    /// Return a raw pointer to the protected data.
    ///
    /// The pointer does not by itself create a reference; callers must hold
    /// the lock (or otherwise prove exclusivity) before dereferencing it.
    /// Device DMA address computation uses it without materializing a
    /// reference to the data.
    pub(crate) fn data_ptr(&self) -> *mut T {
        self.data.get()
    }

    pub(crate) unsafe fn acquire_raw(&self) {
        let mut st = self.state.lock();
        while st.locked {
            st = st.sleep(self.chan());
        }
        st.locked = true;
        // SAFETY: called in the current process context while acquiring a
        // kernel sleeping lock.
        st.pid = unsafe { myproc() }.pid();
    }

    pub(crate) unsafe fn release_raw(&self) {
        let mut st = self.state.lock();
        st.locked = false;
        st.pid = 0;
        wakeup(self.chan());
    }

    pub(crate) unsafe fn is_holding(&self) -> bool {
        let st = self.state.lock();
        // SAFETY: called in current process context to compare lock ownership.
        st.locked && st.pid == unsafe { myproc() }.pid()
    }
}

/// Releases its `Sleeplock` when dropped and dereferences to the protected data.
pub struct SleepGuard<'a, T = ()> {
    lock: &'a Sleeplock<T>,
    _not_send: PhantomData<*mut ()>,
}

impl<T> SleepGuard<'_, T> {
    /// Return a raw pointer to the protected data; see [`Sleeplock::data_ptr`].
    pub(crate) fn data_ptr(&self) -> *mut T {
        self.lock.data_ptr()
    }
}

impl<T> core::ops::Deref for SleepGuard<'_, T> {
    type Target = T;

    fn deref(&self) -> &T {
        // SAFETY: the guard proves this sleeping lock is held and serializes
        // access to the UnsafeCell-protected data.
        unsafe { &*self.lock.data.get() }
    }
}

impl<T> core::ops::DerefMut for SleepGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        // SAFETY: the guard uniquely owns the held sleeping lock's protected
        // data for the duration of this mutable borrow.
        unsafe { &mut *self.lock.data.get() }
    }
}

impl<T> Drop for SleepGuard<'_, T> {
    fn drop(&mut self) {
        // SAFETY: every `SleepGuard` was created after `acquire_raw` and must
        // release exactly one acquisition.
        unsafe { self.lock.release_raw() };
    }
}
