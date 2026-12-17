//! Processes, process table, lifecycle, and diagnostics.
//!
//! # Safety invariants
//!
//! Process slots live in the static `PROCS` table. Scheduling fields are
//! accessed through `ProcGuard` while the slot's spin lock is held.
//! Process-owned fields live in `ProcOwned`: the owning process accesses them
//! through `CurrentProc`, while lifecycle transitions access them raw only when
//! the slot is not running and its lock is held. Atomic diagnostics (`state`,
//! `pid`, and `name`) remain directly on the slot for lock-free reads.
//! Raw context/assembly calls (`swtch`, trap return) only run with the current
//! process lock owned across the context switch and interrupts disabled.

use core::cell::UnsafeCell;
use core::ffi::c_int;
use core::ptr::{self, NonNull};
use core::sync::atomic::{AtomicI32, AtomicPtr, AtomicU8, Ordering};

use crate::arch::riscv::{PGSIZE, PTE_R, PTE_W};
use crate::error::{Errno, KResult};
use crate::fs::file::FileRef;
use crate::fs::log::Txn;
use crate::fs::vfs::{namei_root, InodeRef};
use crate::kprintln;
use crate::mm::kalloc::PhysPage;
use crate::mm::vm::{PageTable, UserAddr, UserSpace};
use crate::param::{kstack, NOFILE, NPROC, TRAPFRAME};
use crate::proc::cpu::{mycpu, pop_off, push_off};
use crate::proc::sched::{forkret, sched, wakeup, ProcGuard};
use crate::string::cstr_as_str;
use crate::sync::spinlock::SpinLock;
use crate::sync::wait::WaitChannel;

#[repr(u8)]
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
    #[inline]
    pub(super) const fn as_u8(self) -> u8 {
        self as u8
    }

    #[inline]
    pub(super) fn from_u8(value: u8) -> Self {
        match value {
            0 => Self::Unused,
            1 => Self::Used,
            2 => Self::Sleeping,
            3 => Self::Runnable,
            4 => Self::Running,
            5 => Self::Zombie,
            _ => panic!("invalid process state"),
        }
    }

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
    pub(super) const fn new() -> Self {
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
        // SAFETY: self.page is an owned, page-aligned Trapframe allocation and this borrow derives from &self.
        unsafe { &*self.page.as_ptr().cast::<Trapframe>() }
    }

    #[inline]
    fn frame_mut(&mut self) -> &mut Trapframe {
        // SAFETY: &mut self exclusively owns the page and the Trapframe layout fits within it.
        unsafe { &mut *self.page.as_ptr().cast::<Trapframe>() }
    }

    fn copy_from(&mut self, src: &TrapframePage) {
        let len = core::mem::size_of::<Trapframe>();
        self.page.bytes_mut()[..len].copy_from_slice(&src.page.bytes()[..len]);
    }
}

const NAME_LEN: usize = 16;

/// Lock-free-readable diagnostic name storage.
struct ProcName([AtomicU8; NAME_LEN]);

impl ProcName {
    const fn new() -> Self {
        Self([const { AtomicU8::new(0) }; NAME_LEN])
    }

    fn snapshot(&self) -> [u8; NAME_LEN] {
        let mut bytes = [0u8; NAME_LEN];
        for (dst, src) in bytes.iter_mut().zip(self.0.iter()) {
            *dst = src.load(Ordering::Relaxed);
        }
        bytes
    }

    fn store_bytes(&self, bytes: &[u8; NAME_LEN]) {
        for (dst, src) in self.0.iter().zip(bytes.iter()) {
            dst.store(*src, Ordering::Relaxed);
        }
    }

    fn set_from(&self, name: &[u8]) {
        let len = core::cmp::min(name.len(), NAME_LEN - 1);
        for (i, dst) in self.0.iter().enumerate() {
            dst.store(if i < len { name[i] } else { 0 }, Ordering::Relaxed);
        }
    }

    fn clear(&self) {
        for dst in &self.0 {
            dst.store(0, Ordering::Relaxed);
        }
    }
}

/// Scheduling state protected by the per-process spin lock.
pub(super) struct ProcSched {
    pub(super) chan: Option<WaitChannel>,
    pub(super) killed: bool,
    pub(super) xstate: c_int,
    pub(super) parent: Option<NonNull<Proc>>,
    pub(super) context: Context,
}

impl ProcSched {
    const fn new() -> Self {
        Self {
            chan: None,
            killed: false,
            xstate: 0,
            parent: None,
            context: Context::new(),
        }
    }
}

/// Mutable resources owned by a running process.
///
/// The owning process accesses these fields through `CurrentProc` without
/// holding the scheduling lock. Lifecycle code accesses them only while the
/// slot is not running and its scheduling lock is held, using explicit raw
/// access rather than a safe `ProcGuard` accessor.
struct ProcOwned {
    space: Option<UserSpace>,
    trapframe: Option<TrapframePage>,
    ofile: [Option<FileRef>; NOFILE],
    cwd: Option<InodeRef>,
}

impl ProcOwned {
    const fn new() -> Self {
        Self {
            space: None,
            trapframe: None,
            ofile: [const { None }; NOFILE],
            cwd: None,
        }
    }
}

// Process slots are laid out for raw scheduler access and assembly context.
#[allow(dead_code)]
pub struct Proc {
    sched: SpinLock<ProcSched>,
    pub(super) state: AtomicU8,
    pub(super) pid: AtomicI32,
    kstack: u64,
    owned: ProcOwned,
    name: ProcName,
}

impl Proc {
    const fn new() -> Self {
        Self {
            sched: SpinLock::new_with(b"proc\0", ProcSched::new()),
            state: AtomicU8::new(ProcState::Unused.as_u8()),
            pid: AtomicI32::new(0),
            kstack: 0,
            owned: ProcOwned::new(),
            name: ProcName::new(),
        }
    }

    /// Borrow the embedded scheduling lock for a process slot.
    #[inline]
    pub(super) fn lock_at(p: NonNull<Proc>) -> &'static SpinLock<ProcSched> {
        // SAFETY: process slots live in the static `PROCS` table for the
        // lifetime of the kernel.
        unsafe { &*ptr::addr_of!((*p.as_ptr()).sched) }
    }
}

/// A handle to the currently running process.
///
/// Process-owned fields live in `ProcOwned` and are accessed through this handle
/// while the process is running; lifecycle code accesses them only during slot
/// transitions while the slot is not running and locked. Atomic diagnostics
/// (`state`, `pid`, `name`) remain at the slot root for lock-free reads;
/// scheduling fields remain behind `ProcGuard`. The handle is move-only because
/// mutable accessors hand out references to process-owned fields.
pub(crate) struct CurrentProc {
    p: NonNull<Proc>,
}

impl CurrentProc {
    #[inline]
    pub(super) fn slot(&self) -> NonNull<Proc> {
        self.p
    }

    #[inline]
    fn ptr(&self) -> *mut Proc {
        self.p.as_ptr()
    }

    #[inline]
    fn owned(&self) -> &ProcOwned {
        // SAFETY: `self` is the currently running process handle, so it
        // exclusively owns its `ProcOwned` fields; other code accesses them
        // only during lifecycle transitions while the slot is not running and
        // its scheduling lock is held.
        unsafe { &(*self.ptr()).owned }
    }

    #[inline]
    fn owned_mut(&mut self) -> &mut ProcOwned {
        // SAFETY: `self` is the currently running process handle and `&mut self`
        // excludes overlapping borrows through this handle; the `myproc` and
        // `try_myproc` contracts forbid conflicting accesses through other
        // handles.
        unsafe { &mut (*self.ptr()).owned }
    }

    #[inline]
    pub(crate) fn pid(&self) -> c_int {
        // SAFETY: reads the atomic PID field of the current process slot.
        unsafe { (*self.ptr()).pid.load(Ordering::Relaxed) }
    }

    #[inline]
    fn space(&self) -> &UserSpace {
        self.owned().space.as_ref().expect("process user space")
    }

    #[inline]
    fn space_mut(&mut self) -> &mut UserSpace {
        self.owned_mut().space.as_mut().expect("process user space")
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
        let old = self.owned_mut().space.replace(space);
        drop(old);
    }

    #[inline]
    pub(crate) fn trapframe_page(&self) -> &TrapframePage {
        self.owned().trapframe.as_ref().expect("process trapframe")
    }

    #[inline]
    pub(crate) fn trapframe(&self) -> &Trapframe {
        self.trapframe_page().frame()
    }

    #[inline]
    pub(crate) fn trapframe_mut(&mut self) -> &mut Trapframe {
        self.owned_mut()
            .trapframe
            .as_mut()
            .expect("process trapframe")
            .frame_mut()
    }

    #[inline]
    pub(crate) fn kstack(&self) -> u64 {
        // SAFETY: the current process's kernel-stack address is initialized at
        // boot and lives in its static process slot.
        unsafe { (*self.ptr()).kstack }
    }

    #[inline]
    pub(crate) fn dup_cwd(&self) -> Option<InodeRef> {
        self.owned().cwd.as_ref().map(InodeRef::dup)
    }

    #[inline]
    pub(crate) fn take_cwd(&mut self) -> Option<InodeRef> {
        self.owned_mut().cwd.take()
    }

    #[inline]
    pub(crate) fn replace_cwd(&mut self, cwd: Option<InodeRef>) -> Option<InodeRef> {
        core::mem::replace(&mut self.owned_mut().cwd, cwd)
    }

    #[inline]
    pub(crate) fn name(&self) -> [u8; NAME_LEN] {
        // SAFETY: reads the atomic current-process name snapshot.
        unsafe { (*self.ptr()).name.snapshot() }
    }

    pub(crate) fn set_name(&mut self, name: &[u8]) {
        // SAFETY: writes the atomic current-process name bytes.
        unsafe { (*self.ptr()).name.set_from(name) };
    }

    pub(crate) fn fd_get(&self, fd: c_int) -> Option<FileRef> {
        if fd < 0 || fd as usize >= NOFILE {
            return None;
        }
        self.owned().ofile[fd as usize].as_ref().map(FileRef::dup)
    }

    pub(crate) fn fd_take(&mut self, fd: c_int) -> Option<FileRef> {
        if fd < 0 || fd as usize >= NOFILE {
            return None;
        }
        self.owned_mut().ofile[fd as usize].take()
    }

    /// Find a free descriptor number in this process, if any.
    pub(crate) fn find_free_fd(&self) -> Option<usize> {
        let ofile = &self.owned().ofile;
        let mut fd = 0usize;
        while fd < NOFILE {
            if ofile[fd].is_none() {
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
        let owned = self.owned_mut();
        if owned.ofile[fd].is_some() {
            panic!("fd_install_at: fd occupied");
        }
        owned.ofile[fd] = Some(f);
    }

    pub(crate) fn fd_install(&mut self, f: FileRef) -> Option<c_int> {
        let ofile = &mut self.owned_mut().ofile;
        let mut fd = 0usize;
        while fd < NOFILE {
            if ofile[fd].is_none() {
                ofile[fd] = Some(f);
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

const _: () = assert!(core::mem::size_of::<Context>() == 112);
const _: () = assert!(core::mem::size_of::<Trapframe>() == TRAPFRAME_SIZE);
const _: () = assert!(core::mem::offset_of!(Trapframe, sp) == 48);
const _: () = assert!(core::mem::offset_of!(Trapframe, a0) == 112);
const _: () = assert!(core::mem::offset_of!(Trapframe, a1) == 120);
const _: () = assert!(core::mem::offset_of!(Trapframe, a7) == 168);

pub(super) struct ProcTable([UnsafeCell<Proc>; NPROC]);

// SAFETY: each process's lock serializes cross-hart access to its scheduling
// fields (state, chan, killed, xstate, parent). Process-owned fields are only
// accessed by the owning process or while the process lock is held.
unsafe impl Sync for ProcTable {}

impl ProcTable {
    pub(super) fn iter(&self) -> impl Iterator<Item = NonNull<Proc>> + '_ {
        self.0
            .iter()
            .map(|slot| NonNull::new(slot.get()).expect("proc slot"))
    }
}

pub(super) static PROCS: ProcTable = ProcTable([const { UnsafeCell::new(Proc::new()) }; NPROC]);

static INITPROC: AtomicPtr<Proc> = AtomicPtr::new(ptr::null_mut());
static NEXT_PID: AtomicI32 = AtomicI32::new(1);
static WAIT_LOCK: SpinLock = SpinLock::new(b"wait_lock\0");

pub(crate) unsafe fn proc_mapstacks(kpgtbl: &PageTable) {
    let mut i = 0usize;
    while i < NPROC {
        let Some(page) = PhysPage::alloc() else {
            panic!("kalloc");
        };
        let va = kstack(i);
        // SAFETY: kernel boot maps each freshly allocated kernel stack page into the kernel page table.
        unsafe { kpgtbl.kvmmap(va, page.into_addr(), PGSIZE, (PTE_R | PTE_W) as c_int) };
        i += 1;
    }
}

pub(crate) unsafe fn procinit() {
    for (i, p) in PROCS.iter().enumerate() {
        let p = p.as_ptr();
        // SAFETY: boot-time procinit initializes static slots before other harts or processes run.
        unsafe {
            (*p).state
                .store(ProcState::Unused.as_u8(), Ordering::Relaxed);
            (*p).kstack = kstack(i);
        }
    }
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
    // SAFETY: disables interrupts around reading this hart's current process pointer.
    unsafe { push_off() };
    // SAFETY: the current hart owns its CPU slot and interrupts are disabled.
    let p = unsafe { (*mycpu().as_ptr()).proc() };
    // SAFETY: balances push_off above before returning the current-process handle.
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
    // SAFETY: syscall/trap context guarantees a current process is running.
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
            // SAFETY: frees the partially allocated slot while its scheduling lock is held.
            unsafe { freeproc(&mut guard) };
            return None;
        };

        // SAFETY: trapframe remains live while UserSpace creates the new address-space root.
        let Some(space) = (unsafe { UserSpace::new(&trapframe) }) else {
            // SAFETY: frees the partially allocated slot while its scheduling lock is held.
            unsafe { freeproc(&mut guard) };
            return None;
        };
        let mut context = Context::new();
        context.ra = forkret as *const () as u64;
        // SAFETY: the slot's kstack field is initialized for this allocation.
        context.sp = unsafe { (*p).kstack + PGSIZE };
        guard.set_context(context);
        // SAFETY: the slot is not running yet and its scheduling lock is held,
        // so its owned fields are exclusively accessible for lifecycle setup.
        unsafe {
            (*p).owned.trapframe = Some(trapframe);
            (*p).owned.space = Some(space);
        }

        return Some(guard);
    }

    None
}

unsafe fn freeproc(guard: &mut ProcGuard) {
    let p = guard.ptr();
    // SAFETY: the slot is not running and its scheduling lock is held, so no
    // CurrentProc handle can own its UserSpace while lifecycle removes it.
    drop(unsafe { (*p).owned.space.take() });
    // SAFETY: the slot is not running and its scheduling lock is held, so no
    // CurrentProc handle can own its trapframe while lifecycle removes it.
    drop(unsafe { (*p).owned.trapframe.take() });

    // SAFETY: the process slot is locked and no references to its owned fields
    // remain after the space and trapframe were taken above.
    unsafe { (*p).name.clear() };
    guard.set_pid(0);
    guard.set_chan(None);
    guard.set_killed(false);
    guard.set_xstate(0);
    guard.set_state(ProcState::Unused);
}

pub(crate) unsafe fn userinit() {
    // SAFETY: userinit allocates the initial process slot under its lock.
    let Some(mut guard) = (unsafe { allocproc() }) else {
        panic!("userinit: allocproc");
    };
    let p = guard.ptr();
    INITPROC.store(p, Ordering::Release);

    // SAFETY: boot-time userinit runs before any process is scheduled; the
    // slot lock is held and the initial slot's owned fields are exclusive.
    unsafe {
        (*p).owned.cwd = namei_root(b"/");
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
    // SAFETY: fork allocates a child slot under the child's scheduling lock.
    let Some(mut np_guard) = (unsafe { allocproc() }) else {
        return Err(Errno::NoMem);
    };
    let np = np_guard.ptr();

    let parent_space = current.space();
    // SAFETY: the child slot is locked and not runnable, so its owned fields
    // are exclusively accessible for fork setup.
    let child_space = unsafe { (*np).owned.space.as_mut().expect("child user space") };
    if parent_space.uvmcopy(child_space).is_err() {
        // SAFETY: frees the partially initialized child slot while its guard holds the lock.
        unsafe { freeproc(&mut np_guard) };
        return Err(Errno::NoMem);
    }

    {
        let parent_tf = current.trapframe_page();
        // SAFETY: the child slot is locked and not runnable during fork setup.
        let child_tf = unsafe { (*np).owned.trapframe.as_mut().expect("child trapframe") };
        child_tf.copy_from(parent_tf);
        child_tf.frame_mut().a0 = 0;
    }

    let mut i = 0usize;
    while i < NOFILE {
        if let Some(f) = current.fd_get(i as c_int) {
            // SAFETY: the child slot is locked and its owned fd table is empty
            // during fork setup.
            unsafe { (*np).owned.ofile[i] = Some(f) };
        }
        i += 1;
    }
    let name = current.name();
    // SAFETY: the child slot is locked and not runnable; initialize its
    // process-owned cwd before copying the diagnostic name snapshot.
    unsafe {
        (*np).owned.cwd = current.dup_cwd();
        (*np).name.store_bytes(&name);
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

    // SAFETY: exit enters sched with the process slot lock held and never returns.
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
                // SAFETY: wait reaps the zombie child while holding its process slot lock.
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
        // SAFETY: reads the atomic diagnostic state without holding the process lock.
        let state = ProcState::from_u8(unsafe { (*p).state.load(Ordering::Relaxed) });
        if state == ProcState::Unused {
            continue;
        }

        // SAFETY: snapshots the atomic diagnostic name bytes without holding the process lock.
        let name = unsafe { (*p).name.snapshot() };
        // SAFETY: reads the atomic diagnostic PID without holding the process lock.
        let pid = unsafe { (*p).pid.load(Ordering::Relaxed) };
        kprintln!("{} {} {}", pid, state.as_str(), cstr_as_str(&name));
    }
}
