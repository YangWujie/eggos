#![no_std]
#![deny(unsafe_op_in_unsafe_fn)]
#![deny(clippy::undocumented_unsafe_blocks)]

//! Shared Rust kernel crate.
//!
//! Kernel code is grouped by subsystem: architecture entry/trap handling,
//! synchronization, memory management, filesystem, processes, devices, and
//! syscall entry. C-compatible exports remain only at the assembly boundary.

pub use xv6_shared::abi;
pub use xv6_shared::elf;
pub use xv6_shared::layout as fs_layout;

pub mod arch {
    pub mod mmio;
    pub mod plic;
    pub mod riscv;
    pub mod start;
    pub mod trap;
    pub mod uart;
}

pub mod dev {
    pub mod console;
    pub mod printk;
    pub mod virtio_disk;
}

pub mod error;

pub mod fs {
    pub mod bio;
    pub mod file;
    pub mod log;
    pub mod pipe;
    pub mod vfs;
}

#[path = "main.rs"]
pub mod kernel_main;

pub mod mm {
    pub mod kalloc;
    mod pagetable;
    mod userspace;

    pub(crate) use pagetable::{kvminit, kvminithart, PtePerm};
    pub(crate) use userspace::{UserAddr, UserSpace};
}

pub mod param;

pub mod proc {
    pub mod cpu;
    pub mod exec;
    pub mod process;
    pub mod sched;
    pub mod trapframe;
}

pub mod string;

pub mod sync {
    pub mod once;
    pub mod sleeplock;
    pub mod spinlock;
    pub mod wait;
}

pub mod syscall {
    pub mod dispatch;
    pub mod sysfile;
    pub mod sysproc;
}
