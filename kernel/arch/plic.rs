//! RISC-V Platform Level Interrupt Controller (PLIC) support.
//!
//! These helpers are called during single-hart boot or from the owning hart's
//! interrupt path with interrupts disabled; MMIO accesses use volatile `Mmio`.

#![warn(clippy::undocumented_unsafe_blocks)]

use core::ffi::c_int;

use crate::arch::mmio::Mmio;
use crate::param::{PLIC, UART0_IRQ, VIRTIO0_IRQ};
use crate::proc::process::cpuid;

const REGS: Mmio = Mmio::new(PLIC);
const UART0_IRQ_USIZE: usize = UART0_IRQ as usize;
const VIRTIO0_IRQ_USIZE: usize = VIRTIO0_IRQ as usize;

#[inline]
fn senable(hart: usize) -> usize {
    0x2080 + hart * 0x100
}

#[inline]
fn spriority(hart: usize) -> usize {
    0x201000 + hart * 0x2000
}

#[inline]
fn sclaim(hart: usize) -> usize {
    0x201004 + hart * 0x2000
}

pub(crate) unsafe fn plicinit() {
    REGS.write_u32(UART0_IRQ_USIZE * 4, 1);
    REGS.write_u32(VIRTIO0_IRQ_USIZE * 4, 1);
}

pub(crate) unsafe fn plicinithart() {
    // SAFETY: cpuid reads the current hart's tp register.
    let hart = unsafe { cpuid() } as usize;

    REGS.write_u32(
        senable(hart),
        (1u32 << UART0_IRQ_USIZE) | (1u32 << VIRTIO0_IRQ_USIZE),
    );
    REGS.write_u32(spriority(hart), 0);
}

pub(crate) unsafe fn plic_claim() -> c_int {
    // SAFETY: cpuid reads the current hart's tp register.
    let hart = unsafe { cpuid() } as usize;
    REGS.read_u32(sclaim(hart)) as c_int
}

pub(crate) unsafe fn plic_complete(irq: c_int) {
    // SAFETY: cpuid reads the current hart's tp register.
    let hart = unsafe { cpuid() } as usize;
    REGS.write_u32(sclaim(hart), irq as u32);
}
