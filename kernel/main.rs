//! Kernel entry after `start()`: initialize devices and enter the scheduler.

use core::sync::atomic::{AtomicBool, Ordering};

use crate::arch::plic::{plicinit, plicinithart};
use crate::arch::trap::trapinithart;
use crate::dev::console::consoleinit;
use crate::dev::virtio_disk::virtio_disk_init;
use crate::fs::bio::binit;
use crate::kprintln;
use crate::mm::kalloc::kinit;
use crate::mm::vm::{kvminit, kvminithart};
use crate::proc::process::{cpuid, procinit, scheduler, userinit};

static STARTED: AtomicBool = AtomicBool::new(false);

pub(crate) unsafe extern "C" fn main() -> ! {
    let hart = unsafe { cpuid() };

    if hart == 0 {
        unsafe {
            consoleinit();
        }
        kprintln!();
        kprintln!("xv6 kernel is booting");
        kprintln!();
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

        kprintln!("hart {} starting", unsafe { cpuid() });
        unsafe {
            kvminithart();
            trapinithart();
            plicinithart();
        }
    }

    unsafe { scheduler() }
}
