//! Sleeping locks.
//!
//! As with spin locks, [`Sleeplock::lock`] and [`Sleeplock::try_lock`] return
//! an RAII guard that releases the lock when dropped. Their `#[must_use]`
//! attributes make the compiler warn if the guard is ignored: a bare
//! `sleeplock.lock();` would otherwise drop the temporary guard at the end of
//! the statement and release the lock immediately.
//!
//! Use the guard directly in an expression or bind it to a variable
//! (`let _guard = sleeplock.lock();`) to hold the lock until the end of its
//! scope or statement. Note that `let _ = sleeplock.lock();` uses the wildcard
//! pattern, does not bind a guard, and drops the value immediately.

use core::cell::UnsafeCell;
use core::marker::PhantomData;

use crate::proc::sched::{sleep, wakeup};
use crate::sync::spinlock::SpinLock;
use crate::sync::wait::WaitChannel;

/// State protected by a sleeping lock's spin lock.
///
/// Sleeping locks do not track an owner: release does not verify which process
/// acquired the lock.
struct SleepState {
    locked: bool,
    waiters: u32,
}

/// A sleeping lock protecting a value.
pub(crate) struct Sleeplock<T> {
    state: SpinLock<SleepState>,
    data: UnsafeCell<T>,
}

// SAFETY: `Sync` means `&Sleeplock<T>` may be shared across harts. Acquiring
// the lock yields exclusive `&mut T` access, so successive holders can read,
// mutate, replace, take, or drop the protected value. Ownership of `T` can
// therefore move between harts even though it stays at the same address, and
// `T: Send` is exactly the guarantee that such a transfer is sound.
//
// For example, protecting `Rc<Cell<u32>>` would be unsound: cloning the `Rc`
// while holding the lock, unlocking, and then dropping the local clone while
// another hart locks and clones the stored `Rc` races on the non-atomic
// reference count. A hypothetical `!Send + Sync` handle whose drop must run
// on its creating hart would likewise be invalid if another hart could
// replace or drop it through the lock.
//
// `T: Sync` is not required because the lock serializes all access: a holder
// can mutate a `Cell<u32>` through `&mut T`, while the guard is `!Sync`, so
// `&T` cannot be shared across harts when `T` is not `Sync`.
unsafe impl<T: Send> Sync for Sleeplock<T> {}

impl<T> Sleeplock<T> {
    /// Create a sleeping lock protecting `data`.
    pub(crate) const fn new_with(name: &'static [u8], data: T) -> Self {
        Self {
            state: SpinLock::new_with(
                name,
                SleepState {
                    locked: false,
                    waiters: 0,
                },
            ),
            data: UnsafeCell::new(data),
        }
    }

    #[inline]
    fn chan(&self) -> WaitChannel {
        WaitChannel::from_ref(self)
    }

    /// Acquire the lock and return a guard that releases it on drop.
    ///
    /// The `#[must_use]` attribute warns when the returned guard is discarded,
    /// since ignoring the guard also releases the lock immediately. Use the
    /// guard directly or bind it to a variable to keep the lock held.
    #[must_use = "the lock is released when the guard is dropped"]
    pub(crate) fn lock(&self) -> SleepGuard<'_, T> {
        self.acquire();
        SleepGuard {
            lock: self,
            _not_send: PhantomData,
        }
    }

    /// Try to acquire the lock without sleeping.
    ///
    /// Returns `None` immediately if the lock is already held. This is for
    /// paths that must inspect the protected data without ever sleeping
    /// while holding another (spin)lock.
    ///
    /// The `#[must_use]` attribute also warns when a successful `Some` guard
    /// is discarded, because that releases the lock immediately.
    #[must_use = "the lock is released when the guard is dropped"]
    pub(crate) fn try_lock(&self) -> Option<SleepGuard<'_, T>> {
        let mut st = self.state.lock();
        if st.locked {
            return None;
        }
        st.locked = true;
        Some(SleepGuard {
            lock: self,
            _not_send: PhantomData,
        })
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

    fn acquire(&self) {
        let mut st = self.state.lock();
        while st.locked {
            st.waiters += 1;
            st = sleep(self.chan(), st);
            st.waiters -= 1;
        }
        st.locked = true;
    }

    fn release(&self) {
        let mut st = self.state.lock();
        st.locked = false;
        if st.waiters > 0 {
            wakeup(self.chan());
        }
    }
}

/// Releases its `Sleeplock` when dropped and dereferences to the protected data.
pub(crate) struct SleepGuard<'a, T> {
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
        // Every `SleepGuard` was created by `lock`/`try_lock` and releases
        // exactly one acquisition here.
        self.lock.release();
    }
}
