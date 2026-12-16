//! Console input and output.
//!
//! Reads are line-oriented. Input editing supports backspace, kill-line,
//! end-of-file, and the `^P` process dump.

#![warn(clippy::undocumented_unsafe_blocks)]

use core::ffi::c_int;

use crate::abi::CONSOLE;
use crate::arch::uart::{uartinit, uartputc_sync, uartwrite};
use crate::error::{Errno, KResult};
use crate::fs::file::{register_dev, Devsw};
use crate::mm::vm::UserAddr;
use crate::proc::process::{myproc, procdump, wakeup};
use crate::sync::spinlock::SpinLock;
use crate::sync::wait::WaitChannel;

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
fn r_chan() -> WaitChannel {
    WaitChannel::from_ref(&R_CHAN)
}

/// Send one character to the UART without sleeping or using interrupts.
pub(crate) unsafe fn consputc(c: c_int) {
    if c == BACKSPACE {
        // SAFETY: synchronous UART output is valid during normal console echo
        // and panic paths and does not sleep.
        unsafe {
            uartputc_sync(b'\x08' as c_int);
            uartputc_sync(b' ' as c_int);
            uartputc_sync(b'\x08' as c_int);
        }
    } else {
        // SAFETY: synchronous UART output is valid during normal console echo
        // and panic paths and does not sleep.
        unsafe { uartputc_sync(c) };
    }
}

/// Handle a user-space write to the console.
pub(crate) unsafe fn consolewrite(src: UserAddr, n: c_int) -> KResult<c_int> {
    let mut buf = [0u8; 32];
    let mut i = 0i32;
    // SAFETY: console writes run in current process syscall context.
    let current = unsafe { myproc() };
    let sz = current.sz();
    let pagetable = current.pagetable();

    while i < n {
        let mut nn = buf.len() as c_int;
        if nn > n - i {
            nn = n - i;
        }

        if pagetable
            .copyin(sz, src.wrapping_add(i as u64), &mut buf[..nn as usize])
            .is_err()
        {
            break;
        }

        // SAFETY: the stack buffer is valid for `nn` bytes and we are in a
        // user-write syscall context where sleeping UART output is allowed.
        unsafe { uartwrite(buf.as_ptr(), nn) };
        i += nn;
    }

    Ok(i)
}

/// Handle a user-space read from the console.
pub(crate) unsafe fn consoleread(mut dst: UserAddr, n: c_int) -> KResult<c_int> {
    let target = n;
    let mut remaining = n;
    let mut cons = CONS.lock();
    // SAFETY: console reads run in current process syscall context.
    let current = unsafe { myproc() };
    let sz = current.sz();
    let pagetable = current.pagetable();

    while remaining > 0 {
        while cons.r == cons.w {
            if current.killed() {
                return Err(Errno::Fault);
            }

            cons = cons.sleep(r_chan());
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

        if pagetable.copyout(sz, dst, &[ch]).is_err() {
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
        // SAFETY: ^P is handled from the UART interrupt path and procdump is
        // an intentionally lock-free diagnostic dump of process state fields.
        CTRL_P => unsafe { procdump() },
        CTRL_U => {
            while cons.e != cons.w
                && cons.buf[cons.e.wrapping_sub(1) as usize % INPUT_BUF_SIZE] != b'\n'
            {
                cons.e = cons.e.wrapping_sub(1);
                // SAFETY: synchronous console echo from interrupt context.
                unsafe { consputc(BACKSPACE) };
            }
        }
        CTRL_H | 0x7f => {
            if cons.e != cons.w {
                cons.e = cons.e.wrapping_sub(1);
                // SAFETY: synchronous console echo from interrupt context.
                unsafe { consputc(BACKSPACE) };
            }
        }
        _ => {
            if c != 0 && cons.e.wrapping_sub(cons.r) < INPUT_BUF_SIZE as u32 {
                if c == b'\r' as c_int {
                    c = b'\n' as c_int;
                }

                // Echo the character back to the user.
                // SAFETY: synchronous console echo from interrupt context.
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
                    wakeup(r_chan());
                }
            }
        }
    }
}

/// Initialize the console and connect it to the device switch table.
pub(crate) unsafe fn consoleinit() {
    // CONS is statically initialized.
    // SAFETY: UART initialization runs once on hart 0 before processes start.
    unsafe { uartinit() };

    // SAFETY: device table registration happens once during single-hart boot
    // before `STARTED` is published to other harts or user processes run.
    unsafe {
        register_dev(
            CONSOLE as usize,
            Devsw {
                read: Some(consoleread),
                write: Some(consolewrite),
            },
        );
    }
}
