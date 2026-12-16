//! Trap handling: user/kernel traps, timer ticks, and device interrupts.
//!
//! # Safety invariants
//!
//! These entry points are reached directly from `trampoline.S`/`kernelvec.S`
//! on the current hart with the trapframe and trap vector invariants expected
//! by the assembly trampoline. User traps run with the current process's
//! page table active and its trapframe mapped at `TRAPFRAME`; interrupt state
//! follows the xv6 trap protocol around each entry/return path.

#![warn(clippy::undocumented_unsafe_blocks)]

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
use crate::proc::process::{cpuid, exit, myproc, try_myproc, wakeup, yield_now};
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

    // SAFETY: entering from a user trap with the current process active.
    let mut p = unsafe { myproc() };
    // SAFETY: CSR reads/writes affect only the current hart's trap state.
    p.trapframe_mut().epc = unsafe { r_sepc() };

    // SAFETY: trap cause CSR read on the current hart.
    let scause = unsafe { r_scause() };
    let mut which_dev = DevIntr::None;

    if scause == 8 {
        // System call.
        if p.killed() {
            // SAFETY: exit runs in current process context and never returns.
            unsafe { exit(-1) };
        }

        p.trapframe_mut().epc += 4;

        // An interrupt will change sepc, scause, and sstatus, so enable
        // interrupts only now that we are done with those registers.
        // SAFETY: trap-frame registers were saved before enabling interrupts.
        unsafe { intr_on() };

        // SAFETY: dispatch runs in user-trap context with interrupts enabled.
        unsafe { syscall() };
    } else {
        // SAFETY: device/timer interrupt handling runs on the current hart
        // with the current process's kernel stack active.
        which_dev = unsafe { devintr() };
        if which_dev == DevIntr::None {
            if (scause == 15 || scause == 13)
                // SAFETY: page-fault handling mutates the current process's
                // page table while handling its user trap.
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
                    // SAFETY: CSR reads of fault PC/address for diagnostics.
                    unsafe { r_sepc() },
                    // SAFETY: CSR read of fault virtual address for diagnostics.
                    unsafe { r_stval() }
                );
                p.set_killed();
            }
        }
    }

    if p.killed() {
        // SAFETY: exit runs in current process context and never returns.
        unsafe { exit(-1) };
    }

    if which_dev == DevIntr::Timer {
        // SAFETY: timer-driven yield runs in current process context.
        unsafe { yield_now() };
    }

    // SAFETY: prepares the current hart's trapframe/CSRs for user return.
    unsafe { prepare_return() };

    p.pagetable().make_satp()
}

pub(crate) unsafe fn prepare_return() {
    // SAFETY: called in current process trap context with its trapframe active.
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
        let (satp, hartid) = unsafe { (r_satp(), r_tp()) };
        trapframe.kernel_satp = satp;
        trapframe.kernel_sp = kstack + PGSIZE;
        trapframe.kernel_trap = usertrap as *const () as u64;
        trapframe.kernel_hartid = hartid;
        trapframe.epc
    };

    // SAFETY: CSR read of the current hart's status register.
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
    // SAFETY: entered from supervisor mode on the current hart with trap CSRs
    // holding this trap's saved state; reads affect only the current hart.
    let (sepc, sstatus, scause) = unsafe { (r_sepc(), r_sstatus(), r_scause()) };

    if sstatus & SSTATUS_SPP == 0 {
        panic!("kerneltrap: not from supervisor mode");
    }
    // SAFETY: CSR read of current interrupt-enable state.
    if unsafe { intr_get() } {
        panic!("kerneltrap: interrupts enabled");
    }

    // SAFETY: device/timer interrupt handling runs on the current hart.
    let which_dev = unsafe { devintr() };
    if which_dev == DevIntr::None {
        kprintln!(
            "scause=0x{:x} sepc=0x{:x} stval=0x{:x}",
            scause,
            // SAFETY: CSR read of fault PC/address for kernel diagnostic output.
            unsafe { r_sepc() },
            // SAFETY: CSR read of fault virtual address for diagnostics.
            unsafe { r_stval() }
        );
        panic!("kerneltrap");
    }

    // SAFETY: checking/current-process switch on timer interrupt in current
    // process context.
    if which_dev == DevIntr::Timer && unsafe { try_myproc() }.is_some() {
        // SAFETY: timer-driven yield runs in current process context.
        unsafe { yield_now() };
    }

    // SAFETY: restore the current hart's saved trap CSRs before returning.
    unsafe {
        w_sepc(sepc);
        w_sstatus(sstatus);
    }
}

pub(crate) unsafe fn clockintr() {
    // SAFETY: cpuid reads the current hart's tp register.
    if unsafe { cpuid() } == 0 {
        let mut t = TICKS.lock();
        *t = t.wrapping_add(1);
        wakeup(ticks_chan());
    }

    // SAFETY: programs the current hart's supervisor timer compare CSR.
    unsafe { w_stimecmp(r_time() + 1_000_000) };
}

pub(crate) unsafe fn devintr() -> DevIntr {
    // SAFETY: trap cause CSR read on the current hart.
    let scause = unsafe { r_scause() };

    if scause == 0x8000_0000_0000_0009 {
        // SAFETY: claim current interrupt from the PLIC for this hart.
        let irq = unsafe { plic_claim() };

        if irq == UART0_IRQ {
            // SAFETY: UART interrupt handler runs in current trap context.
            unsafe { uartintr() };
        } else if irq == VIRTIO0_IRQ {
            // SAFETY: VirtIO interrupt handler runs in current trap context.
            unsafe { virtio_disk_intr() };
        } else if irq != 0 {
            kprintln!("unexpected interrupt irq={}", irq);
        }

        if irq != 0 {
            // SAFETY: complete the previously claimed interrupt for this hart.
            unsafe { plic_complete(irq) };
        }

        DevIntr::Other
    } else if scause == 0x8000_0000_0000_0005 {
        // SAFETY: timer interrupt handling runs on the current hart.
        unsafe { clockintr() };
        DevIntr::Timer
    } else {
        DevIntr::None
    }
}
