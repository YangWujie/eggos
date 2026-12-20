//! Low-level driver for the 16550a UART.

use crate::arch::mmio::Mmio;
use crate::dev::console::consoleintr;
use crate::dev::printk::{is_panicked, is_panicking};
use crate::param::UART0;
use crate::proc::cpu::{pop_off, push_off};
use crate::proc::process::CurrentProc;
use crate::proc::sched::{sleep, wakeup};
use crate::sync::spinlock::SpinLock;
use crate::sync::wait::WaitChannel;

const RHR: usize = 0; // receive holding register
const THR: usize = 0; // transmit holding register
const IER: usize = 1; // interrupt enable register
const FCR: usize = 2; // FIFO control register
const ISR: usize = 2; // interrupt status register
const LCR: usize = 3; // line control register
const LSR: usize = 5; // line status register

const IER_RX_ENABLE: u8 = 1 << 0;
const IER_TX_ENABLE: u8 = 1 << 1;
const FCR_FIFO_ENABLE: u8 = 1 << 0;
const FCR_FIFO_CLEAR: u8 = 3 << 1;
const LCR_EIGHT_BITS: u8 = 3;
const LCR_BAUD_LATCH: u8 = 1 << 7;
const LSR_RX_READY: u8 = 1 << 0;
const LSR_TX_IDLE: u8 = 1 << 5;

const UART: Mmio = Mmio::new(UART0);

static TX_BUSY: SpinLock<bool> = SpinLock::new_with("uart", false);
static TX_CHAN: u8 = 0;

#[inline]
fn tx_chan() -> WaitChannel {
    WaitChannel::from_ref(&TX_CHAN)
}

pub(crate) unsafe fn uartinit() {
    // Disable interrupts.
    UART.write_u8(IER, 0x00);

    // Special mode to set baud rate.
    UART.write_u8(LCR, LCR_BAUD_LATCH);

    // LSB and MSB for a baud rate of 38.4K.
    UART.write_u8(0, 0x03);
    UART.write_u8(1, 0x00);

    // Leave set-baud mode and use 8-bit, no-parity words.
    UART.write_u8(LCR, LCR_EIGHT_BITS);

    // Reset and enable the FIFOs.
    UART.write_u8(FCR, FCR_FIFO_ENABLE | FCR_FIFO_CLEAR);

    // Enable transmit and receive interrupts.
    UART.write_u8(IER, IER_TX_ENABLE | IER_RX_ENABLE);

    // TX_LOCK is statically initialized.
}

/// Transmit `buf` through the UART.
///
/// This may sleep and therefore must not be called from interrupt context.
/// The current-process token identifies the process context permitted to
/// sleep here.
pub(crate) fn uartwrite(_current: &CurrentProc, buf: &[u8]) {
    let mut busy = TX_BUSY.lock();

    for &c in buf {
        while *busy {
            // Wait for a UART interrupt to clear TX_BUSY.
            busy = sleep(tx_chan(), busy);
        }

        UART.write_u8(THR, c);
        *busy = true;
    }
}

/// Write one byte synchronously, without using interrupts.
///
/// Used by `printk` and by the console echo path. This busy-waits for the UART
/// transmitter and, except while panicking, temporarily disables interrupts
/// on the current hart. It does not serialize callers, so normal callers must
/// hold the appropriate console output lock.
pub(crate) fn uartputc_sync(c: u8) {
    let panicking = is_panicking();

    if !panicking {
        // SAFETY: tracks the current hart's nested interrupt-disable state.
        unsafe { push_off() };
    }

    if is_panicked() {
        loop {
            core::hint::spin_loop();
        }
    }

    // Wait for the UART's transmit holding register to be empty.
    while UART.read_u8(LSR) & LSR_TX_IDLE == 0 {
        core::hint::spin_loop();
    }
    UART.write_u8(THR, c);

    if !panicking {
        // SAFETY: balances push_off() above on the same hart.
        unsafe { pop_off() };
    }
}

/// Read one input byte, if one is available.
fn uartgetc() -> Option<u8> {
    if UART.read_u8(LSR) & LSR_RX_READY != 0 {
        Some(UART.read_u8(RHR))
    } else {
        None
    }
}

/// Handle a UART interrupt.
pub(crate) unsafe fn uartintr() {
    // Acknowledge the interrupt.
    UART.read_u8(ISR);

    {
        let mut busy = TX_BUSY.lock();
        if UART.read_u8(LSR) & LSR_TX_IDLE != 0 {
            // Transmission finished; wake up a waiting writer.
            *busy = false;
            wakeup(tx_chan());
        }
    }

    // Drain and process any incoming characters.
    while let Some(c) = uartgetc() {
        // SAFETY: interrupt context feeds received bytes to the console input
        // queue without sleeping while holding the UART state lock.
        unsafe { consoleintr(c) };
    }
}
