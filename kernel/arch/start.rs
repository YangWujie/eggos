//! Machine-mode entry setup, replacing the original `start.c`.

#![warn(clippy::undocumented_unsafe_blocks)]

use core::arch::asm;
use core::cell::UnsafeCell;

use crate::arch::riscv::{
    r_mcounteren, r_menvcfg, r_mhartid, r_mstatus, r_sie, r_time, w_mcounteren, w_medeleg,
    w_menvcfg, w_mepc, w_mideleg, w_mstatus, w_pmpaddr0, w_pmpcfg0, w_satp, w_sie, w_stimecmp,
    w_tp, MENVCFG_ADUE, MENVCFG_STCE, MSTATUS_MPP_MASK, MSTATUS_MPP_S, PGSIZE, SIE_SEIE, SIE_STIE,
};
use crate::kernel_main::main;
use crate::param::NCPU;

/// One 4 KiB stack per possible CPU.
///
/// `entry.S` computes `stack0 + (hartid + 1) * 4096`, so this symbol must keep
/// the name `stack0` and remain 16-byte aligned.
#[repr(C, align(16))]
// Layout consumed only by entry.S; Rust never reads this field.
#[allow(dead_code)]
struct Stack(UnsafeCell<[u8; PGSIZE as usize * NCPU]>);

// SAFETY: `entry.S` assigns each hart its own disjoint 4 KiB slice of
// `stack0` before any Rust code runs; Rust never accesses it directly.
unsafe impl Sync for Stack {}

#[export_name = "stack0"]
static STACK0: Stack = Stack(UnsafeCell::new([0; PGSIZE as usize * NCPU]));

/// Ask each hart to generate timer interrupts.
fn timerinit() {
    // SAFETY: machine-mode CSR setup during boot on the current hart.
    unsafe {
        w_menvcfg(r_menvcfg() | MENVCFG_STCE);
        w_mcounteren(r_mcounteren() | 2);
        w_stimecmp(r_time() + 1_000_000);
    }
}

/// Called by `entry.S` in machine mode with a per-hart stack.
#[no_mangle]
pub extern "C" fn start() -> ! {
    // SAFETY: the boot hart enters here in machine mode before Rust runtime
    // initialization; CSR updates configure delegation, paging, and PMP for
    // all harts before `mret` switches to supervisor mode.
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
