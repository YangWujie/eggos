//! Per-hart CPU state and interrupt nesting.
//!
//! Each hart accesses only its own `Cpu` slot through `cpuid`/`mycpu`.
//! `push_off`/`pop_off` track nested interrupt-disable regions on this hart.

use core::cell::UnsafeCell;
use core::ffi::c_int;
use core::ptr::NonNull;

use crate::arch::riscv::{intr_get, intr_on, r_tp, rc_sstatus, SSTATUS_SIE};
use crate::param::NCPU;
use crate::proc::process::{Context, Proc};

#[derive(Clone, Copy)]
pub(super) struct Cpu {
    proc: Option<NonNull<Proc>>,
    pub(super) context: Context,
    noff: c_int,
    intena: bool,
}

impl Cpu {
    pub(super) const fn new() -> Self {
        Self {
            proc: None,
            context: Context::new(),
            noff: 0,
            intena: false,
        }
    }

    #[inline]
    pub(super) fn proc(&self) -> Option<NonNull<Proc>> {
        self.proc
    }

    #[inline]
    pub(super) fn set_proc(&mut self, proc: Option<NonNull<Proc>>) {
        self.proc = proc;
    }

    #[inline]
    pub(super) fn noff(&self) -> c_int {
        self.noff
    }

    #[inline]
    pub(super) fn intena(&self) -> bool {
        self.intena
    }

    #[inline]
    pub(super) fn set_intena(&mut self, intena: bool) {
        self.intena = intena;
    }

    /// Disable interrupts, tracking nested calls on this hart.
    #[inline]
    fn push_off(&mut self) {
        // SAFETY: reads the current hart's sstatus CSR while tracking nested interrupt masking.
        let old = (unsafe { rc_sstatus(SSTATUS_SIE) } & SSTATUS_SIE) != 0;
        if self.noff == 0 {
            self.intena = old;
        }
        self.noff += 1;
    }

    /// Re-enable interrupts when the outermost nested disable is undone.
    #[inline]
    fn pop_off(&mut self) {
        // SAFETY: checks the current hart's interrupt-enable state before re-enabling interrupts.
        if unsafe { intr_get() } {
            panic!("pop_off - interruptible");
        }
        if self.noff < 1 {
            panic!("pop_off");
        }

        self.noff -= 1;
        if self.noff == 0 && self.intena {
            // SAFETY: re-enables interrupts on the current hart after the outermost nested mask.
            unsafe { intr_on() };
        }
    }
}

struct CpuTable([UnsafeCell<Cpu>; NCPU]);

// SAFETY: each Cpu slot is accessed only by the hart whose hartid selects it.
unsafe impl Sync for CpuTable {}

impl CpuTable {
    fn get(&self, id: usize) -> NonNull<Cpu> {
        if id >= NCPU {
            panic!("cpuid out of range");
        }
        NonNull::new(self.0[id].get()).expect("cpu slot")
    }
}

static CPUS: CpuTable = CpuTable([const { UnsafeCell::new(Cpu::new()) }; NCPU]);

pub(crate) unsafe fn cpuid() -> c_int {
    // SAFETY: reads the current hart's tp register via the cpuid wrapper.
    unsafe { r_tp() as c_int }
}

pub(super) unsafe fn mycpu() -> NonNull<Cpu> {
    // SAFETY: reads the current hart id from tp to select its CPU slot.
    let id = unsafe { cpuid() } as usize;
    CPUS.get(id)
}

pub(crate) unsafe fn push_off() {
    // SAFETY: the selected Cpu slot belongs exclusively to the current hart while interrupts are disabled.
    let cpu = unsafe { &mut *mycpu().as_ptr() };
    cpu.push_off();
}

pub(crate) unsafe fn pop_off() {
    // SAFETY: the selected Cpu slot belongs exclusively to the current hart while interrupts are disabled.
    let cpu = unsafe { &mut *mycpu().as_ptr() };
    cpu.pop_off();
}
