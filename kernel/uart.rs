//! Low-level driver for the 16550a UART.

use core::ffi::{c_int, c_void};
use core::ptr::{read_volatile, write_volatile};
use core::sync::atomic::{AtomicI32, Ordering};

use crate::printk::{is_panicked, is_panicking};
use crate::spinlock::{pop_off, push_off, SpinLock};

const UART0: usize = 0x1000_0000;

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
const LCR_EIGHT_BITS: u8 = 3 << 0;
const LCR_BAUD_LATCH: u8 = 1 << 7;
const LSR_RX_READY: u8 = 1 << 0;
const LSR_TX_IDLE: u8 = 1 << 5;

static TX_LOCK: SpinLock = SpinLock::new(b"uart\0");
static TX_BUSY: AtomicI32 = AtomicI32::new(0);
static TX_CHAN: u8 = 0;

extern "C" {
    fn sleep_prepare(chan: *mut c_void);
    fn sleep();
    fn wakeup(chan: *mut c_void);
    fn consoleintr(c: c_int);
}

#[inline]
fn tx_chan() -> *mut c_void {
    core::ptr::addr_of!(TX_CHAN) as *mut c_void
}

#[inline]
unsafe fn read_reg(reg: usize) -> u8 {
    unsafe { read_volatile((UART0 + reg) as *const u8) }
}

#[inline]
unsafe fn write_reg(reg: usize, value: u8) {
    unsafe { write_volatile((UART0 + reg) as *mut u8, value) };
}

#[no_mangle]
pub unsafe extern "C" fn uartinit() {
    unsafe {
        // Disable interrupts.
        write_reg(IER, 0x00);

        // Special mode to set baud rate.
        write_reg(LCR, LCR_BAUD_LATCH);

        // LSB and MSB for a baud rate of 38.4K.
        write_reg(0, 0x03);
        write_reg(1, 0x00);

        // Leave set-baud mode and use 8-bit, no-parity words.
        write_reg(LCR, LCR_EIGHT_BITS);

        // Reset and enable the FIFOs.
        write_reg(FCR, FCR_FIFO_ENABLE | FCR_FIFO_CLEAR);

        // Enable transmit and receive interrupts.
        write_reg(IER, IER_TX_ENABLE | IER_RX_ENABLE);
    }

    // TX_LOCK is statically initialized.
}

/// Transmit `buf[..n]` through the UART.
///
/// This may sleep and therefore must not be called from interrupt context.
#[no_mangle]
pub unsafe extern "C" fn uartwrite(buf: *const u8, n: c_int) {
    let mut guard = TX_LOCK.lock();

    let mut i = 0i32;
    while i < n {
        while TX_BUSY.load(Ordering::Relaxed) != 0 {
            // Wait for a UART interrupt to clear tx_busy.
            unsafe { sleep_prepare(tx_chan()) };
            drop(guard);
            unsafe { sleep() };
            guard = TX_LOCK.lock();
        }

        let c = unsafe { *buf.add(i as usize) };
        unsafe { write_reg(THR, c) };
        i += 1;
        TX_BUSY.store(1, Ordering::Relaxed);
    }

    drop(guard);
}

/// Write one byte synchronously, without interrupts.
///
/// Used by `printk` and by the console echo path.
#[no_mangle]
pub unsafe extern "C" fn uartputc_sync(c: c_int) {
    let panicking = unsafe { is_panicking() };

    if !panicking {
        unsafe { push_off() };
    }

    if unsafe { is_panicked() } {
        loop {
            core::hint::spin_loop();
        }
    }

    // Wait for the UART's transmit holding register to be empty.
    while unsafe { read_reg(LSR) } & LSR_TX_IDLE == 0 {
        core::hint::spin_loop();
    }
    unsafe { write_reg(THR, c as u8) };

    if !panicking {
        unsafe { pop_off() };
    }
}

/// Read one input byte, or -1 if none is available.
unsafe fn uartgetc() -> c_int {
    if unsafe { read_reg(LSR) } & LSR_RX_READY != 0 {
        unsafe { read_reg(RHR) as c_int }
    } else {
        -1
    }
}

/// Handle a UART interrupt.
#[no_mangle]
pub unsafe extern "C" fn uartintr() {
    // Acknowledge the interrupt.
    unsafe { read_reg(ISR) };

    {
        let _guard = TX_LOCK.lock();
        if unsafe { read_reg(LSR) } & LSR_TX_IDLE != 0 {
            // Transmission finished; wake up a waiting writer.
            TX_BUSY.store(0, Ordering::Relaxed);
            unsafe { wakeup(tx_chan()) };
        }
    }

    // Drain and process any incoming characters.
    loop {
        let c = unsafe { uartgetc() };
        if c == -1 {
            break;
        }
        unsafe { consoleintr(c) };
    }
}
