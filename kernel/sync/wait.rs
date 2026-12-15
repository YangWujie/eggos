//! Opaque sleep/wakeup channel tokens.
//!
//! A `WaitChannel` only identifies waiters; its address is never dereferenced.
//! Tokens are stable for as long as the object or static they identify.

use core::ptr::NonNull;

/// An opaque token used to match sleeping processes with wakeups.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct WaitChannel {
    addr: usize,
}

impl WaitChannel {
    /// Create a channel token identified by the address of a borrowed value.
    #[inline]
    pub(crate) fn from_ref<T>(value: &T) -> Self {
        Self {
            addr: core::ptr::from_ref(value) as usize,
        }
    }

    /// Create a channel token from a non-null handle.
    #[inline]
    pub(crate) fn from_non_null<T>(ptr: NonNull<T>) -> Self {
        Self {
            addr: ptr.as_ptr() as usize,
        }
    }

    /// Create a channel token from an address expression.
    ///
    /// This is for embedded fields whose address is derived through a raw
    /// pointer; the pointer is only used as an identity, never dereferenced.
    #[inline]
    pub(crate) fn from_raw<T>(ptr: *const T) -> Self {
        let addr = ptr as usize;
        if addr == 0 {
            panic!("WaitChannel::from_raw: null pointer");
        }
        Self { addr }
    }
}
