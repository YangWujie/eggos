//! Console input and output.
//!
//! Reads are line-oriented. Input editing supports backspace, kill-line,
//! end-of-file, and the `^P` process dump.

use core::ffi::{c_int, c_void};
use core::ptr;

use crate::abi::CONSOLE;
use crate::arch::uart::{uartinit, uartputc_sync, uartwrite};
use crate::error::{Errno, KResult};
use crate::fs::file::{devsw, Devsw};
use crate::proc::process::{
    either_copyin, either_copyout, killed, myproc, procdump, sleep, sleep_prepare, wakeup,
};
use crate::sync::spinlock::SpinLock;

const INPUT_BUF_SIZE: usize = 128;
const BACKSPACE: c_int = 0x100;

const CTRL_D: c_int = b'D' as c_int - b'@' as c_int;
const CTRL_H: c_int = b'H' as c_int - b'@' as c_int;
const CTRL_P: c_int = b'P' as c_int - b'@' as c_int;
const CTRL_U: c_int = b'U' as c_int - b'@' as c_int;

struct ConsoleData {
    buf: [u8; INPUT_BUF_SIZE],
    r: u32,
    w: u32,
    e: u32,
}

static CONS: SpinLock<ConsoleData> = SpinLock::new_with(
    b"cons\0",
    ConsoleData {
        buf: [0; INPUT_BUF_SIZE],
        r: 0,
        w: 0,
        e: 0,
    },
);

/// Sleep channel for readers waiting on console input.
static R_CHAN: u8 = 0;

#[inline]
fn r_chan() -> *mut c_void {
    ptr::addr_of!(R_CHAN) as *mut c_void
}

/// Send one character to the UART without sleeping or using interrupts.
pub(crate) unsafe fn consputc(c: c_int) {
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
pub(crate) unsafe fn consolewrite(user_src: c_int, src: u64, n: c_int) -> KResult<c_int> {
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
        }
        .is_err()
        {
            break;
        }

        unsafe { uartwrite(buf.as_ptr(), nn) };
        i += nn;
    }

    Ok(i)
}

/// Handle a user-space read from the console.
pub(crate) unsafe fn consoleread(user_dst: c_int, mut dst: u64, n: c_int) -> KResult<c_int> {
    let target = n;
    let mut remaining = n;
    let mut cons = CONS.lock();

    while remaining > 0 {
        while cons.r == cons.w {
            if unsafe { killed(myproc()) } {
                return Err(Errno::Fault);
            }

            unsafe { sleep_prepare(r_chan()) };
            drop(cons);
            unsafe { sleep() };
            cons = CONS.lock();
        }

        let ch = cons.buf[(cons.r as usize) % INPUT_BUF_SIZE];
        cons.r = cons.r.wrapping_add(1);

        if ch as c_int == CTRL_D {
            if remaining < target {
                // Save ^D for next time, ensuring the caller sees a 0-byte read.
                cons.r = cons.r.wrapping_sub(1);
            }
            break;
        }

        let mut cbuf = ch;
        if unsafe { either_copyout(user_dst, dst, (&mut cbuf as *mut u8).cast::<c_void>(), 1) }
            .is_err()
        {
            break;
        }

        dst = dst.wrapping_add(1);
        remaining -= 1;

        if ch == b'\n' {
            break;
        }
    }

    drop(cons);
    Ok(target - remaining)
}

/// Handle one input character from the UART interrupt path.
pub(crate) unsafe fn consoleintr(mut c: c_int) {
    let mut cons = CONS.lock();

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
                let idx = (cons.e as usize) % INPUT_BUF_SIZE;
                cons.buf[idx] = c as u8;
                cons.e = cons.e.wrapping_add(1);

                if c == b'\n' as c_int
                    || c == CTRL_D
                    || cons.e.wrapping_sub(cons.r) == INPUT_BUF_SIZE as u32
                {
                    cons.w = cons.e;
                    unsafe { wakeup(r_chan()) };
                }
            }
        }
    }
}

/// Initialize the console and connect it to the device switch table.
pub(crate) unsafe fn consoleinit() {
    // CONS is statically initialized.
    unsafe { uartinit() };

    let entry = unsafe {
        ptr::addr_of_mut!(devsw)
            .cast::<Devsw>()
            .add(CONSOLE as usize)
    };
    unsafe {
        (*entry).read = Some(consoleread);
        (*entry).write = Some(consolewrite);
    }
}
