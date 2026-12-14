//! Mutual exclusion spin locks.
//!
//! The C-visible layout and functions are preserved so the remaining C kernel
//! code can keep using `struct spinlock`, `acquire`, `release`, and friends.

use core::arch::asm;
use core::marker::PhantomData;
use core::ptr;
use core::sync::atomic::{AtomicU32, Ordering};

const SSTATUS_SIE: u64 = 1 << 1;

/// Matches `struct cpu` in `kernel/proc.h`.
///
/// The context array is only present to preserve the C layout; this module
/// only reads `noff` and `intena`.
#[repr(C)]
#[allow(dead_code)]
struct Cpu {
    proc: *mut u8,
    context: [u64; 14],
    noff: i32,
    intena: i32,
}

/// Matches `struct spinlock` in `kernel/spinlock.h`.
#[repr(C)]
#[allow(dead_code)]
pub struct SpinLock {
    locked: AtomicU32,
    name: *const u8,
    cpu: *mut Cpu,
}

const _: () = assert!(core::mem::size_of::<SpinLock>() == 24);
const _: () = assert!(core::mem::align_of::<SpinLock>() == 8);
const _: () = assert!(core::mem::size_of::<Cpu>() == 128);

// SAFETY: `SpinLock` is only mutated through its atomic field or while held;
// the raw pointers are immutable metadata after initialization.
unsafe impl Sync for SpinLock {}

impl SpinLock {
    /// Create a statically initialized lock.
    pub const fn new(name: &'static [u8]) -> Self {
        Self {
            locked: AtomicU32::new(0),
            name: name.as_ptr(),
            cpu: ptr::null_mut(),
        }
    }

    /// Acquire the lock and return a guard that releases it on drop.
    #[must_use = "the lock is released when the guard is dropped"]
    pub fn lock(&self) -> SpinGuard<'_> {
        unsafe { acquire(self as *const SpinLock as *mut SpinLock) };
        SpinGuard {
            lock: self,
            _not_send: PhantomData,
        }
    }
}

/// Releases its `SpinLock` when dropped.
pub struct SpinGuard<'a> {
    lock: &'a SpinLock,
    _not_send: PhantomData<*mut ()>,
}

impl Drop for SpinGuard<'_> {
    fn drop(&mut self) {
        unsafe { release(self.lock as *const SpinLock as *mut SpinLock) };
    }
}

extern "C" {
    fn mycpu() -> *mut Cpu;

    #[link_name = "panic"]
    fn c_panic(msg: *const u8) -> !;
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

#[no_mangle]
pub unsafe extern "C" fn initlock(lk: *mut SpinLock, name: *const u8) {
    let lk = unsafe { &mut *lk };
    lk.name = name;
    lk.locked.store(0, Ordering::Relaxed);
    lk.cpu = ptr::null_mut();
}

/// Acquire the lock, spinning until it is available.
#[no_mangle]
pub unsafe extern "C" fn acquire(lk: *mut SpinLock) {
    unsafe { push_off() };

    if unsafe { holding(lk) } != 0 {
        unsafe { c_panic(b"acquire\0".as_ptr()) };
    }

    let lk_ref = unsafe { &*lk };
    while lk_ref.locked.swap(1, Ordering::Acquire) != 0 {
        core::hint::spin_loop();
    }

    unsafe { (*lk).cpu = mycpu() };
}

/// Release the lock.
#[no_mangle]
pub unsafe extern "C" fn release(lk: *mut SpinLock) {
    if unsafe { holding(lk) } == 0 {
        unsafe { c_panic(b"release\0".as_ptr()) };
    }

    unsafe { (*lk).cpu = ptr::null_mut() };
    unsafe { (*lk).locked.store(0, Ordering::Release) };

    unsafe { pop_off() };
}

/// Check whether this CPU is holding the lock.
///
/// Interrupts must be off.
#[no_mangle]
pub unsafe extern "C" fn holding(lk: *mut SpinLock) -> i32 {
    let lk = unsafe { &*lk };
    (lk.locked.load(Ordering::Relaxed) != 0 && lk.cpu == unsafe { mycpu() }) as i32
}

/// Disable interrupts, tracking nested calls.
#[no_mangle]
pub unsafe extern "C" fn push_off() {
    let old = (unsafe { rc_sstatus(SSTATUS_SIE) } & SSTATUS_SIE) != 0;
    let cpu = unsafe { &mut *mycpu() };

    if cpu.noff == 0 {
        cpu.intena = old as i32;
    }
    cpu.noff += 1;
}

/// Re-enable interrupts when the outermost `push_off` is undone.
#[no_mangle]
pub unsafe extern "C" fn pop_off() {
    let cpu = unsafe { &mut *mycpu() };

    if unsafe { intr_get() } {
        unsafe { c_panic(b"pop_off - interruptible\0".as_ptr()) };
    }
    if cpu.noff < 1 {
        unsafe { c_panic(b"pop_off\0".as_ptr()) };
    }

    cpu.noff -= 1;
    if cpu.noff == 0 && cpu.intena != 0 {
        unsafe { intr_on() };
    }
}
