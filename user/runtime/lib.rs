//! A small freestanding runtime for xv6 user-space programs written in Rust.
//!
//! It provides:
//!   * raw xv6 system calls (`sys`),
//!   * a `GlobalAlloc` backed by `sbrk` (so `alloc`/`Vec`/`String` work),
//!   * formatted printing (`print!`, `println!`, `eprintln!`),
//!   * and small helpers (`Stat`, `args`, `atoi_str`).

#![no_std]

extern crate alloc;

pub mod sys;
mod mem;
mod ulib;

pub use alloc::boxed::Box;
pub use alloc::format;
pub use alloc::string::{String, ToString};
pub use alloc::vec;
pub use alloc::vec::Vec;
pub use mem::{free_raw, malloc_raw};
pub use ulib::{args, atoi_str, Stat};

// xv6 constants used by user programs.

// open(2) flags: an `int` bitmask.  RDONLY/WRONLY/RDWR are the access mode;
// CREATE/TRUNC are independent flag bits.
pub const O_RDONLY: i32   = 0x000;
pub const O_WRONLY: i32   = 0x001;
pub const O_RDWR:   i32   = 0x002;
pub const O_CREATE: i32   = 0x200;
pub const O_TRUNC:  i32   = 0x400;

// struct stat.type values: a C `short`.
pub const T_DIR:    i16   = 1;
pub const T_FILE:   i16   = 2;
pub const T_DEVICE: i16   = 3;

// mknod() major device number: an `int` in the kernel.
pub const CONSOLE:  i32   = 1;

// Directory entry name width: a Rust length/index.
pub const DIRSIZ:   usize = 14;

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
        pub extern "C" fn start(argc: usize, argv: *const *const u8) -> ! {
            let args = $crate::args(argc, argv);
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
