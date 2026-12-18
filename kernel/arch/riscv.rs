//! RISC-V Sv39 page-table helpers, CSR constants, and register accessors.
//!
//! Register accessors issue privileged CSR/assembly operations and must be
//! called on the current hart in the mode and interrupt context expected by
//! the caller (boot, trap, or page-table switch paths).

use core::arch::asm;
use core::ptr::NonNull;

include!(concat!(env!("OUT_DIR"), "/page_consts.rs"));

const PTE_PPN_SHIFT: u32 = PGSHIFT - 2;
pub(crate) const MAXVA: u64 = 1 << (9 + 9 + 9 + PGSHIFT - 1);

pub(crate) const MSTATUS_MPP_MASK: u64 = 3 << 11;
pub(crate) const MSTATUS_MPP_S: u64 = 1 << 11;

pub(crate) const SSTATUS_SPP: u64 = 1 << 8;
pub(crate) const SSTATUS_SPIE: u64 = 1 << 5;
pub(crate) const SSTATUS_SIE: u64 = 1 << 1;

pub(crate) const SIE_SEIE: u64 = 1 << 9;
pub(crate) const SIE_STIE: u64 = 1 << 5;

pub(crate) const MENVCFG_STCE: u64 = 1 << 63;
pub(crate) const MENVCFG_ADUE: u64 = 1 << 61;

pub(crate) const SATP_SV39: u64 = 8 << 60;

pub(crate) const PTE_V: u64 = 1 << 0;
pub(crate) const PTE_R: u64 = 1 << 1;
pub(crate) const PTE_W: u64 = 1 << 2;
pub(crate) const PTE_X: u64 = 1 << 3;
pub(crate) const PTE_U: u64 = 1 << 4;

#[inline]
pub(crate) const fn pg_round_up(x: u64) -> u64 {
    (x + PGSIZE - 1) & !(PGSIZE - 1)
}

#[inline]
pub(crate) const fn pg_round_up_checked(x: u64) -> Option<u64> {
    match x.checked_add(PGSIZE - 1) {
        Some(v) => Some(v & !(PGSIZE - 1)),
        None => None,
    }
}

#[inline]
pub(crate) const fn pg_round_down(x: u64) -> u64 {
    x & !(PGSIZE - 1)
}

#[inline]
pub(crate) const fn pa2pte(pa: u64) -> u64 {
    (pa >> PGSHIFT) << PTE_PPN_SHIFT
}

#[inline]
pub(crate) const fn pte2pa(pte: u64) -> u64 {
    (pte >> PTE_PPN_SHIFT) << PGSHIFT
}

#[inline]
pub(crate) const fn pte_flags(pte: u64) -> u64 {
    pte & ((1u64 << PTE_PPN_SHIFT) - 1)
}

#[inline]
pub(crate) const fn px(level: u32, va: u64) -> usize {
    ((va >> (PGSHIFT + 9 * level)) & 0x1ff) as usize
}

#[inline]
pub(crate) fn make_satp(pagetable: NonNull<u64>) -> u64 {
    SATP_SV39 | ((pagetable.as_ptr() as u64) >> PGSHIFT)
}

#[inline(always)]
pub(crate) unsafe fn r_mhartid() -> u64 {
    let x: u64;
    // SAFETY: reads a RISC-V CSR/register on the current hart.
    unsafe { asm!("csrr {}, mhartid", out(reg) x, options(nostack)) };
    x
}

#[inline(always)]
pub(crate) unsafe fn r_mstatus() -> u64 {
    let x: u64;
    // SAFETY: reads a RISC-V CSR/register on the current hart.
    unsafe { asm!("csrr {}, mstatus", out(reg) x, options(nostack)) };
    x
}

#[inline(always)]
pub(crate) unsafe fn w_mstatus(x: u64) {
    // SAFETY: writes a RISC-V CSR on the current hart; caller guarantees the required privilege, mode, and valid value.
    unsafe { asm!("csrw mstatus, {}", in(reg) x, options(nostack)) };
}

#[inline(always)]
pub(crate) unsafe fn w_mepc(x: u64) {
    // SAFETY: writes a RISC-V CSR on the current hart; caller guarantees the required privilege, mode, and valid value.
    unsafe { asm!("csrw mepc, {}", in(reg) x, options(nostack)) };
}

#[inline(always)]
pub(crate) unsafe fn r_satp() -> u64 {
    let x: u64;
    // SAFETY: reads a RISC-V CSR/register on the current hart.
    unsafe { asm!("csrr {}, satp", out(reg) x, options(nostack)) };
    x
}

#[inline(always)]
pub(crate) unsafe fn w_satp(x: u64) {
    // SAFETY: writes a RISC-V CSR on the current hart; caller guarantees the required privilege, mode, and valid value.
    unsafe { asm!("csrw satp, {}", in(reg) x, options(nostack)) };
}

#[inline(always)]
pub(crate) unsafe fn w_medeleg(x: u64) {
    // SAFETY: writes a RISC-V CSR on the current hart; caller guarantees the required privilege, mode, and valid value.
    unsafe { asm!("csrw medeleg, {}", in(reg) x, options(nostack)) };
}

#[inline(always)]
pub(crate) unsafe fn w_mideleg(x: u64) {
    // SAFETY: writes a RISC-V CSR on the current hart; caller guarantees the required privilege, mode, and valid value.
    unsafe { asm!("csrw mideleg, {}", in(reg) x, options(nostack)) };
}

#[inline(always)]
pub(crate) unsafe fn r_sie() -> u64 {
    let x: u64;
    // SAFETY: reads a RISC-V CSR/register on the current hart.
    unsafe { asm!("csrr {}, sie", out(reg) x, options(nostack)) };
    x
}

#[inline(always)]
pub(crate) unsafe fn w_sie(x: u64) {
    // SAFETY: writes a RISC-V CSR on the current hart; caller guarantees the required privilege, mode, and valid value.
    unsafe { asm!("csrw sie, {}", in(reg) x, options(nostack)) };
}

#[inline(always)]
pub(crate) unsafe fn w_pmpaddr0(x: u64) {
    // SAFETY: writes a RISC-V CSR on the current hart; caller guarantees the required privilege, mode, and valid value.
    unsafe { asm!("csrw pmpaddr0, {}", in(reg) x, options(nostack)) };
}

#[inline(always)]
pub(crate) unsafe fn w_pmpcfg0(x: u64) {
    // SAFETY: writes a RISC-V CSR on the current hart; caller guarantees the required privilege, mode, and valid value.
    unsafe { asm!("csrw pmpcfg0, {}", in(reg) x, options(nostack)) };
}

#[inline(always)]
pub(crate) unsafe fn r_menvcfg() -> u64 {
    let x: u64;
    // SAFETY: reads a RISC-V CSR/register on the current hart.
    unsafe { asm!("csrr {}, 0x30a", out(reg) x, options(nostack)) };
    x
}

#[inline(always)]
pub(crate) unsafe fn w_menvcfg(x: u64) {
    // SAFETY: writes a RISC-V CSR on the current hart; caller guarantees the required privilege, mode, and valid value.
    unsafe { asm!("csrw 0x30a, {}", in(reg) x, options(nostack)) };
}

#[inline(always)]
pub(crate) unsafe fn r_mcounteren() -> u64 {
    let x: u64;
    // SAFETY: reads a RISC-V CSR/register on the current hart.
    unsafe { asm!("csrr {}, mcounteren", out(reg) x, options(nostack)) };
    x
}

#[inline(always)]
pub(crate) unsafe fn w_mcounteren(x: u64) {
    // SAFETY: writes a RISC-V CSR on the current hart; caller guarantees the required privilege, mode, and valid value.
    unsafe { asm!("csrw mcounteren, {}", in(reg) x, options(nostack)) };
}

#[inline(always)]
pub(crate) unsafe fn r_time() -> u64 {
    let x: u64;
    // SAFETY: reads a RISC-V CSR/register on the current hart.
    unsafe { asm!("csrr {}, time", out(reg) x, options(nostack)) };
    x
}

#[inline(always)]
pub(crate) unsafe fn w_stimecmp(x: u64) {
    // SAFETY: writes a RISC-V CSR on the current hart; caller guarantees the required privilege, mode, and valid value.
    unsafe { asm!("csrw 0x14d, {}", in(reg) x, options(nostack)) };
}

#[inline(always)]
pub(crate) unsafe fn r_sstatus() -> u64 {
    let x: u64;
    // SAFETY: reads a RISC-V CSR/register on the current hart.
    unsafe { asm!("csrr {}, sstatus", out(reg) x, options(nostack)) };
    x
}

#[inline(always)]
pub(crate) unsafe fn w_sstatus(x: u64) {
    // SAFETY: writes a RISC-V CSR on the current hart; caller guarantees the required privilege, mode, and valid value.
    unsafe { asm!("csrw sstatus, {}", in(reg) x, options(nostack)) };
}

#[inline(always)]
pub(crate) unsafe fn rc_sstatus(mask: u64) -> u64 {
    let old: u64;
    // SAFETY: writes a RISC-V CSR on the current hart; caller guarantees the required privilege, mode, and valid value.
    unsafe { asm!("csrrc {}, sstatus, {}", out(reg) old, in(reg) mask, options(nostack)) };
    old
}

#[inline(always)]
pub(crate) unsafe fn r_sepc() -> u64 {
    let x: u64;
    // SAFETY: reads a RISC-V CSR/register on the current hart.
    unsafe { asm!("csrr {}, sepc", out(reg) x, options(nostack)) };
    x
}

#[inline(always)]
pub(crate) unsafe fn w_sepc(x: u64) {
    // SAFETY: writes a RISC-V CSR on the current hart; caller guarantees the required privilege, mode, and valid value.
    unsafe { asm!("csrw sepc, {}", in(reg) x, options(nostack)) };
}

#[inline(always)]
pub(crate) unsafe fn r_scause() -> u64 {
    let x: u64;
    // SAFETY: reads a RISC-V CSR/register on the current hart.
    unsafe { asm!("csrr {}, scause", out(reg) x, options(nostack)) };
    x
}

#[inline(always)]
pub(crate) unsafe fn r_stval() -> u64 {
    let x: u64;
    // SAFETY: reads a RISC-V CSR/register on the current hart.
    unsafe { asm!("csrr {}, stval", out(reg) x, options(nostack)) };
    x
}

#[inline(always)]
pub(crate) unsafe fn w_stvec(x: u64) {
    // SAFETY: writes a RISC-V CSR on the current hart; caller guarantees the required privilege, mode, and valid value.
    unsafe { asm!("csrw stvec, {}", in(reg) x, options(nostack)) };
}

#[inline(always)]
pub(crate) unsafe fn r_tp() -> u64 {
    let x: u64;
    // SAFETY: reads a RISC-V CSR/register on the current hart.
    unsafe { asm!("mv {}, tp", out(reg) x, options(nostack)) };
    x
}

#[inline(always)]
pub(crate) unsafe fn w_tp(x: u64) {
    // SAFETY: writes a RISC-V CSR on the current hart; caller guarantees the required privilege, mode, and valid value.
    unsafe { asm!("mv tp, {}", in(reg) x, options(nostack)) };
}

#[inline(always)]
pub(crate) unsafe fn sfence_vma() {
    // SAFETY: flushes address-translation entries on the current hart after page-table updates.
    unsafe { asm!("sfence.vma zero, zero", options(nostack)) };
}

#[inline(always)]
pub(crate) unsafe fn io_fence() {
    // SAFETY: orders I/O reads/writes for the current hart.
    unsafe { asm!("fence iorw, iorw", options(nostack)) };
}

#[inline(always)]
pub(crate) unsafe fn intr_on() {
    // SAFETY: writes a RISC-V CSR on the current hart; caller guarantees the required privilege, mode, and valid value.
    unsafe { asm!("csrs sstatus, {}", in(reg) SSTATUS_SIE, options(nostack)) };
}

#[inline(always)]
pub(crate) unsafe fn intr_off() {
    // SAFETY: writes a RISC-V CSR on the current hart; caller guarantees the required privilege, mode, and valid value.
    unsafe { asm!("csrc sstatus, {}", in(reg) SSTATUS_SIE, options(nostack)) };
}

#[inline(always)]
pub(crate) unsafe fn intr_get() -> bool {
    // SAFETY: reads the current hart's sstatus CSR.
    (unsafe { r_sstatus() } & SSTATUS_SIE) != 0
}
