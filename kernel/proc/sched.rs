//! Scheduling, context switches, yield, and sleep/wakeup.

use core::arch::asm;
use core::ffi::c_int;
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
use crate::proc::process::{myproc, Context, CurrentProc, Proc, ProcSched, ProcState, PROCS};
use crate::sync::spinlock::SpinGuard;
use crate::sync::wait::WaitChannel;

static FIRST_FORKRET: AtomicBool = AtomicBool::new(true);

extern "C" {
    fn swtch(old: *mut Context, new: *const Context);

    static trampoline: u8;
    static userret: u8;
}

/// A locked process-table slot.
///
/// The lock can be explicitly disarmed across a context switch; the receiving
/// context then reconstructs the guard with `assume_locked`.
pub(super) struct ProcGuard {
    p: NonNull<Proc>,
    sched: SpinGuard<'static, ProcSched>,
}

impl ProcGuard {
    #[inline]
    fn sched(&self) -> &ProcSched {
        &self.sched
    }

    #[inline]
    fn sched_mut(&mut self) -> &mut ProcSched {
        &mut self.sched
    }

    pub(super) fn lock(p: NonNull<Proc>) -> Self {
        let sched = Proc::lock_at(p).lock();
        Self { p, sched }
    }

    pub(super) unsafe fn assume_locked(p: NonNull<Proc>) -> Self {
        // SAFETY: the caller transfers a held process lock across `swtch` on
        // this hart with interrupts disabled.
        let sched = unsafe { Proc::lock_at(p).assume_locked() };
        Self { p, sched }
    }

    /// Give up the guard without unlocking for the handoff across `swtch`.
    pub(super) fn disarm(self) {
        let Self { sched, .. } = self;
        sched.disarm();
    }

    #[inline]
    pub(super) fn ptr(&self) -> *mut Proc {
        self.p.as_ptr()
    }

    #[inline]
    pub(super) fn state(&self) -> ProcState {
        // Atomic field; the scheduling lock still serializes compound state
        // transitions and protects the other fields in `ProcSched`.
        // SAFETY: reads the atomic state field while this guard holds the scheduling lock.
        ProcState::from_u8(unsafe { (*self.p.as_ptr()).state.load(Ordering::Relaxed) })
    }

    #[inline]
    pub(super) fn set_state(&mut self, state: ProcState) {
        // SAFETY: stores the atomic state field while this guard holds the scheduling lock.
        unsafe {
            (*self.p.as_ptr())
                .state
                .store(state.as_u8(), Ordering::Relaxed);
        }
    }

    #[inline]
    pub(super) fn chan(&self) -> Option<WaitChannel> {
        self.sched().chan
    }

    #[inline]
    pub(super) fn set_chan(&mut self, chan: Option<WaitChannel>) {
        self.sched_mut().chan = chan;
    }

    #[inline]
    pub(super) fn killed(&self) -> bool {
        self.sched().killed
    }

    #[inline]
    pub(super) fn set_killed(&mut self, killed: bool) {
        self.sched_mut().killed = killed;
    }

    #[inline]
    pub(super) fn xstate(&self) -> c_int {
        self.sched().xstate
    }

    #[inline]
    pub(super) fn set_xstate(&mut self, xstate: c_int) {
        self.sched_mut().xstate = xstate;
    }

    #[inline]
    pub(super) fn pid(&self) -> c_int {
        // SAFETY: reads the atomic PID field of the locked process slot.
        unsafe { (*self.p.as_ptr()).pid.load(Ordering::Relaxed) }
    }

    #[inline]
    pub(super) fn set_pid(&mut self, pid: c_int) {
        // SAFETY: stores the atomic PID field of the locked process slot.
        unsafe { (*self.p.as_ptr()).pid.store(pid, Ordering::Relaxed) };
    }

    #[inline]
    pub(super) fn parent(&self) -> Option<NonNull<Proc>> {
        self.sched().parent
    }

    #[inline]
    pub(super) fn set_parent(&mut self, parent: Option<NonNull<Proc>>) {
        self.sched_mut().parent = parent;
    }

    #[inline]
    pub(super) fn set_context(&mut self, context: Context) {
        self.sched_mut().context = context;
    }

    #[inline]
    pub(super) fn context_ptr(&mut self) -> *mut Context {
        let sched: *mut ProcSched = self.sched_mut();
        // SAFETY: `self.sched` holds the scheduling lock, so `sched` points at
        // the live locked `ProcSched`; `context` is a valid field and the
        // pointer is used only for the context-switch handoff before disarm.
        unsafe { ptr::addr_of_mut!((*sched).context) }
    }
}

pub(crate) unsafe fn scheduler() -> ! {
    // SAFETY: selects the current hart's CPU slot for scheduler bookkeeping.
    let c = unsafe { mycpu().as_ptr() };
    // SAFETY: clears this hart's current process pointer while interrupts are disabled.
    unsafe { (*c).set_proc(None) };

    loop {
        // SAFETY: enables and then disables interrupts on the current hart to observe pending timer interrupts.
        unsafe {
            intr_on();
            intr_off();
        }

        let mut found = false;

        for p in PROCS.iter() {
            let mut guard = ProcGuard::lock(p);
            if guard.state() != ProcState::Runnable {
                continue;
            }

            guard.set_state(ProcState::Running);
            // SAFETY: records the selected process as this hart's current process under its lock.
            unsafe { (*c).set_proc(Some(p)) };
            let proc_context = guard.context_ptr();
            guard.disarm();
            // SAFETY: switches to the process context while its scheduling lock is handed off.
            unsafe {
                swtch(ptr::addr_of_mut!((*c).context), proc_context);
            }
            // SAFETY: reconstructs the process guard after the scheduler handoff; the lock was held across swtch.
            let guard = unsafe { ProcGuard::assume_locked(p) };
            // SAFETY: updates this hart's interrupt-enable and current-process fields after resuming.
            unsafe {
                (*c).set_intena(false);
                (*c).set_proc(None);
            }
            drop(guard);
            found = true;
        }

        if !found {
            // SAFETY: waits for an interrupt when no runnable process is available.
            unsafe { asm!("wfi", options(nomem, nostack)) };
        }
    }
}

pub(super) unsafe fn sched(mut guard: ProcGuard) -> ProcGuard {
    let p_slot = guard.p;
    // SAFETY: selects the current hart's CPU slot for scheduler context switching.
    let c = unsafe { mycpu().as_ptr() };

    // SAFETY: checks that the process scheduling lock is still held by this hart.
    if !unsafe { Proc::lock_at(p_slot).is_holding() } {
        panic!("sched p->lock");
    }
    // SAFETY: checks the current hart's nested interrupt-disable count.
    if unsafe { (*c).noff() } != 1 {
        panic!("sched locks");
    }
    if guard.state() == ProcState::Running {
        panic!("sched RUNNING");
    }
    // SAFETY: verifies interrupts are disabled before switching contexts.
    if unsafe { intr_get() } {
        panic!("sched interruptible");
    }

    // SAFETY: reads this hart's saved interrupt-enable state.
    let intena = unsafe { (*c).intena() };
    let proc_context = guard.context_ptr();
    guard.disarm();
    // SAFETY: switches to the scheduler context and restores this hart's state on resume.
    unsafe {
        swtch(proc_context, ptr::addr_of!((*c).context));
        let guard = ProcGuard::assume_locked(p_slot);
        // A process can resume on a different hart after a context switch.
        (*mycpu().as_ptr()).set_intena(intena);
        guard
    }
}

pub(crate) fn yield_now(current: &mut CurrentProc) {
    let mut guard = ProcGuard::lock(current.slot());
    guard.set_state(ProcState::Runnable);
    // SAFETY: schedules away from the current process with its scheduling lock held.
    let guard = unsafe { sched(guard) };
    drop(guard);
}

pub(crate) unsafe fn forkret() {
    // SAFETY: forkret runs as the newly scheduled current process.
    let mut current = unsafe { myproc() };

    // The scheduler transferred ownership of p->lock across swtch.
    {
        // SAFETY: reconstructs the process lock guard held across the context-switch handoff.
        let guard = unsafe { ProcGuard::assume_locked(current.slot()) };
        drop(guard);
    }

    if FIRST_FORKRET.swap(false, Ordering::Relaxed) {
        // SAFETY: initializes the filesystem once in the first user process context.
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
    // SAFETY: transmits the computed trampoline userret address into a callable function pointer.
    let f: UserRet = unsafe { core::mem::transmute(trampoline_userret as usize) };
    // SAFETY: enters the user trampoline return path with the new address-space satp.
    unsafe { f(satp) };
}

/// Atomically release `guard`, sleep on `chan`, and re-acquire the lock.
///
/// This is the single ambient sleep boundary: it resolves the current process
/// from the hart's CPU state, so it must only be called from process context.
/// No other spinlock may be held while calling it. The sleep registration and
/// scheduler entry check these invariants and panic if they are violated. The
/// call may return without sleeping if `chan` was cleared before scheduling,
/// for example by a wakeup or signal.
///
/// # Panics
///
/// Panics if there is no current process or if sleeping would violate the
/// scheduler's lock and interrupt invariants.
#[must_use = "the lock is re-acquired and released when the returned guard is dropped"]
pub(crate) fn sleep<'a, T>(chan: WaitChannel, guard: SpinGuard<'a, T>) -> SpinGuard<'a, T> {
    match sleep_impl(chan, guard, false) {
        Some(guard) => guard,
        None => unreachable!("uninterruptible sleep cannot be interrupted"),
    }
}

/// Atomically release `guard`, sleep on `chan`, and re-acquire the lock,
/// returning `None` without re-acquiring the lock if the current process is
/// killed.
///
/// This is like [`sleep`], but it returns `None` if the current process is
/// already killed or is killed while registering for or waking from sleep.
/// Callers should treat `None` as an error return; their spin lock is not held
/// in that case. Uninterruptible operations must keep using [`sleep`] so they
/// cannot busy-spin on a killed process during cleanup.
#[must_use = "the lock is re-acquired and released when the returned guard is dropped"]
pub(crate) fn sleep_interruptible<'a, T>(
    chan: WaitChannel,
    guard: SpinGuard<'a, T>,
) -> Option<SpinGuard<'a, T>> {
    sleep_impl(chan, guard, true)
}

fn sleep_impl<'a, T>(
    chan: WaitChannel,
    guard: SpinGuard<'a, T>,
    interruptible: bool,
) -> Option<SpinGuard<'a, T>> {
    {
        // SAFETY: sleep registration runs in current process context while
        // `guard` is held, so wakeups cannot be missed during registration.
        let current = unsafe { myproc() };
        let mut p = ProcGuard::lock(current.slot());
        if interruptible && p.killed() {
            return None;
        }
        p.set_chan(Some(chan));
    }
    let lock = guard.unlock();
    {
        // SAFETY: sleep entry runs in current process context after releasing
        // the sleep-lock guard.
        let current = unsafe { myproc() };
        let mut p = ProcGuard::lock(current.slot());
        if interruptible && p.killed() {
            p.set_chan(None);
            return None;
        }
        if p.chan().is_some() {
            p.set_state(ProcState::Sleeping);
            // SAFETY: enters the scheduler with the current process scheduling lock held.
            let mut p = unsafe { sched(p) };
            let killed = interruptible && p.killed();
            p.set_chan(None);
            if killed {
                return None;
            }
            drop(p);
        }
    }
    Some(lock.lock())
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
