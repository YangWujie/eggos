//! RISC-V Platform Level Interrupt Controller (PLIC) support.

use core::ffi::c_int;
use core::ptr::{read_volatile, write_volatile};

use crate::param::{PLIC, UART0_IRQ, VIRTIO0_IRQ};
use crate::proc::process::cpuid;

const UART0_IRQ_USIZE: usize = UART0_IRQ as usize;
const VIRTIO0_IRQ_USIZE: usize = VIRTIO0_IRQ as usize;

#[inline]
fn senable(hart: usize) -> usize {
    PLIC + 0x2080 + hart * 0x100
}

#[inline]
fn spriority(hart: usize) -> usize {
    PLIC + 0x201000 + hart * 0x2000
}

#[inline]
fn sclaim(hart: usize) -> usize {
    PLIC + 0x201004 + hart * 0x2000
}

#[no_mangle]
pub(crate) unsafe extern "C" fn plicinit() {
    unsafe {
        write_volatile((PLIC + UART0_IRQ_USIZE * 4) as *mut u32, 1);
        write_volatile((PLIC + VIRTIO0_IRQ_USIZE * 4) as *mut u32, 1);
    }
}

#[no_mangle]
pub(crate) unsafe extern "C" fn plicinithart() {
    let hart = unsafe { cpuid() } as usize;

    unsafe {
        write_volatile(
            senable(hart) as *mut u32,
            (1u32 << UART0_IRQ_USIZE) | (1u32 << VIRTIO0_IRQ_USIZE),
        );
        write_volatile(spriority(hart) as *mut u32, 0);
    }
}

#[no_mangle]
pub(crate) unsafe extern "C" fn plic_claim() -> c_int {
    let hart = unsafe { cpuid() } as usize;
    unsafe { read_volatile(sclaim(hart) as *const u32) as c_int }
}

#[no_mangle]
pub(crate) unsafe extern "C" fn plic_complete(irq: c_int) {
    let hart = unsafe { cpuid() } as usize;
    unsafe { write_volatile(sclaim(hart) as *mut u32, irq as u32) };
}
