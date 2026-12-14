//! Formatted console output: `printk`, `panic`, and `printkinit`.

use core::ffi::{c_char, c_int, c_uint, c_ulong, c_ulonglong};
use core::ptr;

use crate::dev::console::consputc;
use crate::sync::spinlock::SpinLock;

static DIGITS: &[u8; 16] = b"0123456789abcdef";

/// Nonzero while a panic message is being printed.
#[no_mangle]
pub static mut panicking: i32 = 0;

/// Nonzero after a panic message has been printed.
#[no_mangle]
pub static mut panicked: i32 = 0;

static PR_LOCK: SpinLock = SpinLock::new(b"pr\0");

#[inline]
pub(crate) unsafe fn is_panicking() -> bool {
    unsafe { ptr::read_volatile(ptr::addr_of!(panicking)) != 0 }
}

#[inline]
pub(crate) unsafe fn is_panicked() -> bool {
    unsafe { ptr::read_volatile(ptr::addr_of!(panicked)) != 0 }
}

#[inline]
unsafe fn set_panicking(value: i32) {
    unsafe { ptr::write_volatile(ptr::addr_of_mut!(panicking), value) };
}

#[inline]
unsafe fn set_panicked(value: i32) {
    unsafe { ptr::write_volatile(ptr::addr_of_mut!(panicked), value) };
}

unsafe fn printint(xx: i64, base: u64, signed: bool) {
    let mut buf = [0u8; 20];
    let mut i = 0usize;

    let negative = signed && xx < 0;
    let mut x = if negative {
        xx.wrapping_neg() as u64
    } else {
        xx as u64
    };

    loop {
        let digit = (x % base) as usize;
        unsafe { *buf.get_unchecked_mut(i) = *DIGITS.get_unchecked(digit) };
        i += 1;
        x /= base;
        if x == 0 {
            break;
        }
    }

    if negative {
        unsafe { *buf.get_unchecked_mut(i) = b'-' };
        i += 1;
    }

    while i > 0 {
        i -= 1;
        let c = unsafe { *buf.get_unchecked(i) };
        unsafe { consputc(c as c_int) };
    }
}

unsafe fn printptr(x: u64) {
    unsafe { consputc(b'0' as c_int) };
    unsafe { consputc(b'x' as c_int) };

    let mut i = 0usize;
    while i < 16 {
        let shift = 60 - i * 4;
        let digit = ((x >> shift) & 0xf) as usize;
        let c = unsafe { *DIGITS.get_unchecked(digit) };
        unsafe { consputc(c as c_int) };
        i += 1;
    }
}

/// Print formatted output to the console.
#[no_mangle]
pub(crate) unsafe extern "C" fn printk(fmt: *const c_char, mut ap: ...) -> i32 {
    let fmt = fmt.cast::<u8>();
    let _guard = if unsafe { is_panicking() } {
        None
    } else {
        Some(PR_LOCK.lock())
    };

    let mut i = 0usize;
    loop {
        let cx = unsafe { *fmt.add(i) };
        if cx == 0 {
            break;
        }

        if cx != b'%' {
            unsafe { consputc(cx as c_int) };
            i += 1;
            continue;
        }

        i += 1;
        let c0 = unsafe { *fmt.add(i) };
        let c1 = if c0 != 0 {
            unsafe { *fmt.add(i + 1) }
        } else {
            0
        };
        let c2 = if c1 != 0 {
            unsafe { *fmt.add(i + 2) }
        } else {
            0
        };

        if c0 == 0 {
            break;
        }

        match c0 {
            b'd' => unsafe {
                printint(ap.next_arg::<c_int>() as i64, 10, true);
            },
            b'l' => match c1 {
                b'd' => unsafe {
                    printint(ap.next_arg::<c_ulong>() as i64, 10, true);
                    i += 1;
                },
                b'u' => unsafe {
                    printint(ap.next_arg::<c_ulong>() as i64, 10, false);
                    i += 1;
                },
                b'x' => unsafe {
                    printint(ap.next_arg::<c_ulong>() as i64, 16, false);
                    i += 1;
                },
                b'l' => match c2 {
                    b'd' => unsafe {
                        printint(ap.next_arg::<c_ulonglong>() as i64, 10, true);
                        i += 2;
                    },
                    b'u' => unsafe {
                        printint(ap.next_arg::<c_ulonglong>() as i64, 10, false);
                        i += 2;
                    },
                    b'x' => unsafe {
                        printint(ap.next_arg::<c_ulonglong>() as i64, 16, false);
                        i += 2;
                    },
                    _ => {
                        unsafe { consputc(b'%' as c_int) };
                        unsafe { consputc(c0 as c_int) };
                    }
                },
                _ => {
                    unsafe { consputc(b'%' as c_int) };
                    unsafe { consputc(c0 as c_int) };
                }
            },
            b'u' => unsafe {
                printint(ap.next_arg::<c_uint>() as i64, 10, false);
            },
            b'x' => unsafe {
                printint(ap.next_arg::<c_uint>() as i64, 16, false);
            },
            b'p' => unsafe {
                printptr(ap.next_arg::<*const u8>() as usize as u64);
            },
            b'c' => unsafe {
                consputc(ap.next_arg::<c_uint>() as c_int);
            },
            b's' => unsafe {
                let mut s = ap.next_arg::<*const c_char>();
                if s.is_null() {
                    s = c"(null)".as_ptr();
                }
                while *s != 0 {
                    consputc(*s as c_int);
                    s = s.add(1);
                }
            },
            b'%' => unsafe { consputc(b'%' as c_int) },
            _ => {
                // Print the unknown sequence to draw attention.
                unsafe { consputc(b'%' as c_int) };
                unsafe { consputc(c0 as c_int) };
            }
        }

        i += 1;
    }

    0
}

/// Print a panic message and stop forever.
#[no_mangle]
pub(crate) unsafe extern "C" fn panic(s: *const c_char) -> ! {
    unsafe { set_panicking(1) };
    unsafe { printk(c"panic: ".as_ptr()) };
    unsafe { printk(c"%s\n".as_ptr(), s) };
    unsafe { set_panicked(1) };

    loop {
        core::hint::spin_loop();
    }
}

/// Initialize the printk lock.
///
/// The lock is statically initialized, so this is intentionally a no-op.
#[no_mangle]
pub extern "C" fn printkinit() {}
