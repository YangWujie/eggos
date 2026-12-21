//! Formatted console output (`kprint!`, `kprintln!`) and kernel panic handler.

use core::fmt::{self, Write};
use core::panic::PanicInfo;
use core::sync::atomic::{AtomicBool, Ordering};

use crate::arch::riscv::intr_off;
use crate::dev::console::{consputc, consputc_panic};
use crate::sync::spinlock::SpinLock;

/// Set after a panic message has been printed; freezes other harts in UART
/// output. This is a monotonic, best-effort halt signal publishing no shared
/// RAM state, so relaxed ordering is sufficient.
static PANICKED: AtomicBool = AtomicBool::new(false);

static PR_LOCK: SpinLock = SpinLock::new("pr");

#[inline]
pub(crate) fn is_panicked() -> bool {
    PANICKED.load(Ordering::Relaxed)
}

struct ConsoleWriter;

impl Write for ConsoleWriter {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        for &b in s.as_bytes() {
            consputc(b);
        }
        Ok(())
    }
}

struct PanicWriter;

impl Write for PanicWriter {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        for &b in s.as_bytes() {
            consputc_panic(b);
        }
        Ok(())
    }
}

pub(crate) fn _print(args: fmt::Arguments<'_>) {
    let _guard = PR_LOCK.lock();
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
    // SAFETY: panic is terminal; mask interrupts on this hart without
    // touching per-hart Cpu bookkeeping.
    unsafe { intr_off() };
    let _ = writeln!(PanicWriter, "panic: {}", info);
    PANICKED.store(true, Ordering::Relaxed);

    loop {
        core::hint::spin_loop();
    }
}
