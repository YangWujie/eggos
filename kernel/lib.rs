#![no_std]
#![deny(unsafe_op_in_unsafe_fn)]

//! Shared Rust kernel crate.
//!
//! Rust kernel files are modules of this crate so they can use each other's
//! idiomatic Rust APIs directly. C-compatible exports remain available for the
//! parts of the kernel that are still written in C.

pub mod bio;
pub mod console;
pub mod error;
pub mod exec;
pub mod file;
pub mod fs;
pub mod kalloc;
#[path = "main.rs"]
pub mod kernel_main;
pub mod log;
pub mod pipe;
pub mod plic;
pub mod printk;
pub mod proc;
pub mod sleeplock;
pub mod spinlock;
pub mod start;
pub mod string;
pub mod syscall;
pub mod sysfile;
pub mod sysproc;
pub mod trap;
pub mod uart;
pub mod virtio_disk;
pub mod vm;
