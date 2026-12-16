//! Trap handling: user/kernel traps, timer ticks, and device interrupts.
//!
//! # Safety invariants
//!
//! These entry points are reached directly from `trampoline.S`/`kernelvec.S`
//! on the current hart with the trapframe and trap vector invariants expected
//! by the assembly trampoline. User traps run with the current process's
//! page table active and its trapframe mapped at `TRAPFRAME`; interrupt state
//! follows the xv6 trap protocol around each entry/return path.

use core::ptr;

use crate::arch::plic::{plic_claim, plic_complete};
use crate::arch::riscv::{
    intr_get, intr_off, intr_on, r_satp, r_scause, r_sepc, r_sstatus, r_stval, r_time, r_tp,
    w_sepc, w_sstatus, w_stimecmp, w_stvec, PGSIZE, SSTATUS_SPIE, SSTATUS_SPP,
};
use crate::arch::uart::uartintr;
use crate::dev::virtio_disk::virtio_disk_intr;
use crate::kprintln;
use crate::param::{TRAMPOLINE, UART0_IRQ, VIRTIO0_IRQ};
use crate::proc::process::{cpuid, exit, myproc, wakeup, yield_now};
use crate::sync::spinlock::SpinLock;
use crate::sync::wait::WaitChannel;
use crate::syscall::dispatch::syscall;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum DevIntr {
    None,
    Other,
    Timer,
}

pub(crate) static TICKS: SpinLock<u32> = SpinLock::new_with(b"time\0", 0);
static TICKS_CHAN: u8 = 0;

#[inline]
pub(crate) fn ticks_chan() -> WaitChannel {
    WaitChannel::from_ref(&TICKS_CHAN)
}

extern "C" {
    static trampoline: u8;
    static uservec: u8;

    fn kernelvec();
}

#[inline]
fn kernelvec_addr() -> u64 {
    kernelvec as *const () as u64
}

pub(crate) unsafe fn trapinithart() {
    // SAFETY: installs the kernel trap vector for the current hart during
    // boot/initialization.
    unsafe { w_stvec(kernelvec_addr()) };
}

pub(crate) unsafe extern "C" fn usertrap() -> u64 {
    // SAFETY: entered from user mode via the trampoline with SPP clear.
    if unsafe { r_sstatus() } & SSTATUS_SPP != 0 {
        panic!("usertrap: not from user mode");
    }

    // SAFETY: switch this hart from the user trampoline vector to kernelvec.
    unsafe { w_stvec(kernelvec_addr()) };

    let mut p = unsafe { myproc() };
    p.trapframe_mut().epc = unsafe { r_sepc() };

    let scause = unsafe { r_scause() };
    let mut which_dev = DevIntr::None;

    if scause == 8 {
        // System call.
        if p.killed() {
            unsafe { exit(-1) };
        }

        p.trapframe_mut().epc += 4;

        // An interrupt will change sepc, scause, and sstatus, so enable
        // interrupts only now that we are done with those registers.
        unsafe { intr_on() };

        unsafe { syscall() };
    } else {
        which_dev = unsafe { devintr() };
        if which_dev == DevIntr::None {
            if (scause == 15 || scause == 13)
                && unsafe { p.pagetable().vmfault(p.sz(), r_stval(), scause == 13) }.is_some()
            {
                // Lazily allocated page.
            } else {
                kprintln!(
                    "usertrap(): unexpected scause 0x{:x} pid={}",
                    scause,
                    p.pid()
                );
                kprintln!(
                    "            sepc=0x{:x} stval=0x{:x}",
                    unsafe { r_sepc() },
                    unsafe { r_stval() }
                );
                p.set_killed();
            }
        }
    }

    if p.killed() {
        unsafe { exit(-1) };
    }

    if which_dev == DevIntr::Timer {
        unsafe { yield_now() };
    }

    unsafe { prepare_return() };

    p.pagetable().make_satp()
}

pub(crate) unsafe fn prepare_return() {
    let mut p = unsafe { myproc() };
    let kstack = p.kstack();

    // SAFETY: return setup runs on the current hart with traps disabled.
    unsafe { intr_off() };

    let trampoline_addr = ptr::addr_of!(trampoline) as u64;
    let uservec_addr = ptr::addr_of!(uservec) as u64;
    let trampoline_uservec = TRAMPOLINE + (uservec_addr - trampoline_addr);
    // SAFETY: switch this hart to the user trampoline before `userret`.
    unsafe { w_stvec(trampoline_uservec) };

    let epc = {
        let trapframe = p.trapframe_mut();
        // SAFETY: CSR reads/writes affect only the current hart's state.
        trapframe.kernel_satp = unsafe { r_satp() };
        trapframe.kernel_sp = kstack + PGSIZE;
        trapframe.kernel_trap = usertrap as *const () as u64;
        trapframe.kernel_hartid = unsafe { r_tp() };
        trapframe.epc
    };

    let mut x = unsafe { r_sstatus() };
    x &= !SSTATUS_SPP;
    x |= SSTATUS_SPIE;
    // SAFETY: programming the current hart's sstatus/sepc for `userret`.
    unsafe {
        w_sstatus(x);
        w_sepc(epc);
    }
}

#[no_mangle]
pub(crate) unsafe extern "C" fn kerneltrap() {
    let sepc = unsafe { r_sepc() };
    let sstatus = unsafe { r_sstatus() };
    let scause = unsafe { r_scause() };

    if sstatus & SSTATUS_SPP == 0 {
        panic!("kerneltrap: not from supervisor mode");
    }
    if unsafe { intr_get() } {
        panic!("kerneltrap: interrupts enabled");
    }

    let which_dev = unsafe { devintr() };
    if which_dev == DevIntr::None {
        kprintln!(
            "scause=0x{:x} sepc=0x{:x} stval=0x{:x}",
            scause,
            unsafe { r_sepc() },
            unsafe { r_stval() }
        );
        panic!("kerneltrap");
    }

    if which_dev == DevIntr::Timer && !(unsafe { myproc() }).is_null() {
        unsafe { yield_now() };
    }

    unsafe {
        w_sepc(sepc);
        w_sstatus(sstatus);
    }
}

pub(crate) unsafe fn clockintr() {
    if unsafe { cpuid() } == 0 {
        let mut t = TICKS.lock();
        *t = t.wrapping_add(1);
        wakeup(ticks_chan());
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
            kprintln!("unexpected interrupt irq={}", irq);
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
