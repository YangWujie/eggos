//! Mutual exclusion spin locks.

use core::cell::UnsafeCell;
use core::marker::PhantomData;
use core::sync::atomic::{AtomicU32, AtomicUsize, Ordering};

use crate::proc::process::{cpuid, pop_off, push_off, sleep, sleep_prepare};
use crate::sync::wait::WaitChannel;

/// A spin lock, optionally protecting a value.
///
/// The default `T = ()` keeps the existing embedded locks (for structs whose
/// fields are protected as a group) unchanged.
pub struct SpinLock<T = ()> {
    locked: AtomicU32,
    // Retained for diagnostics; not read on the lock hot path.
    #[allow(dead_code)]
    name: &'static [u8],
    owner: AtomicUsize,
    data: UnsafeCell<T>,
}

// SAFETY: access to `data` is serialized by the lock, and `T: Send` ensures
// transferring access to `data` across harts is sound.
unsafe impl<T: Send> Sync for SpinLock<T> {}

impl SpinLock<()> {
    /// Create a statically initialized lock without protected data.
    pub const fn new(name: &'static [u8]) -> Self {
        Self::new_with(name, ())
    }
}

impl<T> SpinLock<T> {
    /// Create a statically initialized lock protecting `data`.
    pub const fn new_with(name: &'static [u8], data: T) -> Self {
        Self {
            locked: AtomicU32::new(0),
            name,
            owner: AtomicUsize::new(0),
            data: UnsafeCell::new(data),
        }
    }

    /// Acquire the lock and return a guard that releases it on drop.
    #[must_use = "the lock is released when the guard is dropped"]
    pub fn lock(&self) -> SpinGuard<'_, T> {
        unsafe { self.acquire_raw() };
        SpinGuard {
            lock: self,
            _not_send: PhantomData,
        }
    }

    /// Acquire the lock without creating a guard (for lock transfers across `swtch`).
    pub(crate) unsafe fn acquire_raw(&self) {
        unsafe { push_off() };

        if unsafe { self.is_holding() } {
            panic!("acquire");
        }

        while self.locked.swap(1, Ordering::Acquire) != 0 {
            core::hint::spin_loop();
        }

        self.owner
            .store(unsafe { cpuid() } as usize + 1, Ordering::Relaxed);
    }

    /// Release a lock previously acquired with `acquire_raw`.
    pub(crate) unsafe fn release_raw(&self) {
        if !unsafe { self.is_holding() } {
            panic!("release");
        }

        self.owner.store(0, Ordering::Relaxed);
        self.locked.store(0, Ordering::Release);

        unsafe { pop_off() };
    }

    /// Check whether this CPU is holding the lock. Interrupts must be off.
    pub(crate) unsafe fn is_holding(&self) -> bool {
        self.locked.load(Ordering::Relaxed) != 0
            && self.owner.load(Ordering::Relaxed) == unsafe { cpuid() } as usize + 1
    }
}

/// Releases its `SpinLock` when dropped and dereferences to the protected data.
pub struct SpinGuard<'a, T = ()> {
    lock: &'a SpinLock<T>,
    _not_send: PhantomData<*mut ()>,
}

impl<T> SpinGuard<'_, T> {
    /// Atomically release the lock, sleep on `chan`, and re-acquire the lock.
    #[must_use = "the lock is re-acquired and released when the returned guard is dropped"]
    pub(crate) fn sleep(self, chan: WaitChannel) -> Self {
        let lock = self.lock;
        unsafe { sleep_prepare(chan) };
        drop(self);
        unsafe { sleep() };
        lock.lock()
    }
}

impl<T> core::ops::Deref for SpinGuard<'_, T> {
    type Target = T;

    fn deref(&self) -> &T {
        unsafe { &*self.lock.data.get() }
    }
}

impl<T> core::ops::DerefMut for SpinGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        unsafe { &mut *self.lock.data.get() }
    }
}

impl<T> Drop for SpinGuard<'_, T> {
    fn drop(&mut self) {
        unsafe { self.lock.release_raw() };
    }
}
