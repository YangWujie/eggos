//! Machine-mode entry setup, replacing the original `start.c`.

use core::arch::asm;

const NCPU: usize = 8;

const MSTATUS_MPP_MASK: u64 = 3 << 11;
const MSTATUS_MPP_S: u64 = 1 << 11;
const SIE_SEIE: u64 = 1 << 9;
const SIE_STIE: u64 = 1 << 5;
const MENVCFG_STCE: u64 = 1 << 63;
const MENVCFG_ADUE: u64 = 1 << 61;

/// One 4 KiB stack per possible CPU.
///
/// `entry.S` computes `stack0 + (hartid + 1) * 4096`, so this symbol must keep
/// the name `stack0` and remain 16-byte aligned.
#[repr(align(16))]
#[allow(dead_code)]
struct Stack([u8; 4096 * NCPU]);

#[export_name = "stack0"]
static mut STACK0: Stack = Stack([0; 4096 * NCPU]);

extern "C" {
    fn main();
}

#[inline(always)]
unsafe fn r_mhartid() -> u64 {
    let x;
    unsafe { asm!("csrr {}, mhartid", out(reg) x) };
    x
}

#[inline(always)]
unsafe fn r_mstatus() -> u64 {
    let x;
    unsafe { asm!("csrr {}, mstatus", out(reg) x) };
    x
}

#[inline(always)]
unsafe fn w_mstatus(x: u64) {
    unsafe { asm!("csrw mstatus, {}", in(reg) x) };
}

#[inline(always)]
unsafe fn w_mepc(x: u64) {
    unsafe { asm!("csrw mepc, {}", in(reg) x) };
}

#[inline(always)]
unsafe fn w_satp(x: u64) {
    unsafe { asm!("csrw satp, {}", in(reg) x) };
}

#[inline(always)]
unsafe fn w_medeleg(x: u64) {
    unsafe { asm!("csrw medeleg, {}", in(reg) x) };
}

#[inline(always)]
unsafe fn w_mideleg(x: u64) {
    unsafe { asm!("csrw mideleg, {}", in(reg) x) };
}

#[inline(always)]
unsafe fn r_sie() -> u64 {
    let x;
    unsafe { asm!("csrr {}, sie", out(reg) x) };
    x
}

#[inline(always)]
unsafe fn w_sie(x: u64) {
    unsafe { asm!("csrw sie, {}", in(reg) x) };
}

#[inline(always)]
unsafe fn w_pmpaddr0(x: u64) {
    unsafe { asm!("csrw pmpaddr0, {}", in(reg) x) };
}

#[inline(always)]
unsafe fn w_pmpcfg0(x: u64) {
    unsafe { asm!("csrw pmpcfg0, {}", in(reg) x) };
}

#[inline(always)]
unsafe fn r_menvcfg() -> u64 {
    let x;
    unsafe { asm!("csrr {}, 0x30a", out(reg) x) };
    x
}

#[inline(always)]
unsafe fn w_menvcfg(x: u64) {
    unsafe { asm!("csrw 0x30a, {}", in(reg) x) };
}

#[inline(always)]
unsafe fn r_mcounteren() -> u64 {
    let x;
    unsafe { asm!("csrr {}, mcounteren", out(reg) x) };
    x
}

#[inline(always)]
unsafe fn w_mcounteren(x: u64) {
    unsafe { asm!("csrw mcounteren, {}", in(reg) x) };
}

#[inline(always)]
unsafe fn r_time() -> u64 {
    let x;
    unsafe { asm!("csrr {}, time", out(reg) x) };
    x
}

#[inline(always)]
unsafe fn w_stimecmp(x: u64) {
    unsafe { asm!("csrw 0x14d, {}", in(reg) x) };
}

#[inline(always)]
unsafe fn w_tp(x: u64) {
    unsafe { asm!("mv tp, {}", in(reg) x) };
}

/// Ask each hart to generate timer interrupts.
fn timerinit() {
    unsafe {
        w_menvcfg(r_menvcfg() | MENVCFG_STCE);
        w_mcounteren(r_mcounteren() | 2);
        w_stimecmp(r_time() + 1_000_000);
    }
}

/// Called by `entry.S` in machine mode with a per-hart stack.
#[no_mangle]
pub extern "C" fn start() -> ! {
    unsafe {
        // Set M Previous Privilege mode to Supervisor, for mret.
        let mut x = r_mstatus();
        x &= !MSTATUS_MPP_MASK;
        x |= MSTATUS_MPP_S;
        w_mstatus(x);

        // Set M Exception Program Counter to main, for mret.
        w_mepc(main as *const () as usize as u64);

        // Disable paging for now.
        w_satp(0);

        // Delegate all interrupts and exceptions to supervisor mode.
        w_medeleg(0xffff);
        w_mideleg(0xffff);
        w_sie(r_sie() | SIE_SEIE | SIE_STIE);

        // Give supervisor mode access to all of physical memory.
        w_pmpaddr0(0x3f_ffff_ffff_ffff);
        w_pmpcfg0(0xf);

        // Enable hardware updates of page table A and D bits.
        w_menvcfg(r_menvcfg() | MENVCFG_ADUE);

        timerinit();

        // Keep each CPU's hartid in tp, for cpuid().
        let id = r_mhartid();
        w_tp(id);

        // Switch to supervisor mode and jump to main().
        asm!("mret", options(noreturn));
    }
}
