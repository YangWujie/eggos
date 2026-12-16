//! Formatted console output (`kprint!`, `kprintln!`) and kernel panic handler.

#![warn(clippy::undocumented_unsafe_blocks)]

use core::ffi::c_int;
use core::fmt::{self, Write};
use core::panic::PanicInfo;
use core::sync::atomic::{AtomicBool, Ordering};

use crate::dev::console::consputc;
use crate::sync::spinlock::SpinLock;

/// Set while a panic message is being printed.
static PANICKING: AtomicBool = AtomicBool::new(false);

/// Set after a panic message has been printed; freezes other harts in UART output.
static PANICKED: AtomicBool = AtomicBool::new(false);

static PR_LOCK: SpinLock = SpinLock::new(b"pr\0");

#[inline]
pub(crate) fn is_panicking() -> bool {
    PANICKING.load(Ordering::Relaxed)
}

#[inline]
pub(crate) fn is_panicked() -> bool {
    PANICKED.load(Ordering::Relaxed)
}

struct ConsoleWriter;

impl Write for ConsoleWriter {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        for &b in s.as_bytes() {
            // SAFETY: console output is synchronous and safe during panics.
            unsafe { consputc(b as c_int) };
        }
        Ok(())
    }
}

pub(crate) fn _print(args: fmt::Arguments<'_>) {
    let _guard = if is_panicking() {
        None
    } else {
        Some(PR_LOCK.lock())
    };
    let _ = ConsoleWriter.write_fmt(args);
}

#[macro_export]
macro_rules! kprint {
    ($($arg:tt)*) => {
        $crate::dev::printk::_print(::core::format_args!($($arg)*))
    };
}

#[macro_export]
macro_rules! kprintln {
    () => {
        $crate::kprint!("\n")
    };
    ($($arg:tt)*) => {
        $crate::kprint!("{}\n", ::core::format_args!($($arg)*))
    };
}

#[panic_handler]
fn rust_panic(info: &PanicInfo<'_>) -> ! {
    PANICKING.store(true, Ordering::Relaxed);
    let _ = writeln!(ConsoleWriter, "panic: {}", info);
    PANICKED.store(true, Ordering::Relaxed);

    loop {
        core::hint::spin_loop();
    }
}
