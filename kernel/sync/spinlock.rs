//! Mutual exclusion spin locks.

use core::arch::asm;
use core::cell::UnsafeCell;
use core::marker::PhantomData;
use core::ptr;
use core::sync::atomic::{AtomicPtr, AtomicU32, Ordering};

use crate::dev::printk::panic;
use crate::proc::process::{mycpu, Cpu};

const SSTATUS_SIE: u64 = 1 << 1;

/// A spin lock, optionally protecting a value.
///
/// The default `T = ()` keeps the existing embedded locks (for structs whose
/// fields are protected as a group) unchanged.
pub struct SpinLock<T = ()> {
    locked: AtomicU32,
    #[allow(dead_code)]
    name: &'static [u8],
    cpu: AtomicPtr<Cpu>,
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
            cpu: AtomicPtr::new(ptr::null_mut()),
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
            unsafe { panic(c"acquire".as_ptr()) };
        }

        while self.locked.swap(1, Ordering::Acquire) != 0 {
            core::hint::spin_loop();
        }

        self.cpu.store(unsafe { mycpu() }, Ordering::Relaxed);
    }

    /// Release a lock previously acquired with `acquire_raw`.
    pub(crate) unsafe fn release_raw(&self) {
        if !unsafe { self.is_holding() } {
            unsafe { panic(c"release".as_ptr()) };
        }

        self.cpu.store(ptr::null_mut(), Ordering::Relaxed);
        self.locked.store(0, Ordering::Release);

        unsafe { pop_off() };
    }

    /// Check whether this CPU is holding the lock. Interrupts must be off.
    pub(crate) unsafe fn is_holding(&self) -> bool {
        self.locked.load(Ordering::Relaxed) != 0
            && self.cpu.load(Ordering::Relaxed) == unsafe { mycpu() }
    }
}

/// Releases its `SpinLock` when dropped and dereferences to the protected data.
pub struct SpinGuard<'a, T = ()> {
    lock: &'a SpinLock<T>,
    _not_send: PhantomData<*mut ()>,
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

#[inline(always)]
unsafe fn rc_sstatus(mask: u64) -> u64 {
    let old: u64;
    unsafe { asm!("csrrc {}, sstatus, {}", out(reg) old, in(reg) mask, options(nostack)) };
    old
}

#[inline(always)]
unsafe fn r_sstatus() -> u64 {
    let value: u64;
    unsafe { asm!("csrr {}, sstatus", out(reg) value, options(nostack)) };
    value
}

#[inline(always)]
unsafe fn intr_get() -> bool {
    (unsafe { r_sstatus() } & SSTATUS_SIE) != 0
}

#[inline(always)]
unsafe fn intr_on() {
    unsafe { asm!("csrs sstatus, {}", in(reg) SSTATUS_SIE, options(nostack)) };
}

/// Acquire the lock, spinning until it is available.
pub(crate) unsafe fn acquire<T>(lk: *const SpinLock<T>) {
    unsafe { (*lk).acquire_raw() };
}

/// Release the lock.
pub(crate) unsafe fn release<T>(lk: *const SpinLock<T>) {
    unsafe { (*lk).release_raw() };
}

/// Check whether this CPU is holding the lock.
///
/// Interrupts must be off.
pub(crate) unsafe fn holding<T>(lk: *const SpinLock<T>) -> bool {
    unsafe { (*lk).is_holding() }
}

/// Disable interrupts, tracking nested calls.
pub(crate) unsafe fn push_off() {
    let old = (unsafe { rc_sstatus(SSTATUS_SIE) } & SSTATUS_SIE) != 0;
    let cpu = unsafe { &mut *mycpu() };

    if cpu.noff == 0 {
        cpu.intena = old as i32;
    }
    cpu.noff += 1;
}

/// Re-enable interrupts when the outermost `push_off` is undone.
pub(crate) unsafe fn pop_off() {
    let cpu = unsafe { &mut *mycpu() };

    if unsafe { intr_get() } {
        unsafe { panic(c"pop_off - interruptible".as_ptr()) };
    }
    if cpu.noff < 1 {
        unsafe { panic(c"pop_off".as_ptr()) };
    }

    cpu.noff -= 1;
    if cpu.noff == 0 && cpu.intena != 0 {
        unsafe { intr_on() };
    }
}
