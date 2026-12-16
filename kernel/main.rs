//! Kernel entry after `start()`: initialize devices and enter the scheduler.

#![warn(clippy::undocumented_unsafe_blocks)]

use core::sync::atomic::{AtomicBool, Ordering};

use crate::arch::plic::{plicinit, plicinithart};
use crate::arch::trap::trapinithart;
use crate::dev::console::consoleinit;
use crate::dev::virtio_disk::virtio_disk_init;
use crate::fs::bio::binit;
use crate::kprintln;
use crate::mm::kalloc::kinit;
use crate::mm::vm::{kvminit, kvminithart};
use crate::proc::cpu::cpuid;
use crate::proc::process::{procinit, userinit};
use crate::proc::sched::scheduler;

static STARTED: AtomicBool = AtomicBool::new(false);

pub(crate) unsafe extern "C" fn main() -> ! {
    // SAFETY: cpuid reads the current hart's tp register.
    let hart = unsafe { cpuid() };

    if hart == 0 {
        // SAFETY: hart 0 performs the single-hart boot initialization sequence
        // before publishing STARTED to the other harts.
        unsafe {
            consoleinit();
        }
        kprintln!();
        kprintln!("xv6 kernel is booting");
        kprintln!();
        // SAFETY: continue single-hart subsystem initialization before the
        // scheduler starts and other harts are released.
        unsafe {
            kinit();
            kvminit();
            kvminithart();
            procinit();
            trapinithart();
            plicinit();
            plicinithart();
            binit();
            virtio_disk_init();
            userinit();
        }

        STARTED.store(true, Ordering::Release);
    } else {
        while !STARTED.load(Ordering::Acquire) {
            core::hint::spin_loop();
        }

        // SAFETY: cpuid reads the current hart's tp register.
        kprintln!("hart {} starting", unsafe { cpuid() });
        // SAFETY: each secondary hart installs its own page table, trap vector,
        // and PLIC enables after shared initialization is complete.
        unsafe {
            kvminithart();
            trapinithart();
            plicinithart();
        }
    }

    // SAFETY: entering the scheduler never returns; the current hart's trap
    // and page-table initialization above is complete.
    unsafe { scheduler() }
}
