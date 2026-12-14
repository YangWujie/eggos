//! Trap handling: user/kernel traps, timer ticks, and device interrupts.

use core::arch::asm;
use core::ffi::{c_char, c_int, c_ulong, c_void};
use core::ptr;

use crate::printk::{panic, printk};
use crate::spinlock::SpinLock;
use crate::uart::uartintr;
use crate::vm::vmfault;

const PGSIZE: u64 = 4096;
const MAXVA: u64 = 1 << 38;
const TRAMPOLINE: u64 = MAXVA - PGSIZE;

const SSTATUS_SPP: u64 = 1 << 8;
const SSTATUS_SPIE: u64 = 1 << 5;
const SSTATUS_SIE: u64 = 1 << 1;

const SATP_SV39: u64 = 8 << 60;

const UART0_IRQ: c_int = 10;
const VIRTIO0_IRQ: c_int = 1;

const NOFILE: usize = 16;

type PageTable = *mut u64;

#[repr(C)]
#[allow(dead_code)]
struct Trapframe {
    kernel_satp: u64,
    kernel_sp: u64,
    kernel_trap: u64,
    epc: u64,
    kernel_hartid: u64,
    regs: [u64; 31],
}

#[repr(C)]
#[allow(dead_code)]
struct Proc {
    lock: SpinLock,
    state: c_int,
    chan: *mut c_void,
    killed: c_int,
    xstate: c_int,
    pid: c_int,
    parent: *mut Proc,
    kstack: u64,
    sz: u64,
    pagetable: PageTable,
    trapframe: *mut Trapframe,
    context: [u64; 14],
    ofile: [*mut c_void; NOFILE],
    cwd: *mut c_void,
    name: [u8; 16],
}

const _: () = assert!(core::mem::size_of::<Trapframe>() == 288);
const _: () = assert!(core::mem::size_of::<Proc>() == 360);

#[export_name = "tickslock"]
pub(crate) static TICKS_LOCK: SpinLock = SpinLock::new(b"time\0");

#[no_mangle]
pub static mut ticks: u32 = 0;

extern "C" {
    static trampoline: u8;
    static uservec: u8;

    fn kernelvec();

    fn myproc() -> *mut c_void;
    fn cpuid() -> c_int;
    fn killed(p: *mut c_void) -> c_int;
    fn setkilled(p: *mut c_void);
    fn kexit(status: c_int) -> !;
    fn syscall();
    fn wakeup(chan: *mut c_void);
    fn plic_claim() -> c_int;
    fn plic_complete(irq: c_int);
    fn virtio_disk_intr();
}

// `yield` is a Rust keyword; give the C symbol a usable Rust name.
extern "C" {
    #[link_name = "yield"]
    fn yield_c();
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
pub unsafe extern "C" fn trapinit() {
    // TICKS_LOCK is statically initialized.
}

#[no_mangle]
pub unsafe extern "C" fn trapinithart() {
    unsafe { w_stvec(kernelvec_addr()) };
}

#[no_mangle]
pub unsafe extern "C" fn usertrap() -> u64 {
    if unsafe { r_sstatus() } & SSTATUS_SPP != 0 {
        unsafe { panic(b"usertrap: not from user mode\0".as_ptr() as *const c_char) };
    }

    unsafe { w_stvec(kernelvec_addr()) };

    let p = unsafe { myproc() }.cast::<Proc>();
    let trapframe = unsafe { (*p).trapframe };

    unsafe { (*trapframe).epc = r_sepc() };

    let scause = unsafe { r_scause() };
    let mut which_dev = 0;

    if scause == 8 {
        // System call.
        if unsafe { killed(p.cast::<c_void>()) } != 0 {
            unsafe { kexit(-1) };
        }

        unsafe { (*trapframe).epc += 4 };

        // An interrupt will change sepc, scause, and sstatus, so enable
        // interrupts only now that we are done with those registers.
        unsafe { intr_on() };

        unsafe { syscall() };
    } else if {
        which_dev = unsafe { devintr() };
        which_dev != 0
    } {
        // Handled by a device.
    } else if (scause == 15 || scause == 13)
        && unsafe {
            vmfault(
                (*p).pagetable,
                (*p).sz,
                r_stval(),
                if scause == 13 { 1 } else { 0 },
            )
        } != 0
    {
        // Lazily allocated page.
    } else {
        unsafe {
            printk(
                b"usertrap(): unexpected scause 0x%lx pid=%d\n\0".as_ptr(),
                scause as c_ulong,
                (*p).pid,
            );
            printk(
                b"            sepc=0x%lx stval=0x%lx\n\0".as_ptr(),
                r_sepc() as c_ulong,
                r_stval() as c_ulong,
            );
        }
        unsafe { setkilled(p.cast::<c_void>()) };
    }

    if unsafe { killed(p.cast::<c_void>()) } != 0 {
        unsafe { kexit(-1) };
    }

    if which_dev == 2 {
        unsafe { yield_c() };
    }

    unsafe { prepare_return() };

    make_satp(unsafe { (*p).pagetable })
}

#[no_mangle]
pub unsafe extern "C" fn prepare_return() {
    let p = unsafe { myproc() }.cast::<Proc>();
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
pub unsafe extern "C" fn kerneltrap() {
    let which_dev;
    let sepc = unsafe { r_sepc() };
    let sstatus = unsafe { r_sstatus() };
    let scause = unsafe { r_scause() };

    if sstatus & SSTATUS_SPP == 0 {
        unsafe { panic(b"kerneltrap: not from supervisor mode\0".as_ptr() as *const c_char) };
    }
    if unsafe { intr_get() } {
        unsafe { panic(b"kerneltrap: interrupts enabled\0".as_ptr() as *const c_char) };
    }

    which_dev = unsafe { devintr() };
    if which_dev == 0 {
        unsafe {
            printk(
                b"scause=0x%lx sepc=0x%lx stval=0x%lx\n\0".as_ptr(),
                scause as c_ulong,
                r_sepc() as c_ulong,
                r_stval() as c_ulong,
            );
            panic(b"kerneltrap\0".as_ptr() as *const c_char);
        }
    }

    if which_dev == 2 && !unsafe { myproc() }.is_null() {
        unsafe { yield_c() };
    }

    unsafe {
        w_sepc(sepc);
        w_sstatus(sstatus);
    }
}

#[no_mangle]
pub unsafe extern "C" fn clockintr() {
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

#[no_mangle]
pub unsafe extern "C" fn devintr() -> c_int {
    let scause = unsafe { r_scause() };

    if scause == 0x8000_0000_0000_0009 {
        let irq = unsafe { plic_claim() };

        if irq == UART0_IRQ {
            unsafe { uartintr() };
        } else if irq == VIRTIO0_IRQ {
            unsafe { virtio_disk_intr() };
        } else if irq != 0 {
            unsafe {
                printk(b"unexpected interrupt irq=%d\n\0".as_ptr(), irq);
            }
        }

        if irq != 0 {
            unsafe { plic_complete(irq) };
        }

        1
    } else if scause == 0x8000_0000_0000_0005 {
        unsafe { clockintr() };
        2
    } else {
        0
    }
}
