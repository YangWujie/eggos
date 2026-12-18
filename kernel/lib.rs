#![no_std]
#![deny(unsafe_op_in_unsafe_fn)]
#![deny(clippy::undocumented_unsafe_blocks)]

//! Shared Rust kernel crate.
//!
//! Kernel code is grouped by subsystem: architecture entry/trap handling,
//! synchronization, memory management, filesystem, processes, devices, and
//! syscall entry. C-compatible exports remain only at the assembly boundary.

pub(crate) use xv6_shared::abi;
pub(crate) use xv6_shared::elf;
pub(crate) use xv6_shared::layout as fs_layout;

pub(crate) mod arch {
    pub(crate) mod mmio;
    pub(crate) mod plic;
    pub(crate) mod riscv;
    pub(crate) mod start;
    pub(crate) mod trap;
    pub(crate) mod uart;
}

pub(crate) mod dev {
    pub(crate) mod console;
    pub(crate) mod printk;
    pub(crate) mod virtio_disk;
}

pub(crate) mod error;

pub(crate) mod fs {
    pub(crate) mod bio;
    pub(crate) mod file;
    pub(crate) mod log;
    pub(crate) mod pipe;
    pub(crate) mod vfs;
}

#[path = "main.rs"]
pub(crate) mod kernel_main;

pub(crate) mod mm {
    pub(crate) mod kalloc;
    mod pagetable;
    mod userspace;

    pub(crate) use pagetable::{kvminit, kvminithart, PtePerm};
    pub(crate) use userspace::{UserAddr, UserSpace};
}

pub(crate) mod param;

pub(crate) mod proc {
    pub(crate) mod cpu;
    pub(crate) mod exec;
    pub(crate) mod process;
    pub(crate) mod sched;
    pub(crate) mod trapframe;
}

pub(crate) mod string;

pub(crate) mod sync {
    pub(crate) mod once;
    pub(crate) mod sleeplock;
    pub(crate) mod spinlock;
    pub(crate) mod wait;
}

pub(crate) mod syscall {
    pub(crate) mod dispatch;
    pub(crate) mod sysfile;
    pub(crate) mod sysproc;
}
