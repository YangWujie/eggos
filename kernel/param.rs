//! Kernel memory map, IRQ numbers, and capacity parameters.

use crate::arch::riscv::{MAXVA, PGSIZE};

pub(crate) use crate::arch::riscv::NCPU;

// Physical memory layout (QEMU virt machine).
pub(crate) const KERNBASE: u64 = 0x8000_0000;
pub(crate) const PHYSTOP: u64 = KERNBASE + 128 * 1024 * 1024;
pub(crate) const UART0: usize = 0x1000_0000;
pub(crate) const UART0_IRQ: i32 = 10;
pub(crate) const VIRTIO0: usize = 0x1000_1000;
pub(crate) const VIRTIO0_IRQ: i32 = 1;
pub(crate) const PLIC: usize = 0x0c00_0000;

// Virtual memory layout.
pub(crate) const TRAMPOLINE: u64 = MAXVA - PGSIZE;
pub(crate) const TRAPFRAME: u64 = TRAMPOLINE - PGSIZE;

#[inline]
pub(crate) const fn kstack(p: usize) -> u64 {
    TRAMPOLINE - ((p as u64) + 1) * 2 * PGSIZE
}

// Kernel table sizes and limits.
pub(crate) const NPROC: usize = 64;
pub(crate) const NOFILE: usize = 16;
pub(crate) const NFILE: usize = 100;
pub(crate) const NINODE: usize = 50;
pub(crate) const NDEV: usize = 10;
pub(crate) const NBUF: usize = 30;
pub(crate) const MAXARG: usize = 32;
pub(crate) const MAXPATH: usize = 128;
pub(crate) const USERSTACK: u64 = 1;
pub(crate) const PIPESIZE: usize = 512;
pub(crate) const NLINK_MAX: i16 = 32767;
