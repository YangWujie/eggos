//! Trap handling: user/kernel traps, timer ticks, and device interrupts.

use core::arch::asm;
use core::ffi::{c_int, c_ulong, c_void};
use core::ptr;

use crate::arch::plic::{plic_claim, plic_complete};
use crate::arch::uart::uartintr;
use crate::dev::printk::{panic, printk};
use crate::dev::virtio_disk::virtio_disk_intr;
use crate::mm::vm::vmfault;
use crate::proc::process::{cpuid, kexit, killed, myproc, setkilled, wakeup, yield_cpu};
use crate::sync::spinlock::SpinLock;
use crate::syscall::dispatch::syscall;

const PGSIZE: u64 = 4096;
const MAXVA: u64 = 1 << 38;
const TRAMPOLINE: u64 = MAXVA - PGSIZE;

const SSTATUS_SPP: u64 = 1 << 8;
const SSTATUS_SPIE: u64 = 1 << 5;
const SSTATUS_SIE: u64 = 1 << 1;

const SATP_SV39: u64 = 8 << 60;

const UART0_IRQ: c_int = 10;
const VIRTIO0_IRQ: c_int = 1;

type PageTable = *mut u64;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum DevIntr {
    None,
    Other,
    Timer,
}

#[export_name = "tickslock"]
pub(crate) static TICKS_LOCK: SpinLock = SpinLock::new(b"time\0");

#[no_mangle]
pub static mut ticks: u32 = 0;

extern "C" {
    static trampoline: u8;
    static uservec: u8;

    fn kernelvec();
}

#[inline(always)]
unsafe fn r_sstatus() -> u64 {
    let x: u64;
    unsafe { asm!("csrr {}, sstatus", out(reg) x, options(nostack)) };
    x
}

#[inline(always)]
unsafe fn w_sstatus(x: u64) {
    unsafe { asm!("csrw sstatus, {}", in(reg) x, options(nostack)) };
}

#[inline(always)]
unsafe fn r_sepc() -> u64 {
    let x: u64;
    unsafe { asm!("csrr {}, sepc", out(reg) x, options(nostack)) };
    x
}

#[inline(always)]
unsafe fn w_sepc(x: u64) {
    unsafe { asm!("csrw sepc, {}", in(reg) x, options(nostack)) };
}

#[inline(always)]
unsafe fn r_scause() -> u64 {
    let x: u64;
    unsafe { asm!("csrr {}, scause", out(reg) x, options(nostack)) };
    x
}

#[inline(always)]
unsafe fn r_stval() -> u64 {
    let x: u64;
    unsafe { asm!("csrr {}, stval", out(reg) x, options(nostack)) };
    x
}

#[inline(always)]
unsafe fn r_satp() -> u64 {
    let x: u64;
    unsafe { asm!("csrr {}, satp", out(reg) x, options(nostack)) };
    x
}

#[inline(always)]
unsafe fn r_tp() -> u64 {
    let x: u64;
    unsafe { asm!("mv {}, tp", out(reg) x, options(nostack)) };
    x
}

#[inline(always)]
unsafe fn r_time() -> u64 {
    let x: u64;
    unsafe { asm!("csrr {}, time", out(reg) x, options(nostack)) };
    x
}

#[inline(always)]
unsafe fn w_stimecmp(x: u64) {
    unsafe { asm!("csrw 0x14d, {}", in(reg) x, options(nostack)) };
}

#[inline(always)]
unsafe fn w_stvec(x: u64) {
    unsafe { asm!("csrw stvec, {}", in(reg) x, options(nostack)) };
}

#[inline(always)]
unsafe fn intr_on() {
    unsafe { asm!("csrs sstatus, {}", in(reg) SSTATUS_SIE, options(nostack)) };
}

#[inline(always)]
unsafe fn intr_off() {
    unsafe { asm!("csrc sstatus, {}", in(reg) SSTATUS_SIE, options(nostack)) };
}

#[inline(always)]
unsafe fn intr_get() -> bool {
    unsafe { r_sstatus() & SSTATUS_SIE != 0 }
}

#[inline]
fn make_satp(pagetable: PageTable) -> u64 {
    SATP_SV39 | ((pagetable as u64) >> 12)
}

#[inline]
fn kernelvec_addr() -> u64 {
    kernelvec as *const () as u64
}

#[no_mangle]
pub(crate) unsafe extern "C" fn trapinit() {
    // TICKS_LOCK is statically initialized.
}

#[no_mangle]
pub(crate) unsafe extern "C" fn trapinithart() {
    unsafe { w_stvec(kernelvec_addr()) };
}

#[no_mangle]
pub(crate) unsafe extern "C" fn usertrap() -> u64 {
    if unsafe { r_sstatus() } & SSTATUS_SPP != 0 {
        unsafe { panic(c"usertrap: not from user mode".as_ptr()) };
    }

    unsafe { w_stvec(kernelvec_addr()) };

    let p = unsafe { myproc() };
    let trapframe = unsafe { (*p).trapframe };

    unsafe { (*trapframe).epc = r_sepc() };

    let scause = unsafe { r_scause() };
    let mut which_dev = DevIntr::None;

    if scause == 8 {
        // System call.
        if unsafe { killed(p) } {
            unsafe { kexit(-1) };
        }

        unsafe { (*trapframe).epc += 4 };

        // An interrupt will change sepc, scause, and sstatus, so enable
        // interrupts only now that we are done with those registers.
        unsafe { intr_on() };

        unsafe { syscall() };
    } else {
        which_dev = unsafe { devintr() };
        if which_dev == DevIntr::None {
            if (scause == 15 || scause == 13)
                && unsafe {
                    vmfault(
                        (*p).pagetable,
                        (*p).sz,
                        r_stval(),
                        if scause == 13 { 1 } else { 0 },
                    )
                }
                .is_some()
            {
                // Lazily allocated page.
            } else {
                unsafe {
                    printk(
                        c"usertrap(): unexpected scause 0x%lx pid=%d\n".as_ptr(),
                        scause as c_ulong,
                        (*p).pid,
                    );
                    printk(
                        c"            sepc=0x%lx stval=0x%lx\n".as_ptr(),
                        r_sepc() as c_ulong,
                        r_stval() as c_ulong,
                    );
                }
                unsafe { setkilled(p) };
            }
        }
    }

    if unsafe { killed(p) } {
        unsafe { kexit(-1) };
    }

    if which_dev == DevIntr::Timer {
        unsafe { yield_cpu() };
    }

    unsafe { prepare_return() };

    make_satp(unsafe { (*p).pagetable })
}

#[no_mangle]
pub(crate) unsafe extern "C" fn prepare_return() {
    let p = unsafe { myproc() };
    let trapframe = unsafe { (*p).trapframe };

    unsafe { intr_off() };

    let trampoline_addr = ptr::addr_of!(trampoline) as u64;
    let uservec_addr = ptr::addr_of!(uservec) as u64;
    let trampoline_uservec = TRAMPOLINE + (uservec_addr - trampoline_addr);
    unsafe { w_stvec(trampoline_uservec) };

    unsafe {
        (*trapframe).kernel_satp = r_satp();
        (*trapframe).kernel_sp = (*p).kstack + PGSIZE;
        (*trapframe).kernel_trap = usertrap as *const () as u64;
        (*trapframe).kernel_hartid = r_tp();
    }

    let mut x = unsafe { r_sstatus() };
    x &= !SSTATUS_SPP;
    x |= SSTATUS_SPIE;
    unsafe {
        w_sstatus(x);
        w_sepc((*trapframe).epc);
    }
}

#[no_mangle]
pub(crate) unsafe extern "C" fn kerneltrap() {
    let sepc = unsafe { r_sepc() };
    let sstatus = unsafe { r_sstatus() };
    let scause = unsafe { r_scause() };

    if sstatus & SSTATUS_SPP == 0 {
        unsafe { panic(c"kerneltrap: not from supervisor mode".as_ptr()) };
    }
    if unsafe { intr_get() } {
        unsafe { panic(c"kerneltrap: interrupts enabled".as_ptr()) };
    }

    let which_dev = unsafe { devintr() };
    if which_dev == DevIntr::None {
        unsafe {
            printk(
                c"scause=0x%lx sepc=0x%lx stval=0x%lx\n".as_ptr(),
                scause as c_ulong,
                r_sepc() as c_ulong,
                r_stval() as c_ulong,
            );
            panic(c"kerneltrap".as_ptr());
        }
    }

    if which_dev == DevIntr::Timer && !unsafe { myproc() }.is_null() {
        unsafe { yield_cpu() };
    }

    unsafe {
        w_sepc(sepc);
        w_sstatus(sstatus);
    }
}

#[no_mangle]
pub(crate) unsafe extern "C" fn clockintr() {
    if unsafe { cpuid() } == 0 {
        let _guard = TICKS_LOCK.lock();
        unsafe {
            let t = ptr::read_volatile(ptr::addr_of!(ticks));
            ptr::write_volatile(ptr::addr_of_mut!(ticks), t.wrapping_add(1));
            wakeup(ptr::addr_of_mut!(ticks).cast::<c_void>());
        }
    }

    unsafe { w_stimecmp(r_time() + 1_000_000) };
}

pub(crate) unsafe fn devintr() -> DevIntr {
    let scause = unsafe { r_scause() };

    if scause == 0x8000_0000_0000_0009 {
        let irq = unsafe { plic_claim() };

        if irq == UART0_IRQ {
            unsafe { uartintr() };
        } else if irq == VIRTIO0_IRQ {
            unsafe { virtio_disk_intr() };
        } else if irq != 0 {
            unsafe {
                printk(c"unexpected interrupt irq=%d\n".as_ptr(), irq);
            }
        }

        if irq != 0 {
            unsafe { plic_complete(irq) };
        }

        DevIntr::Other
    } else if scause == 0x8000_0000_0000_0005 {
        unsafe { clockintr() };
        DevIntr::Timer
    } else {
        DevIntr::None
    }
}
