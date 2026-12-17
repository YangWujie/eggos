//! Boot-once global storage.

use core::cell::UnsafeCell;
use core::mem::MaybeUninit;
use core::sync::atomic::{AtomicU8, Ordering};

const UNINITIALIZED: u8 = 0;
const INITIALIZING: u8 = 1;
const INITIALIZED: u8 = 2;

/// A value initialized once during single-hart boot and read thereafter.
pub(crate) struct OnceInit<T> {
    state: AtomicU8,
    value: UnsafeCell<MaybeUninit<T>>,
}

// SAFETY: after initialization the value is immutable, and `get` returns only
// shared references, which requires `T: Sync` for cross-hart access.
unsafe impl<T: Sync> Sync for OnceInit<T> {}

impl<T> OnceInit<T> {
    pub(crate) const fn new() -> Self {
        Self {
            state: AtomicU8::new(UNINITIALIZED),
            value: UnsafeCell::new(MaybeUninit::uninit()),
        }
    }

    /// Initialize the value once.
    ///
    /// # Safety
    ///
    /// Must run during single-hart boot initialization before any hart can
    /// call [`OnceInit::get`]. Calling it concurrently or more than once is
    /// invalid.
    pub(crate) unsafe fn init(&self, value: T) {
        if self
            .state
            .compare_exchange(
                UNINITIALIZED,
                INITIALIZING,
                Ordering::Acquire,
                Ordering::Relaxed,
            )
            .is_err()
        {
            panic!("OnceInit: initialized twice");
        }

        // SAFETY: this call claimed the single initialization slot and the
        // caller guarantees no concurrent access before publication.
        unsafe { self.value.get().write(MaybeUninit::new(value)) };
        self.state.store(INITIALIZED, Ordering::Release);
    }

    /// Return a reference to the initialized value, panicking before init.
    pub(crate) fn get(&self) -> &T {
        if self.state.load(Ordering::Acquire) != INITIALIZED {
            panic!("OnceInit: read before initialization");
        }
        // SAFETY: the Acquire load observed publication after the write, and
        // the value is never mutated or dropped again.
        unsafe { (*self.value.get()).assume_init_ref() }
    }
}
