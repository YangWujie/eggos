//! Console input and output.
//!
//! Reads are line-oriented. Input editing supports backspace, kill-line,
//! end-of-file, and the `^P` process dump.

use crate::abi::CONSOLE;
use crate::arch::uart::{uartinit, uartputc_sync, uartwrite};
use crate::error::{Errno, KResult};
use crate::fs::file::{init_devs, Devsw};
use crate::mm::UserAddr;
use crate::param::NDEV;
use crate::proc::process::{procdump, CurrentProc};
use crate::proc::sched::{sleep, wakeup};
use crate::sync::spinlock::SpinLock;
use crate::sync::wait::WaitChannel;

const INPUT_BUF_SIZE: usize = 128;

// ASCII control characters are the corresponding uppercase letter minus `@`
// (`0x40`), e.g. `D` (`0x44`) - `@` (`0x40`) == `0x04` (`^D`).

/// End-of-file: makes a completed line available to the reader.
const CTRL_D: u8 = b'D' - b'@';
/// Backspace: deletes the character before the edit position.
const CTRL_H: u8 = b'H' - b'@';
/// Process dump: prints the process table immediately.
const CTRL_P: u8 = b'P' - b'@';
/// Kill-line: erases the current uncommitted line back to its start.
const CTRL_U: u8 = b'U' - b'@';

/// Shared console input ring buffer and its positions.
///
/// The positions are monotonically increasing 32-bit counters, indexed into
/// `buf` modulo `INPUT_BUF_SIZE`, so they can wrap without losing the
/// empty/full distinction. `read_pos <= commit_pos <= edit_pos` in counter
/// order:
/// - `read_pos` is the next byte to deliver from `consoleread`.
/// - `commit_pos` is the end of committed input available to readers.
/// - `edit_pos` is the end of the line currently being edited by `consoleintr`.
struct ConsoleData {
    /// Input storage; positions index into it modulo `INPUT_BUF_SIZE`.
    buf: [u8; INPUT_BUF_SIZE],
    /// Read position: next byte for `consoleread` to consume.
    read_pos: u32,
    /// Commit position: end of input made available to `consoleread`.
    commit_pos: u32,
    /// Edit position: end of the line currently being edited.
    edit_pos: u32,
}

static CONS: SpinLock<ConsoleData> = SpinLock::new_with(
    b"cons\0",
    ConsoleData {
        buf: [0; INPUT_BUF_SIZE],
        read_pos: 0,
        commit_pos: 0,
        edit_pos: 0,
    },
);

/// Sleep channel for readers waiting on console input.
static R_CHAN: u8 = 0;

#[inline]
fn r_chan() -> WaitChannel {
    WaitChannel::from_ref(&R_CHAN)
}

/// Send one character to the UART without sleeping or using interrupts.
pub(crate) unsafe fn consputc(c: u8) {
    // SAFETY: synchronous UART output is valid during normal console echo
    // and panic paths and does not sleep.
    unsafe { uartputc_sync(c) };
}

/// Erase the character before the cursor on the terminal.
unsafe fn cons_backspace() {
    // SAFETY: synchronous UART output is valid during normal console echo
    // and does not sleep.
    unsafe {
        uartputc_sync(b'\x08');
        uartputc_sync(b' ');
        uartputc_sync(b'\x08');
    }
}

/// Handle a user-space write to the console.
pub(crate) fn consolewrite(current: &mut CurrentProc, src: UserAddr, n: usize) -> KResult<usize> {
    let mut buf = [0u8; 32];
    let mut i = 0usize;

    while i < n {
        let nn = core::cmp::min(buf.len(), n - i);

        if current
            .copyin(src.wrapping_add(i as u64), &mut buf[..nn])
            .is_err()
        {
            break;
        }

        uartwrite(current, &buf[..nn]);
        i += nn;
    }

    Ok(i)
}

/// Handle a user-space read from the console.
pub(crate) fn consoleread(
    current: &mut CurrentProc,
    mut dst: UserAddr,
    n: usize,
) -> KResult<usize> {
    let target = n;
    let mut remaining = n;
    let mut cons = CONS.lock();

    while remaining > 0 {
        while cons.read_pos == cons.commit_pos {
            if current.killed() {
                return Err(Errno::Fault);
            }

            cons = sleep(r_chan(), cons);
        }

        let ch = cons.buf[(cons.read_pos as usize) % INPUT_BUF_SIZE];
        cons.read_pos = cons.read_pos.wrapping_add(1);

        if ch == CTRL_D {
            if remaining < target {
                // Save ^D for next time, ensuring the caller sees a 0-byte read.
                cons.read_pos = cons.read_pos.wrapping_sub(1);
            }
            break;
        }

        if current.copyout(dst, &[ch]).is_err() {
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
pub(crate) unsafe fn consoleintr(mut c: u8) {
    let mut cons = CONS.lock();

    match c {
        // ^P is handled from the UART interrupt path; procdump reads only
        // lock-free atomic diagnostic fields.
        CTRL_P => procdump(),
        CTRL_U => {
            while cons.edit_pos != cons.commit_pos
                && cons.buf[cons.edit_pos.wrapping_sub(1) as usize % INPUT_BUF_SIZE] != b'\n'
            {
                cons.edit_pos = cons.edit_pos.wrapping_sub(1);
                // SAFETY: synchronous console echo from interrupt context.
                unsafe { cons_backspace() };
            }
        }
        CTRL_H | 0x7f => {
            if cons.edit_pos != cons.commit_pos {
                cons.edit_pos = cons.edit_pos.wrapping_sub(1);
                // SAFETY: synchronous console echo from interrupt context.
                unsafe { cons_backspace() };
            }
        }
        _ => {
            if c != 0 && cons.edit_pos.wrapping_sub(cons.read_pos) < INPUT_BUF_SIZE as u32 {
                if c == b'\r' {
                    c = b'\n';
                }

                // Echo the character back to the user.
                // SAFETY: synchronous console echo from interrupt context.
                unsafe { consputc(c) };

                // Store it for consoleread().
                let idx = (cons.edit_pos as usize) % INPUT_BUF_SIZE;
                cons.buf[idx] = c;
                cons.edit_pos = cons.edit_pos.wrapping_add(1);

                if c == b'\n'
                    || c == CTRL_D
                    || cons.edit_pos.wrapping_sub(cons.read_pos) == INPUT_BUF_SIZE as u32
                {
                    cons.commit_pos = cons.edit_pos;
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

    // SAFETY: device table initialization happens once during single-hart boot
    // before `STARTED` is published to other harts or user processes run.
    unsafe {
        let mut devs = [Devsw::NONE; NDEV];
        devs[CONSOLE as usize] = Devsw {
            read: Some(consoleread),
            write: Some(consolewrite),
        };
        init_devs(devs);
    }
}
