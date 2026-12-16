//! A small freestanding runtime for xv6 user-space programs written in Rust.
//!
//! It provides:
//!   * raw xv6 system calls (`sys`),
//!   * a `GlobalAlloc` backed by `sbrk` (so `alloc`/`Vec`/`String` work),
//!   * formatted printing (`print!`, `println!`, `eprintln!`),
//!   * and small helpers (`Stat`, `args`, `atoi_str`).

#![no_std]
#![deny(clippy::undocumented_unsafe_blocks)]

extern crate alloc;

pub use xv6_shared::abi;
use xv6_shared::layout;

mod mem;
pub mod sys;
mod ulib;

pub use abi::{Stat, CONSOLE, O_CREATE, O_RDONLY, O_RDWR, O_TRUNC, O_WRONLY};
pub use alloc::boxed::Box;
pub use alloc::format;
pub use alloc::string::{String, ToString};
pub use alloc::vec;
pub use alloc::vec::Vec;
pub use layout::{DIRSIZ, T_DEVICE, T_DIR, T_FILE};
pub use ulib::{args, atoi_str};

/// Test-only runtime hooks that intentionally expose raw allocations.
pub mod testing {
    pub use crate::mem::testing::{free_raw, malloc_raw};
}

pub mod consts {
    pub use crate::{
        CONSOLE, DIRSIZ, O_CREATE, O_RDONLY, O_RDWR, O_TRUNC, O_WRONLY, T_DEVICE, T_DIR, T_FILE,
    };
}

/// Write formatted output to a file descriptor.  Used by the macros below.
pub fn print_to(fd: i32, args: core::fmt::Arguments) {
    struct Writer(i32);
    impl core::fmt::Write for Writer {
        fn write_str(&mut self, s: &str) -> core::fmt::Result {
            sys::write(self.0, s.as_bytes());
            Ok(())
        }
    }
    let _ = core::fmt::Write::write_fmt(&mut Writer(fd), args);
}

#[macro_export]
macro_rules! print {
    ($($arg:tt)*) => {
        $crate::print_to(1, ::core::format_args!($($arg)*))
    };
}

#[macro_export]
macro_rules! println {
    () => { $crate::print_to(1, ::core::format_args!("\n")) };
    ($($arg:tt)*) => {
        $crate::print_to(1, ::core::format_args!("{}\n", ::core::format_args!($($arg)*)))
    };
}

#[macro_export]
macro_rules! eprint {
    ($($arg:tt)*) => {
        $crate::print_to(2, ::core::format_args!($($arg)*))
    };
}

#[macro_export]
macro_rules! eprintln {
    () => { $crate::print_to(2, ::core::format_args!("\n")) };
    ($($arg:tt)*) => {
        $crate::print_to(2, ::core::format_args!("{}\n", ::core::format_args!($($arg)*)))
    };
}

// Programs use `entry!(main)` to generate the kernel entry point (`start`).
// The only C-ABI boundary is the generated wrapper, which the kernel calls
// with `a0 = argc`, `a1 = argv`.  The wrapper converts argv into owned Rust
// strings and calls `main(&args)`, so `main` has an ordinary Rust signature.
#[macro_export]
macro_rules! entry {
    ($main:path) => {
        #[no_mangle]
        pub unsafe extern "C" fn start(argc: usize, argv: *const *const u8) -> ! {
            let args = unsafe { $crate::args(argc, argv) };
            let status = $main(&args);
            $crate::sys::exit(status)
        }
    };
}

#[panic_handler]
fn panic(info: &core::panic::PanicInfo) -> ! {
    print_to(2, core::format_args!("panic: {}\n", info));
    sys::exit(1)
}
