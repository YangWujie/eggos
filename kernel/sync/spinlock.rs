//! Mutual exclusion spin locks.

use core::cell::UnsafeCell;
use core::marker::PhantomData;
use core::sync::atomic::{AtomicU32, Ordering};

use crate::proc::cpu::{cpuid, pop_off, push_off};
use crate::proc::sched::{sleep, sleep_prepare};
use crate::string::cstr_as_str;
use crate::sync::wait::WaitChannel;

/// A spin lock, optionally protecting a value.
///
/// The default `T = ()` keeps the existing embedded locks (for structs whose
/// fields are protected as a group) unchanged.
pub(crate) struct SpinLock<T = ()> {
    /// `0` when unlocked, otherwise the owning hart's `cpuid() as u32 + 1`.
    owner: AtomicU32,
    name: &'static [u8],
    data: UnsafeCell<T>,
}

// SAFETY: access to `data` is serialized by the lock, and `T: Send` ensures
// transferring access to `data` across harts is sound.
unsafe impl<T: Send> Sync for SpinLock<T> {}

impl SpinLock<()> {
    /// Create a statically initialized lock without protected data.
    pub(crate) const fn new(name: &'static [u8]) -> Self {
        Self::new_with(name, ())
    }
}

impl<T> SpinLock<T> {
    /// Create a statically initialized lock protecting `data`.
    pub(crate) const fn new_with(name: &'static [u8], data: T) -> Self {
        Self {
            owner: AtomicU32::new(0),
            name,
            data: UnsafeCell::new(data),
        }
    }

    /// Acquire the lock and return a guard that releases it on drop.
    #[must_use = "the lock is released when the guard is dropped"]
    pub(crate) fn lock(&self) -> SpinGuard<'_, T> {
        // SAFETY: `SpinGuard` releases the lock exactly once on drop.
        unsafe { self.acquire_raw() };
        SpinGuard {
            lock: self,
            _not_send: PhantomData,
        }
    }

    /// Reconstruct a guard for a lock already owned by the current hart.
    ///
    /// This is for the scheduler's manual lock handoff across `swtch`.
    ///
    /// # Safety
    ///
    /// The current hart must already own this lock's acquisition, with
    /// interrupts disabled and no other guard for the lock alive. The
    /// acquisition's `push_off()` must still be active on this hart; dropping
    /// the returned guard releases that existing acquisition and balances its
    /// interrupt-disabling nesting.
    #[must_use = "the lock is released when the guard is dropped"]
    pub(crate) unsafe fn assume_locked(&self) -> SpinGuard<'_, T> {
        // SAFETY: the caller guarantees this hart owns the acquisition with
        // interrupts disabled, so the ownership check is valid.
        if !unsafe { self.is_holding() } {
            panic!("assume_locked: {} not held", cstr_as_str(self.name));
        }
        SpinGuard {
            lock: self,
            _not_send: PhantomData,
        }
    }

    /// Acquire the lock without creating a guard.
    ///
    /// Callers must pair this with `release_raw` on the same hart.
    unsafe fn acquire_raw(&self) {
        // SAFETY: disabling interrupts on the current hart is required before
        // spin-lock acquisition and balanced by release_raw.
        unsafe { push_off() };

        // SAFETY: interrupts are disabled on this hart for the ownership check.
        if unsafe { self.is_holding() } {
            panic!("acquire: {} already held", cstr_as_str(self.name));
        }

        // SAFETY: reads the current hart id while interrupts are disabled.
        let me = unsafe { cpuid() } as u32 + 1;
        loop {
            match self
                .owner
                .compare_exchange_weak(0, me, Ordering::Acquire, Ordering::Relaxed)
            {
                Ok(_) => break,
                Err(_) => core::hint::spin_loop(),
            }
        }
    }

    /// Release a lock previously acquired with `acquire_raw`.
    unsafe fn release_raw(&self) {
        // SAFETY: the caller holds a raw lock acquisition on this hart.
        if !unsafe { self.is_holding() } {
            panic!("release: {} not held", cstr_as_str(self.name));
        }

        self.owner.store(0, Ordering::Release);

        // SAFETY: balances the push_off() from acquire_raw on this hart.
        unsafe { pop_off() };
    }

    /// Check whether this CPU is holding the lock. Interrupts must be off.
    pub(crate) unsafe fn is_holding(&self) -> bool {
        // SAFETY: reads the current hart id; callers keep interrupts disabled.
        self.owner.load(Ordering::Relaxed) == unsafe { cpuid() } as u32 + 1
    }
}

/// Releases its `SpinLock` when dropped and dereferences to the protected data.
pub(crate) struct SpinGuard<'a, T = ()> {
    lock: &'a SpinLock<T>,
    _not_send: PhantomData<*mut ()>,
}

impl<T> SpinGuard<'_, T> {
    /// Give up this guard without releasing the lock, for handoff across `swtch`.
    ///
    /// The lock and its interrupt-disable nesting remain owned by the current
    /// hart; the receiving context must reconstruct a guard with
    /// [`SpinLock::assume_locked`] before accessing the protected data.
    pub(crate) fn disarm(self) {
        // SAFETY: this guard represents a live acquisition on the current
        // hart, so its ownership check runs with interrupts disabled.
        if !unsafe { self.lock.is_holding() } {
            panic!(
                "SpinGuard::disarm: {} not held",
                cstr_as_str(self.lock.name)
            );
        }
        core::mem::forget(self);
    }

    /// Atomically release the lock, sleep on `chan`, and re-acquire the lock.
    ///
    /// This is the single ambient sleep boundary: it resolves the current
    /// process from the hart's CPU state, so it must only be called from
    /// process context. No other spinlock may be held while calling it. The
    /// sleep registration and scheduler entry check these invariants and panic
    /// if they are violated. The call may return without sleeping if `chan`
    /// was cleared before scheduling, for example by a wakeup or signal.
    ///
    /// # Panics
    ///
    /// Panics if there is no current process or if sleeping would violate the
    /// scheduler's lock and interrupt invariants.
    #[must_use = "the lock is re-acquired and released when the returned guard is dropped"]
    pub(crate) fn sleep(self, chan: WaitChannel) -> Self {
        let lock = self.lock;
        // SAFETY: this guard keeps the lock held while registering the sleep
        // channel; dropping it releases the lock before `sleep()` runs.
        unsafe { sleep_prepare(chan) };
        drop(self);
        // SAFETY: the current process registered a wait channel above and
        // enters the scheduler until a matching wakeup or signal runs.
        unsafe { sleep() };
        lock.lock()
    }
}

impl<T> core::ops::Deref for SpinGuard<'_, T> {
    type Target = T;

    fn deref(&self) -> &T {
        // SAFETY: the guard proves this spin lock is held and serializes access
        // to the UnsafeCell-protected data.
        unsafe { &*self.lock.data.get() }
    }
}

impl<T> core::ops::DerefMut for SpinGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        // SAFETY: the guard uniquely owns the held spin lock's protected data
        // for the duration of this mutable borrow.
        unsafe { &mut *self.lock.data.get() }
    }
}

impl<T> Drop for SpinGuard<'_, T> {
    fn drop(&mut self) {
        // SAFETY: every `SpinGuard` represents one acquisition owned by this
        // hart, created by `lock` or reconstructed by `assume_locked`, and
        // must release exactly one acquisition here.
        unsafe { self.lock.release_raw() };
    }
}
