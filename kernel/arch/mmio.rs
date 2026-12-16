//! Small volatile memory-mapped I/O register wrapper shared by device drivers.

#![warn(clippy::undocumented_unsafe_blocks)]

use core::ptr::{read_volatile, write_volatile};

/// A fixed MMIO register base with volatile 8-bit/32-bit accessors.
#[derive(Clone, Copy)]
pub(crate) struct Mmio {
    base: usize,
}

impl Mmio {
    pub(crate) const fn new(base: usize) -> Self {
        Self { base }
    }

    #[inline]
    pub(crate) fn read_u8(&self, offset: usize) -> u8 {
        // SAFETY: `self.base` is a fixed device MMIO address and `offset` is
        // a driver-defined register offset for that device.
        unsafe { read_volatile((self.base + offset) as *const u8) }
    }

    #[inline]
    pub(crate) fn write_u8(&self, offset: usize, value: u8) {
        // SAFETY: `self.base` is a fixed device MMIO address and `offset` is
        // a driver-defined register offset for that device.
        unsafe { write_volatile((self.base + offset) as *mut u8, value) };
    }

    #[inline]
    pub(crate) fn read_u32(&self, offset: usize) -> u32 {
        // SAFETY: `self.base` is a fixed device MMIO address and `offset` is
        // a driver-defined register offset for that device.
        unsafe { read_volatile((self.base + offset) as *const u32) }
    }

    #[inline]
    pub(crate) fn write_u32(&self, offset: usize, value: u32) {
        // SAFETY: `self.base` is a fixed device MMIO address and `offset` is
        // a driver-defined register offset for that device.
        unsafe { write_volatile((self.base + offset) as *mut u32, value) };
    }
}
