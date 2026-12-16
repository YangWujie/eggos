//! Processes, scheduling, and sleep/wakeup.
//!
//! # Safety invariants
//!
//! Process slots live in the static `PROCS` table. Scheduling fields are
//! accessed through `ProcGuard` while the slot's spin lock is held; process
//! fields are accessed through `CurrentProc` only by the owning process.
//! Raw context/assembly calls (`swtch`, trap return) only run with the current
//! process lock owned across the context switch and interrupts disabled.

use core::arch::asm;
use core::cell::UnsafeCell;
use core::ffi::c_int;
use core::marker::PhantomData;
use core::ptr::{self, NonNull};
use core::sync::atomic::{AtomicBool, AtomicI32, AtomicPtr, Ordering};

use crate::arch::riscv::{
    intr_get, intr_off, intr_on, r_tp, rc_sstatus, PGSIZE, PTE_R, PTE_W, SSTATUS_SIE,
};
use crate::arch::trap::prepare_return;
use crate::error::{Errno, KResult};
use crate::fs::file::FileRef;
use crate::fs::log::Txn;
use crate::fs::vfs::{fsinit, namei_root, InodeRef};
use crate::fs_layout::ROOTDEV;
use crate::kprintln;
use crate::mm::kalloc::PhysPage;
use crate::mm::vm::{PageTable, UserAddr, UserSpace};
use crate::param::{kstack, NCPU, NOFILE, NPROC, TRAMPOLINE, TRAPFRAME};
use crate::proc::exec::{load, ExecArgs};
use crate::string::{copy_cstr, cstr_as_str};
use crate::sync::spinlock::SpinLock;
use crate::sync::wait::WaitChannel;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProcState {
    Unused,
    Used,
    Sleeping,
    Runnable,
    Running,
    Zombie,
}

impl ProcState {
    fn as_str(self) -> &'static str {
        match self {
            Self::Unused => "unused",
            Self::Used => "used",
            Self::Sleeping => "sleep ",
            Self::Runnable => "runble",
            Self::Running => "run   ",
            Self::Zombie => "zombie",
        }
    }
}

const TRAPFRAME_SIZE: usize = 288;

#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct Context {
    ra: u64,
    sp: u64,
    s0: u64,
    s1: u64,
    s2: u64,
    s3: u64,
    s4: u64,
    s5: u64,
    s6: u64,
    s7: u64,
    s8: u64,
    s9: u64,
    s10: u64,
    s11: u64,
}

impl Context {
    const fn new() -> Self {
        Self {
            ra: 0,
            sp: 0,
            s0: 0,
            s1: 0,
            s2: 0,
            s3: 0,
            s4: 0,
            s5: 0,
            s6: 0,
            s7: 0,
            s8: 0,
            s9: 0,
            s10: 0,
            s11: 0,
        }
    }
}

#[repr(C)]
// Layout matches trampoline.S; not every saved register is read in Rust.
#[allow(dead_code)]
pub struct Trapframe {
    pub(crate) kernel_satp: u64,
    pub(crate) kernel_sp: u64,
    pub(crate) kernel_trap: u64,
    pub(crate) epc: u64,
    pub(crate) kernel_hartid: u64,
    pub(crate) ra: u64,
    pub(crate) sp: u64,
    pub(crate) gp: u64,
    pub(crate) tp: u64,
    pub(crate) t0: u64,
    pub(crate) t1: u64,
    pub(crate) t2: u64,
    pub(crate) s0: u64,
    pub(crate) s1: u64,
    pub(crate) a0: u64,
    pub(crate) a1: u64,
    pub(crate) a2: u64,
    pub(crate) a3: u64,
    pub(crate) a4: u64,
    pub(crate) a5: u64,
    pub(crate) a6: u64,
    pub(crate) a7: u64,
    pub(crate) s2: u64,
    pub(crate) s3: u64,
    pub(crate) s4: u64,
    pub(crate) s5: u64,
    pub(crate) s6: u64,
    pub(crate) s7: u64,
    pub(crate) s8: u64,
    pub(crate) s9: u64,
    pub(crate) s10: u64,
    pub(crate) s11: u64,
    pub(crate) t3: u64,
    pub(crate) t4: u64,
    pub(crate) t5: u64,
    pub(crate) t6: u64,
}

/// Owned page holding a process's trapframe.
pub(crate) struct TrapframePage {
    page: PhysPage,
}

impl TrapframePage {
    fn alloc() -> Option<Self> {
        Some(Self {
            page: PhysPage::alloc()?,
        })
    }

    #[inline]
    pub(crate) fn page_addr(&self) -> u64 {
        self.page.addr()
    }

    #[inline]
    fn frame(&self) -> &Trapframe {
        unsafe { &*self.page.as_ptr().cast::<Trapframe>() }
    }

    #[inline]
    fn frame_mut(&mut self) -> &mut Trapframe {
        unsafe { &mut *self.page.as_ptr().cast::<Trapframe>() }
    }

    fn copy_from(&mut self, src: &TrapframePage) {
        let len = core::mem::size_of::<Trapframe>();
        self.page.bytes_mut()[..len].copy_from_slice(&src.page.bytes()[..len]);
    }
}

// Process slots are laid out for raw scheduler access and assembly context.
#[allow(dead_code)]
pub struct Proc {
    lock: SpinLock,
    state: ProcState,
    chan: Option<WaitChannel>,
    killed: bool,
    xstate: c_int,
    pid: c_int,
    parent: Option<NonNull<Proc>>,
    kstack: u64,
    space: Option<UserSpace>,
    trapframe: Option<TrapframePage>,
    context: Context,
    ofile: [Option<FileRef>; NOFILE],
    cwd: Option<InodeRef>,
    name: [u8; 16],
}

impl Proc {
    const fn new() -> Self {
        Self {
            lock: SpinLock::new(b"proc\0"),
            state: ProcState::Unused,
            chan: None,
            killed: false,
            xstate: 0,
            pid: 0,
            parent: None,
            kstack: 0,
            space: None,
            trapframe: None,
            context: Context::new(),
            ofile: [const { None }; NOFILE],
            cwd: None,
            name: [0; 16],
        }
    }

    /// Borrow the embedded spin lock for a process slot.
    #[inline]
    fn lock_at(p: NonNull<Proc>) -> &'static SpinLock {
        // SAFETY: process slots live in the static `PROCS` table for the
        // lifetime of the kernel.
        unsafe { &*ptr::addr_of!((*p.as_ptr()).lock) }
    }
}

/// A handle to the currently running process.
///
/// Process-owned fields are only accessed through this handle. Scheduling
/// fields remain behind `ProcGuard`. The handle is move-only because mutable
/// accessors hand out references to process-owned fields.
pub(crate) struct CurrentProc {
    p: NonNull<Proc>,
}

impl CurrentProc {
    #[inline]
    fn slot(&self) -> NonNull<Proc> {
        self.p
    }

    #[inline]
    fn ptr(&self) -> *mut Proc {
        self.p.as_ptr()
    }

    #[inline]
    pub(crate) fn pid(&self) -> c_int {
        unsafe { (*self.ptr()).pid }
    }

    #[inline]
    fn space(&self) -> &UserSpace {
        unsafe { (*self.ptr()).space.as_ref().expect("process user space") }
    }

    #[inline]
    fn space_mut(&mut self) -> &mut UserSpace {
        unsafe { (*self.ptr()).space.as_mut().expect("process user space") }
    }

    #[inline]
    pub(crate) fn sz(&self) -> u64 {
        self.space().sz()
    }

    #[inline]
    pub(crate) fn set_sz(&mut self, sz: u64) {
        self.space_mut().set_sz(sz);
    }

    #[inline]
    pub(crate) fn make_satp(&self) -> u64 {
        self.space().make_satp()
    }

    #[inline]
    pub(crate) fn copyout(&mut self, dst: UserAddr, src: &[u8]) -> KResult<()> {
        self.space_mut().copyout(dst, src)
    }

    #[inline]
    pub(crate) fn copyin(&mut self, src: UserAddr, dst: &mut [u8]) -> KResult<()> {
        self.space_mut().copyin(src, dst)
    }

    #[inline]
    pub(crate) fn copyinstr(&mut self, src: UserAddr, dst: &mut [u8]) -> KResult<()> {
        self.space_mut().copyinstr(src, dst)
    }

    #[inline]
    pub(crate) fn vmfault(&mut self, va: u64, read: bool) -> Option<u64> {
        self.space_mut().vmfault(va, read)
    }

    /// Install a new user address space, dropping the previous one.
    ///
    /// The kernel executes on the kernel page table during `exec`, so the old
    /// user mappings are not active when they are freed here.
    pub(crate) fn install_space(&mut self, space: UserSpace) {
        let old = unsafe { (*self.ptr()).space.replace(space) };
        drop(old);
    }

    #[inline]
    pub(crate) fn trapframe_page(&self) -> &TrapframePage {
        unsafe { (*self.ptr()).trapframe.as_ref().expect("process trapframe") }
    }

    #[inline]
    pub(crate) fn trapframe(&self) -> &Trapframe {
        self.trapframe_page().frame()
    }

    #[inline]
    pub(crate) fn trapframe_mut(&mut self) -> &mut Trapframe {
        unsafe {
            (*self.ptr())
                .trapframe
                .as_mut()
                .expect("process trapframe")
                .frame_mut()
        }
    }

    #[inline]
    pub(crate) fn kstack(&self) -> u64 {
        unsafe { (*self.ptr()).kstack }
    }

    #[inline]
    pub(crate) fn dup_cwd(&self) -> Option<InodeRef> {
        unsafe { (*self.ptr()).cwd.as_ref().map(InodeRef::dup) }
    }

    #[inline]
    pub(crate) fn take_cwd(&mut self) -> Option<InodeRef> {
        unsafe { (*self.ptr()).cwd.take() }
    }

    #[inline]
    pub(crate) fn replace_cwd(&mut self, cwd: Option<InodeRef>) -> Option<InodeRef> {
        unsafe { core::mem::replace(&mut (*self.ptr()).cwd, cwd) }
    }

    #[inline]
    pub(crate) fn name(&self) -> &[u8] {
        unsafe { &(*self.ptr()).name }
    }

    pub(crate) fn set_name(&mut self, name: &[u8]) {
        let dst = unsafe { &mut (*self.ptr()).name };
        dst.fill(0);
        let len = core::cmp::min(name.len(), dst.len() - 1);
        dst[..len].copy_from_slice(&name[..len]);
    }

    pub(crate) fn fd_get(&self, fd: c_int) -> Option<FileRef> {
        if fd < 0 || fd as usize >= NOFILE {
            return None;
        }
        unsafe { (*self.ptr()).ofile[fd as usize].as_ref().map(FileRef::dup) }
    }

    pub(crate) fn fd_take(&mut self, fd: c_int) -> Option<FileRef> {
        if fd < 0 || fd as usize >= NOFILE {
            return None;
        }
        unsafe { (*self.ptr()).ofile[fd as usize].take() }
    }

    /// Find a free descriptor number in this process, if any.
    pub(crate) fn find_free_fd(&self) -> Option<usize> {
        let p = self.ptr();
        let mut fd = 0usize;
        while fd < NOFILE {
            // SAFETY: `self` is the current process and owns its fd table.
            if unsafe { (*p).ofile[fd].is_none() } {
                return Some(fd);
            }
            fd += 1;
        }
        None
    }

    /// Install `f` at a descriptor previously found free with [`Self::find_free_fd`].
    ///
    /// # Panics
    ///
    /// Panics if `fd` is out of range or no longer free. Only the owning
    /// process mutates its fd table, so a checked-free fd stays free until
    /// installation in `sys_open`'s no-other-fd-mutation window.
    pub(crate) fn fd_install_at(&mut self, fd: usize, f: FileRef) {
        if fd >= NOFILE {
            panic!("fd_install_at: bad fd");
        }
        let p = self.ptr();
        // SAFETY: `self` is the current process and owns its fd table.
        if unsafe { (*p).ofile[fd].is_some() } {
            panic!("fd_install_at: fd occupied");
        }
        // SAFETY: as above, and the fd was checked free immediately before.
        unsafe { (*p).ofile[fd] = Some(f) };
    }

    pub(crate) fn fd_install(&mut self, f: FileRef) -> Option<c_int> {
        let p = self.ptr();
        let mut fd = 0usize;
        while fd < NOFILE {
            if unsafe { (*p).ofile[fd].as_ref() }.is_none() {
                unsafe { (*p).ofile[fd] = Some(f) };
                return Some(fd as c_int);
            }
            fd += 1;
        }
        drop(f);
        None
    }

    pub(crate) fn killed(&self) -> bool {
        let guard = ProcGuard::lock(self.slot());
        guard.killed()
    }

    pub(crate) fn set_killed(&self) {
        let mut guard = ProcGuard::lock(self.slot());
        guard.set_killed(true);
    }
}

#[derive(Clone, Copy)]
struct Cpu {
    proc: Option<NonNull<Proc>>,
    context: Context,
    noff: c_int,
    intena: bool,
}

impl Cpu {
    const fn new() -> Self {
        Self {
            proc: None,
            context: Context::new(),
            noff: 0,
            intena: false,
        }
    }

    #[inline]
    fn proc(&self) -> Option<NonNull<Proc>> {
        self.proc
    }

    #[inline]
    fn set_proc(&mut self, proc: Option<NonNull<Proc>>) {
        self.proc = proc;
    }

    #[inline]
    fn noff(&self) -> c_int {
        self.noff
    }

    #[inline]
    fn intena(&self) -> bool {
        self.intena
    }

    #[inline]
    fn set_intena(&mut self, intena: bool) {
        self.intena = intena;
    }

    /// Disable interrupts, tracking nested calls on this hart.
    #[inline]
    fn push_off(&mut self) {
        let old = (unsafe { rc_sstatus(SSTATUS_SIE) } & SSTATUS_SIE) != 0;
        if self.noff == 0 {
            self.intena = old;
        }
        self.noff += 1;
    }

    /// Re-enable interrupts when the outermost nested disable is undone.
    #[inline]
    fn pop_off(&mut self) {
        if unsafe { intr_get() } {
            panic!("pop_off - interruptible");
        }
        if self.noff < 1 {
            panic!("pop_off");
        }

        self.noff -= 1;
        if self.noff == 0 && self.intena {
            unsafe { intr_on() };
        }
    }
}

const _: () = assert!(core::mem::size_of::<Context>() == 112);
const _: () = assert!(core::mem::size_of::<Trapframe>() == TRAPFRAME_SIZE);
const _: () = assert!(core::mem::offset_of!(Trapframe, sp) == 48);
const _: () = assert!(core::mem::offset_of!(Trapframe, a0) == 112);
const _: () = assert!(core::mem::offset_of!(Trapframe, a1) == 120);
const _: () = assert!(core::mem::offset_of!(Trapframe, a7) == 168);

struct ProcTable([UnsafeCell<Proc>; NPROC]);

// SAFETY: each process's lock serializes cross-hart access to its scheduling
// fields (state, chan, killed, xstate, parent). Process-owned fields are only
// accessed by the owning process or while the process lock is held.
unsafe impl Sync for ProcTable {}

impl ProcTable {
    fn iter(&self) -> impl Iterator<Item = NonNull<Proc>> + '_ {
        self.0
            .iter()
            .map(|slot| NonNull::new(slot.get()).expect("proc slot"))
    }
}

static PROCS: ProcTable = ProcTable([const { UnsafeCell::new(Proc::new()) }; NPROC]);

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

static INITPROC: AtomicPtr<Proc> = AtomicPtr::new(ptr::null_mut());
static NEXT_PID: AtomicI32 = AtomicI32::new(1);
static WAIT_LOCK: SpinLock = SpinLock::new(b"wait_lock\0");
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
struct ProcGuard {
    p: NonNull<Proc>,
    _not_send: PhantomData<*mut ()>,
}

impl ProcGuard {
    fn lock(p: NonNull<Proc>) -> Self {
        unsafe { Proc::lock_at(p).acquire_raw() };
        Self {
            p,
            _not_send: PhantomData,
        }
    }

    unsafe fn assume_locked(p: NonNull<Proc>) -> Self {
        if !unsafe { Proc::lock_at(p).is_holding() } {
            panic!("ProcGuard::assume_locked: lock not held");
        }
        Self {
            p,
            _not_send: PhantomData,
        }
    }

    /// Give up the guard without unlocking for the handoff across `swtch`.
    fn disarm(self) {
        if !unsafe { Proc::lock_at(self.p).is_holding() } {
            panic!("ProcGuard::disarm: lock not held");
        }
        core::mem::forget(self);
    }

    #[inline]
    fn ptr(&self) -> *mut Proc {
        self.p.as_ptr()
    }

    #[inline]
    fn state(&self) -> ProcState {
        unsafe { (*self.p.as_ptr()).state }
    }

    #[inline]
    fn set_state(&mut self, state: ProcState) {
        unsafe { (*self.p.as_ptr()).state = state };
    }

    #[inline]
    fn chan(&self) -> Option<WaitChannel> {
        unsafe { (*self.p.as_ptr()).chan }
    }

    #[inline]
    fn set_chan(&mut self, chan: Option<WaitChannel>) {
        unsafe { (*self.p.as_ptr()).chan = chan };
    }

    #[inline]
    fn killed(&self) -> bool {
        unsafe { (*self.p.as_ptr()).killed }
    }

    #[inline]
    fn set_killed(&mut self, killed: bool) {
        unsafe { (*self.p.as_ptr()).killed = killed };
    }

    #[inline]
    fn xstate(&self) -> c_int {
        unsafe { (*self.p.as_ptr()).xstate }
    }

    #[inline]
    fn set_xstate(&mut self, xstate: c_int) {
        unsafe { (*self.p.as_ptr()).xstate = xstate };
    }

    #[inline]
    fn pid(&self) -> c_int {
        unsafe { (*self.p.as_ptr()).pid }
    }

    #[inline]
    fn set_pid(&mut self, pid: c_int) {
        unsafe { (*self.p.as_ptr()).pid = pid };
    }

    #[inline]
    fn parent(&self) -> Option<NonNull<Proc>> {
        unsafe { (*self.p.as_ptr()).parent }
    }

    #[inline]
    fn set_parent(&mut self, parent: Option<NonNull<Proc>>) {
        unsafe { (*self.p.as_ptr()).parent = parent };
    }
}

impl Drop for ProcGuard {
    fn drop(&mut self) {
        unsafe { Proc::lock_at(self.p).release_raw() };
    }
}

pub(crate) unsafe fn proc_mapstacks(kpgtbl: &PageTable) {
    let mut i = 0usize;
    while i < NPROC {
        let Some(page) = PhysPage::alloc() else {
            panic!("kalloc");
        };
        let va = kstack(i);
        unsafe { kpgtbl.kvmmap(va, page.into_addr(), PGSIZE, (PTE_R | PTE_W) as c_int) };
        i += 1;
    }
}

pub(crate) unsafe fn procinit() {
    for (i, p) in PROCS.iter().enumerate() {
        let p = p.as_ptr();
        unsafe {
            (*p).state = ProcState::Unused;
            (*p).kstack = kstack(i);
        }
    }
}

pub(crate) unsafe fn cpuid() -> c_int {
    unsafe { r_tp() as c_int }
}

unsafe fn mycpu() -> NonNull<Cpu> {
    let id = unsafe { cpuid() } as usize;
    CPUS.get(id)
}

pub(crate) unsafe fn push_off() {
    let cpu = unsafe { &mut *mycpu().as_ptr() };
    cpu.push_off();
}

pub(crate) unsafe fn pop_off() {
    let cpu = unsafe { &mut *mycpu().as_ptr() };
    cpu.pop_off();
}

/// Return the process currently running on this hart, if any.
///
/// # Safety
///
/// Must be called in kernel context on an initialized hart. Each call creates
/// a fresh handle to the same process; callers must not hold conflicting
/// `&mut` borrows obtained through multiple handles simultaneously, or across
/// scheduling points where process-owned state can change.
pub(crate) unsafe fn try_myproc() -> Option<CurrentProc> {
    unsafe { push_off() };
    let p = unsafe { (*mycpu().as_ptr()).proc() };
    unsafe { pop_off() };
    p.map(|p| CurrentProc { p })
}

/// Return the process currently running on this hart.
///
/// # Safety
///
/// Same requirements as [`try_myproc`], except a process must currently be
/// running; the returned handle aliases the same process as any other live
/// `CurrentProc` handle, so mutable accesses must not overlap.
pub(crate) unsafe fn myproc() -> CurrentProc {
    unsafe { try_myproc() }.expect("myproc: no current process")
}

fn allocpid() -> c_int {
    NEXT_PID.fetch_add(1, Ordering::Relaxed)
}

unsafe fn allocproc() -> Option<ProcGuard> {
    for p in PROCS.iter() {
        let p = p.as_ptr();
        let mut guard = ProcGuard::lock(NonNull::new(p).expect("proc slot"));
        if guard.state() != ProcState::Unused {
            continue;
        }

        guard.set_pid(allocpid());
        guard.set_state(ProcState::Used);

        let Some(trapframe) = TrapframePage::alloc() else {
            unsafe { freeproc(&mut guard) };
            return None;
        };

        let Some(space) = (unsafe { UserSpace::new(&trapframe) }) else {
            unsafe { freeproc(&mut guard) };
            return None;
        };
        unsafe {
            (*p).trapframe = Some(trapframe);
            (*p).space = Some(space);
            (*p).context = Context::new();
            (*p).context.ra = forkret as *const () as u64;
            (*p).context.sp = (*p).kstack + PGSIZE;
        }

        return Some(guard);
    }

    None
}

unsafe fn freeproc(guard: &mut ProcGuard) {
    let p = guard.ptr();
    drop(unsafe { (*p).space.take() });
    drop(unsafe { (*p).trapframe.take() });

    // SAFETY: the process slot is locked and no references to its owned fields
    // remain after the space and trapframe were taken above.
    unsafe { (*p).name[0] = 0 };
    guard.set_pid(0);
    guard.set_chan(None);
    guard.set_killed(false);
    guard.set_xstate(0);
    guard.set_state(ProcState::Unused);
}

pub(crate) unsafe fn userinit() {
    let Some(mut guard) = (unsafe { allocproc() }) else {
        panic!("userinit: allocproc");
    };
    let p = guard.ptr();
    INITPROC.store(p, Ordering::Release);

    unsafe {
        (*p).cwd = namei_root(b"/");
    }
    guard.set_state(ProcState::Runnable);
}

pub(crate) fn growproc(current: &mut CurrentProc, n: c_int) -> KResult<()> {
    if n > 0 {
        let Some(newsz) = current.sz().checked_add(n as u64) else {
            return Err(Errno::Inval);
        };
        if newsz > TRAPFRAME {
            return Err(Errno::Inval);
        }
        current.space_mut().uvmalloc(newsz, PTE_W as c_int)?;
    } else if n < 0 {
        let shrink = (n as i64).unsigned_abs();
        let sz = current.sz();
        if shrink <= sz {
            current.space_mut().uvmdealloc(sz - shrink);
        }
    }

    Ok(())
}

pub(crate) fn fork(current: &mut CurrentProc) -> KResult<c_int> {
    let parent_slot = current.slot();
    let Some(mut np_guard) = (unsafe { allocproc() }) else {
        return Err(Errno::NoMem);
    };
    let np = np_guard.ptr();

    let parent_space = current.space();
    let child_space = unsafe { (*np).space.as_mut().expect("child user space") };
    if parent_space.uvmcopy(child_space).is_err() {
        unsafe { freeproc(&mut np_guard) };
        return Err(Errno::NoMem);
    }

    {
        let parent_tf = current.trapframe_page();
        let child_tf = unsafe { (*np).trapframe.as_mut().expect("child trapframe") };
        child_tf.copy_from(parent_tf);
        child_tf.frame_mut().a0 = 0;
    }

    let mut i = 0usize;
    while i < NOFILE {
        if let Some(f) = current.fd_get(i as c_int) {
            unsafe { (*np).ofile[i] = Some(f) };
        }
        i += 1;
    }
    unsafe {
        (*np).cwd = current.dup_cwd();
        copy_cstr(&mut (*np).name, current.name());
    }

    let pid = np_guard.pid();
    drop(np_guard);

    {
        let _wait = WAIT_LOCK.lock();
        let mut guard = ProcGuard::lock(NonNull::new(np).expect("child proc"));
        guard.set_parent(Some(parent_slot));
        guard.set_state(ProcState::Runnable);
    }

    Ok(pid)
}

fn reparent(p: NonNull<Proc>) {
    let initproc = INITPROC.load(Ordering::Acquire);
    let init_slot = NonNull::new(initproc);
    for pp in PROCS.iter() {
        let mut guard = ProcGuard::lock(pp);
        if guard.parent() == Some(p) {
            guard.set_parent(init_slot);
            drop(guard);
            if let Some(init_slot) = init_slot {
                wakeup(WaitChannel::from_non_null(init_slot));
            }
        }
    }
}

pub(crate) fn exit(current: &mut CurrentProc, status: c_int) -> ! {
    let p_slot = current.slot();

    if p_slot.as_ptr() == INITPROC.load(Ordering::Acquire) {
        panic!("init exiting");
    }

    let mut fd = 0i32;
    while fd < NOFILE as i32 {
        drop(current.fd_take(fd));
        fd += 1;
    }

    {
        let _txn = Txn::begin();
        let cwd = current.take_cwd();
        drop(cwd);
    }

    let wait_guard = WAIT_LOCK.lock();
    reparent(p_slot);
    let parent = {
        let guard = ProcGuard::lock(p_slot);
        guard.parent()
    };
    if let Some(parent) = parent {
        wakeup(WaitChannel::from_non_null(parent));
    }

    let pguard = {
        let mut guard = ProcGuard::lock(p_slot);
        guard.set_xstate(status);
        guard.set_state(ProcState::Zombie);
        guard
    };
    drop(wait_guard);

    let _pguard = unsafe { sched(pguard) };
    panic!("zombie exit");
}

pub(crate) fn wait(current: &mut CurrentProc, addr: UserAddr) -> KResult<c_int> {
    let p_slot = current.slot();
    let p_wait_chan = WaitChannel::from_non_null(p_slot);
    let mut wait_guard = WAIT_LOCK.lock();

    loop {
        let mut havekids = false;

        for pp in PROCS.iter() {
            let mut child = ProcGuard::lock(pp);
            if child.parent() != Some(p_slot) {
                continue;
            }
            havekids = true;

            if child.state() == ProcState::Zombie {
                let pid = child.pid();
                let xstate = child.xstate();

                if !addr.is_null() && current.copyout(addr, &xstate.to_ne_bytes()).is_err() {
                    return Err(Errno::Fault);
                }

                child.set_parent(None);
                unsafe { freeproc(&mut child) };
                drop(child);
                drop(wait_guard);
                return Ok(pid);
            }
        }

        if !havekids || current.killed() {
            drop(wait_guard);
            return Err(Errno::Fault);
        }

        wait_guard = wait_guard.sleep(p_wait_chan);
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

unsafe fn sched(guard: ProcGuard) -> ProcGuard {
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

pub(crate) fn kill(pid: c_int) -> KResult<()> {
    if pid == 0 {
        return Err(Errno::Inval);
    }

    for p in PROCS.iter() {
        let mut guard = ProcGuard::lock(p);
        if guard.pid() == pid {
            guard.set_killed(true);
            if guard.state() == ProcState::Sleeping {
                guard.set_state(ProcState::Runnable);
            }
            return Ok(());
        }
    }

    Err(Errno::Inval)
}

/// Print a lock-free diagnostic snapshot of live process slots (^P handler).
///
/// This is intentionally called without acquiring process locks so the UART
/// interrupt path cannot deadlock; fields are read only for display.
pub(crate) unsafe fn procdump() {
    kprintln!();

    for p in PROCS.iter() {
        let p = p.as_ptr();
        let state = unsafe { (*p).state };
        if state == ProcState::Unused {
            continue;
        }

        let name = cstr_as_str(unsafe { &(*p).name });
        kprintln!("{} {} {}", unsafe { (*p).pid }, state.as_str(), name);
    }
}
