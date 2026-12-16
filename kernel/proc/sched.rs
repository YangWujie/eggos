//! Scheduling, context switches, yield, and sleep/wakeup.

use core::arch::asm;
use core::ffi::c_int;
use core::marker::PhantomData;
use core::ptr::{self, NonNull};
use core::sync::atomic::{AtomicBool, Ordering};

use crate::arch::riscv::{intr_get, intr_off, intr_on};
use crate::arch::trap::prepare_return;
use crate::fs::vfs::fsinit;
use crate::fs_layout::ROOTDEV;
use crate::mm::kalloc::PhysPage;
use crate::param::TRAMPOLINE;
use crate::proc::cpu::mycpu;
use crate::proc::exec::{load, ExecArgs};
use crate::proc::process::{myproc, CurrentProc, Proc, ProcState, PROCS};
use crate::sync::wait::WaitChannel;

static FIRST_FORKRET: AtomicBool = AtomicBool::new(true);

extern "C" {
    fn swtch(old: *mut Context, new: *const Context);

    static trampoline: u8;
    static userret: u8;
}

use crate::proc::process::Context;

/// A locked process-table slot.
///
/// The lock can be explicitly disarmed across a context switch; the receiving
/// context then reconstructs the guard with `assume_locked`.
pub(super) struct ProcGuard {
    p: NonNull<Proc>,
    _not_send: PhantomData<*mut ()>,
}

impl ProcGuard {
    pub(super) fn lock(p: NonNull<Proc>) -> Self {
        unsafe { Proc::lock_at(p).acquire_raw() };
        Self {
            p,
            _not_send: PhantomData,
        }
    }

    pub(super) unsafe fn assume_locked(p: NonNull<Proc>) -> Self {
        if !unsafe { Proc::lock_at(p).is_holding() } {
            panic!("ProcGuard::assume_locked: lock not held");
        }
        Self {
            p,
            _not_send: PhantomData,
        }
    }

    /// Give up the guard without unlocking for the handoff across `swtch`.
    pub(super) fn disarm(self) {
        if !unsafe { Proc::lock_at(self.p).is_holding() } {
            panic!("ProcGuard::disarm: lock not held");
        }
        core::mem::forget(self);
    }

    #[inline]
    pub(super) fn ptr(&self) -> *mut Proc {
        self.p.as_ptr()
    }

    #[inline]
    pub(super) fn state(&self) -> ProcState {
        unsafe { (*self.p.as_ptr()).state }
    }

    #[inline]
    pub(super) fn set_state(&mut self, state: ProcState) {
        unsafe { (*self.p.as_ptr()).state = state };
    }

    #[inline]
    pub(super) fn chan(&self) -> Option<WaitChannel> {
        unsafe { (*self.p.as_ptr()).chan }
    }

    #[inline]
    pub(super) fn set_chan(&mut self, chan: Option<WaitChannel>) {
        unsafe { (*self.p.as_ptr()).chan = chan };
    }

    #[inline]
    pub(super) fn killed(&self) -> bool {
        unsafe { (*self.p.as_ptr()).killed }
    }

    #[inline]
    pub(super) fn set_killed(&mut self, killed: bool) {
        unsafe { (*self.p.as_ptr()).killed = killed };
    }

    #[inline]
    pub(super) fn xstate(&self) -> c_int {
        unsafe { (*self.p.as_ptr()).xstate }
    }

    #[inline]
    pub(super) fn set_xstate(&mut self, xstate: c_int) {
        unsafe { (*self.p.as_ptr()).xstate = xstate };
    }

    #[inline]
    pub(super) fn pid(&self) -> c_int {
        unsafe { (*self.p.as_ptr()).pid }
    }

    #[inline]
    pub(super) fn set_pid(&mut self, pid: c_int) {
        unsafe { (*self.p.as_ptr()).pid = pid };
    }

    #[inline]
    pub(super) fn parent(&self) -> Option<NonNull<Proc>> {
        unsafe { (*self.p.as_ptr()).parent }
    }

    #[inline]
    pub(super) fn set_parent(&mut self, parent: Option<NonNull<Proc>>) {
        unsafe { (*self.p.as_ptr()).parent = parent };
    }
}

impl Drop for ProcGuard {
    fn drop(&mut self) {
        unsafe { Proc::lock_at(self.p).release_raw() };
    }
}

pub(crate) unsafe fn scheduler() -> ! {
    let c = unsafe { mycpu().as_ptr() };
    unsafe { (*c).set_proc(None) };

    loop {
        unsafe {
            intr_on();
            intr_off();
        }

        let mut found = false;

        for p in PROCS.iter() {
            let p_ptr = p.as_ptr();
            let mut guard = ProcGuard::lock(p);
            if guard.state() != ProcState::Runnable {
                continue;
            }

            guard.set_state(ProcState::Running);
            unsafe { (*c).set_proc(Some(p)) };
            guard.disarm();
            unsafe {
                swtch(
                    ptr::addr_of_mut!((*c).context),
                    ptr::addr_of!((*p_ptr).context),
                );
            }
            let guard = unsafe { ProcGuard::assume_locked(p) };
            unsafe {
                (*c).set_intena(false);
                (*c).set_proc(None);
            }
            drop(guard);
            found = true;
        }

        if !found {
            unsafe { asm!("wfi", options(nomem, nostack)) };
        }
    }
}

pub(super) unsafe fn sched(guard: ProcGuard) -> ProcGuard {
    let p = guard.ptr();
    let p_slot = guard.p;
    let c = unsafe { mycpu().as_ptr() };

    if !unsafe { Proc::lock_at(p_slot).is_holding() } {
        panic!("sched p->lock");
    }
    if unsafe { (*c).noff() } != 1 {
        panic!("sched locks");
    }
    if guard.state() == ProcState::Running {
        panic!("sched RUNNING");
    }
    if unsafe { intr_get() } {
        panic!("sched interruptible");
    }

    let intena = unsafe { (*c).intena() };
    guard.disarm();
    unsafe {
        swtch(ptr::addr_of_mut!((*p).context), ptr::addr_of!((*c).context));
        let guard = ProcGuard::assume_locked(p_slot);
        // A process can resume on a different hart after a context switch.
        (*mycpu().as_ptr()).set_intena(intena);
        guard
    }
}

pub(crate) fn yield_now(current: &mut CurrentProc) {
    let mut guard = ProcGuard::lock(current.slot());
    guard.set_state(ProcState::Runnable);
    let guard = unsafe { sched(guard) };
    drop(guard);
}

pub(crate) unsafe fn forkret() {
    // SAFETY: forkret runs as the newly scheduled current process.
    let mut current = unsafe { myproc() };

    // The scheduler transferred ownership of p->lock across swtch.
    {
        let guard = unsafe { ProcGuard::assume_locked(current.slot()) };
        drop(guard);
    }

    if FIRST_FORKRET.swap(false, Ordering::Relaxed) {
        unsafe { fsinit(ROOTDEV as c_int) };

        let mut init_arg = PhysPage::alloc().expect("init argv page");
        let init_cstr = b"/init\0";
        init_arg.bytes_mut()[..init_cstr.len()].copy_from_slice(init_cstr);
        let mut argv = ExecArgs::new();
        argv.push(init_arg).expect("init argv");
        let argc = load(&mut current, b"/init", &argv).unwrap_or(-1);
        current.trapframe_mut().a0 = argc as u64;
        if argc == -1 {
            panic!("exec");
        }
    }

    prepare_return(&mut current);

    let satp = current.make_satp();
    let trampoline_addr = ptr::addr_of!(trampoline) as u64;
    let userret_addr = ptr::addr_of!(userret) as u64;
    let trampoline_userret = TRAMPOLINE + (userret_addr - trampoline_addr);
    type UserRet = unsafe extern "C" fn(u64) -> !;
    let f: UserRet = unsafe { core::mem::transmute(trampoline_userret as usize) };
    unsafe { f(satp) };
}

pub(crate) unsafe fn sleep_prepare(chan: WaitChannel) {
    let current = unsafe { myproc() };
    let mut guard = ProcGuard::lock(current.slot());
    guard.set_chan(Some(chan));
}

pub(crate) unsafe fn sleep() {
    let current = unsafe { myproc() };
    let mut guard = ProcGuard::lock(current.slot());
    if guard.chan().is_none() {
        return;
    }
    guard.set_state(ProcState::Sleeping);
    let guard = unsafe { sched(guard) };
    drop(guard);
}

pub(crate) fn wakeup(chan: WaitChannel) {
    for p in PROCS.iter() {
        let mut guard = ProcGuard::lock(p);
        if guard.chan() == Some(chan) {
            guard.set_chan(None);
            if guard.state() == ProcState::Sleeping {
                guard.set_state(ProcState::Runnable);
            }
        }
    }
}
