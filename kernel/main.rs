//! Kernel entry after `start()`: initialize devices and enter the scheduler.

use core::sync::atomic::{AtomicBool, Ordering};

use crate::bio::binit;
use crate::console::consoleinit;
use crate::file::fileinit;
use crate::fs::iinit;
use crate::kalloc::kinit;
use crate::plic::{plicinit, plicinithart};
use crate::printk::{printk, printkinit};
use crate::proc::{cpuid, procinit, scheduler, userinit};
use crate::trap::{trapinit, trapinithart};
use crate::virtio_disk::virtio_disk_init;
use crate::vm::{kvminit, kvminithart};

static STARTED: AtomicBool = AtomicBool::new(false);

#[no_mangle]
pub unsafe extern "C" fn main() -> ! {
    if unsafe { cpuid() } == 0 {
        unsafe {
            consoleinit();
            printkinit();
            printk(b"\n\0".as_ptr());
            printk(b"xv6 kernel is booting\n\0".as_ptr());
            printk(b"\n\0".as_ptr());

            kinit();
            kvminit();
            kvminithart();
            procinit();
            trapinit();
            trapinithart();
            plicinit();
            plicinithart();
            binit();
            iinit();
            fileinit();
            virtio_disk_init();
            userinit();
        }

        STARTED.store(true, Ordering::Release);
    } else {
        while !STARTED.load(Ordering::Acquire) {
            core::hint::spin_loop();
        }

        unsafe {
            printk(b"hart %d starting\n\0".as_ptr(), cpuid());
            kvminithart();
            trapinithart();
            plicinithart();
        }
    }

    unsafe { scheduler() }
}
