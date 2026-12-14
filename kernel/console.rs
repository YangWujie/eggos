//! Console input and output.
//!
//! Reads are line-oriented. Input editing supports backspace, kill-line,
//! end-of-file, and the `^P` process dump.

use core::ffi::{c_int, c_void};
use core::ptr;

use crate::spinlock::SpinLock;
use crate::uart::{uartinit, uartputc_sync, uartwrite};

const INPUT_BUF_SIZE: usize = 128;
const BACKSPACE: c_int = 0x100;

const CTRL_D: c_int = b'D' as c_int - b'@' as c_int;
const CTRL_H: c_int = b'H' as c_int - b'@' as c_int;
const CTRL_P: c_int = b'P' as c_int - b'@' as c_int;
const CTRL_U: c_int = b'U' as c_int - b'@' as c_int;

const NDEV: usize = 10;
const CONSOLE: usize = 1;

struct Console {
    lock: SpinLock,
    buf: [u8; INPUT_BUF_SIZE],
    r: u32,
    w: u32,
    e: u32,
}

static mut CONS: Console = Console {
    lock: SpinLock::new(b"cons\0"),
    buf: [0; INPUT_BUF_SIZE],
    r: 0,
    w: 0,
    e: 0,
};

#[repr(C)]
struct Devsw {
    read: Option<unsafe extern "C" fn(c_int, u64, c_int) -> c_int>,
    write: Option<unsafe extern "C" fn(c_int, u64, c_int) -> c_int>,
}

extern "C" {
    static mut devsw: [Devsw; NDEV];

    fn either_copyin(dst: *mut c_void, user_src: c_int, src: u64, len: u64) -> c_int;
    fn either_copyout(user_dst: c_int, dst: u64, src: *mut c_void, len: u64) -> c_int;
    fn killed(p: *mut c_void) -> c_int;
    fn myproc() -> *mut c_void;
    fn sleep_prepare(chan: *mut c_void);
    fn sleep();
    fn wakeup(chan: *mut c_void);
    fn procdump();
}

#[inline]
fn cons() -> *mut Console {
    ptr::addr_of_mut!(CONS)
}

/// Send one character to the UART without sleeping or using interrupts.
#[no_mangle]
pub unsafe extern "C" fn consputc(c: c_int) {
    if c == BACKSPACE {
        unsafe {
            uartputc_sync(b'\x08' as c_int);
            uartputc_sync(b' ' as c_int);
            uartputc_sync(b'\x08' as c_int);
        }
    } else {
        unsafe { uartputc_sync(c) };
    }
}

/// Handle a user-space write to the console.
#[no_mangle]
pub unsafe extern "C" fn consolewrite(user_src: c_int, src: u64, n: c_int) -> c_int {
    let mut buf = [0u8; 32];
    let mut i = 0i32;

    while i < n {
        let mut nn = buf.len() as c_int;
        if nn > n - i {
            nn = n - i;
        }

        if unsafe {
            either_copyin(
                buf.as_mut_ptr().cast::<c_void>(),
                user_src,
                src.wrapping_add(i as u64),
                nn as u64,
            )
        } == -1
        {
            break;
        }

        unsafe { uartwrite(buf.as_ptr(), nn) };
        i += nn;
    }

    i
}

/// Handle a user-space read from the console.
#[no_mangle]
pub unsafe extern "C" fn consoleread(user_dst: c_int, mut dst: u64, n: c_int) -> c_int {
    let target = n;
    let mut remaining = n;
    let c = unsafe { &mut *cons() };
    let mut guard = c.lock.lock();

    while remaining > 0 {
        while c.r == c.w {
            if unsafe { killed(myproc()) } != 0 {
                return -1;
            }

            unsafe { sleep_prepare(ptr::addr_of_mut!(c.r).cast::<c_void>()) };
            drop(guard);
            unsafe { sleep() };
            guard = c.lock.lock();
        }

        let ch = c.buf[(c.r as usize) % INPUT_BUF_SIZE];
        c.r = c.r.wrapping_add(1);

        if ch as c_int == CTRL_D {
            if remaining < target {
                // Save ^D for next time, ensuring the caller sees a 0-byte read.
                c.r = c.r.wrapping_sub(1);
            }
            break;
        }

        let mut cbuf = ch;
        if unsafe { either_copyout(user_dst, dst, (&mut cbuf as *mut u8).cast::<c_void>(), 1) }
            == -1
        {
            break;
        }

        dst = dst.wrapping_add(1);
        remaining -= 1;

        if ch == b'\n' {
            break;
        }
    }

    drop(guard);
    target - remaining
}

/// Handle one input character from the UART interrupt path.
#[no_mangle]
pub unsafe extern "C" fn consoleintr(mut c: c_int) {
    let cons = unsafe { &mut *cons() };
    let _guard = cons.lock.lock();

    match c {
        CTRL_P => unsafe { procdump() },
        CTRL_U => {
            while cons.e != cons.w
                && cons.buf[cons.e.wrapping_sub(1) as usize % INPUT_BUF_SIZE] != b'\n'
            {
                cons.e = cons.e.wrapping_sub(1);
                unsafe { consputc(BACKSPACE) };
            }
        }
        CTRL_H | 0x7f => {
            if cons.e != cons.w {
                cons.e = cons.e.wrapping_sub(1);
                unsafe { consputc(BACKSPACE) };
            }
        }
        _ => {
            if c != 0 && cons.e.wrapping_sub(cons.r) < INPUT_BUF_SIZE as u32 {
                if c == b'\r' as c_int {
                    c = b'\n' as c_int;
                }

                // Echo the character back to the user.
                unsafe { consputc(c) };

                // Store it for consoleread().
                cons.buf[(cons.e as usize) % INPUT_BUF_SIZE] = c as u8;
                cons.e = cons.e.wrapping_add(1);

                if c == b'\n' as c_int
                    || c == CTRL_D
                    || cons.e.wrapping_sub(cons.r) == INPUT_BUF_SIZE as u32
                {
                    cons.w = cons.e;
                    unsafe { wakeup(ptr::addr_of_mut!(cons.r).cast::<c_void>()) };
                }
            }
        }
    }
}

/// Initialize the console and connect it to the device switch table.
#[no_mangle]
pub unsafe extern "C" fn consoleinit() {
    // The console lock is statically initialized.
    unsafe { uartinit() };

    let entry = unsafe { ptr::addr_of_mut!(devsw).cast::<Devsw>().add(CONSOLE) };
    unsafe {
        (*entry).read = Some(consoleread);
        (*entry).write = Some(consolewrite);
    }
}
