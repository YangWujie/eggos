//! Processes, scheduling, sleep/wakeup, and user/kernel copy helpers.

use core::arch::asm;
use core::ffi::{c_int, c_void};
use core::ptr::{self, NonNull};
use core::sync::atomic::{AtomicBool, AtomicI32, AtomicPtr, Ordering};

use crate::arch::riscv::{
    intr_get, intr_off, intr_on, make_satp, r_tp, PGSIZE, PTE_R, PTE_W, PTE_X,
};
use crate::arch::trap::prepare_return;
use crate::error::{Errno, KResult};
use crate::fs::file::{fileclose, filedup, File};
use crate::fs::log::Txn;
use crate::fs::vfs::{fsinit, idup, iput, namei, Inode, InodeRef};
use crate::fs_layout::ROOTDEV;
use crate::kprintln;
use crate::mm::kalloc::{kalloc, kfree};
use crate::mm::vm::{
    copyin, copyout, kvmmap, mappages, uvmalloc, uvmcopy, uvmcreate, uvmdealloc, uvmfree, uvmunmap,
};
use crate::param::{kstack, NCPU, NOFILE, NPROC, TRAMPOLINE, TRAPFRAME};
use crate::proc::exec::load;
use crate::string::{copy_cstr_raw, copy_raw, cstr_as_str};
use crate::sync::spinlock::{acquire, holding, pop_off, push_off, release, SpinLock};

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

#[allow(dead_code)]
pub struct Proc {
    pub(crate) lock: SpinLock,
    pub(crate) state: ProcState,
    pub(crate) chan: *mut c_void,
    pub(crate) killed: bool,
    pub(crate) xstate: c_int,
    pub(crate) pid: c_int,
    pub(crate) parent: *mut Proc,
    pub(crate) kstack: u64,
    pub(crate) sz: u64,
    pub(crate) pagetable: *mut u64,
    pub(crate) trapframe: *mut Trapframe,
    pub(crate) context: Context,
    pub(crate) ofile: [*mut File; NOFILE],
    pub(crate) cwd: *mut Inode,
    pub(crate) name: [u8; 16],
}

impl Proc {
    const fn new() -> Self {
        Self {
            lock: SpinLock::new(b"proc\0"),
            state: ProcState::Unused,
            chan: ptr::null_mut(),
            killed: false,
            xstate: 0,
            pid: 0,
            parent: ptr::null_mut(),
            kstack: 0,
            sz: 0,
            pagetable: ptr::null_mut(),
            trapframe: ptr::null_mut(),
            context: Context::new(),
            ofile: [ptr::null_mut(); NOFILE],
            cwd: ptr::null_mut(),
            name: [0; 16],
        }
    }
}

#[derive(Clone, Copy)]
pub struct Cpu {
    proc: *mut Proc,
    context: Context,
    pub(crate) noff: c_int,
    pub(crate) intena: bool,
}

impl Cpu {
    const fn new() -> Self {
        Self {
            proc: ptr::null_mut(),
            context: Context::new(),
            noff: 0,
            intena: false,
        }
    }
}

const _: () = assert!(core::mem::size_of::<Context>() == 112);
const _: () = assert!(core::mem::size_of::<Trapframe>() == TRAPFRAME_SIZE);
const _: () = assert!(core::mem::offset_of!(Trapframe, sp) == 48);
const _: () = assert!(core::mem::offset_of!(Trapframe, a0) == 112);
const _: () = assert!(core::mem::offset_of!(Trapframe, a1) == 120);
const _: () = assert!(core::mem::offset_of!(Trapframe, a7) == 168);

static mut PROCS: [Proc; NPROC] = [const { Proc::new() }; NPROC];
static mut CPUS: [Cpu; NCPU] = [Cpu::new(); NCPU];

static INITPROC: AtomicPtr<Proc> = AtomicPtr::new(ptr::null_mut());
static NEXT_PID: AtomicI32 = AtomicI32::new(1);
static WAIT_LOCK: SpinLock = SpinLock::new(b"wait_lock\0");
static FIRST_FORKRET: AtomicBool = AtomicBool::new(true);

extern "C" {
    fn swtch(old: *mut Context, new: *const Context);

    static trampoline: u8;
    static userret: u8;
}

#[inline]
unsafe fn lock_proc(p: *mut Proc) {
    unsafe { acquire(ptr::addr_of_mut!((*p).lock)) };
}

#[inline]
unsafe fn unlock_proc(p: *mut Proc) {
    unsafe { release(ptr::addr_of_mut!((*p).lock)) };
}

#[inline]
unsafe fn holding_proc(p: *mut Proc) -> bool {
    unsafe { holding(ptr::addr_of_mut!((*p).lock)) }
}

pub(crate) unsafe fn proc_mapstacks(kpgtbl: *mut u64) {
    let mut i = 0usize;
    while i < NPROC {
        let Some(pa) = (unsafe { kalloc() }).map(|p| p.cast::<u8>()) else {
            panic!("kalloc");
        };
        let pa = pa.as_ptr();
        let va = kstack(i);
        unsafe { kvmmap(kpgtbl, va, pa as u64, PGSIZE, (PTE_R | PTE_W) as c_int) };
        i += 1;
    }
}

pub(crate) unsafe fn procinit() {
    let base = ptr::addr_of_mut!(PROCS).cast::<Proc>();
    let mut i = 0usize;
    while i < NPROC {
        let p = unsafe { base.add(i) };
        unsafe {
            (*p).state = ProcState::Unused;
            (*p).kstack = kstack(i);
        }
        i += 1;
    }
}

pub(crate) unsafe fn cpuid() -> c_int {
    unsafe { r_tp() as c_int }
}

pub(crate) unsafe fn mycpu() -> *mut Cpu {
    let id = unsafe { cpuid() } as usize;
    unsafe { ptr::addr_of_mut!(CPUS).cast::<Cpu>().add(id) }
}

pub(crate) unsafe fn myproc() -> *mut Proc {
    unsafe { push_off() };
    let p = unsafe { (*mycpu()).proc };
    unsafe { pop_off() };
    p
}

fn allocpid() -> c_int {
    NEXT_PID.fetch_add(1, Ordering::Relaxed)
}

unsafe fn allocproc() -> *mut Proc {
    let base = ptr::addr_of_mut!(PROCS).cast::<Proc>();
    let mut i = 0usize;

    while i < NPROC {
        let p = unsafe { base.add(i) };
        unsafe { lock_proc(p) };
        if unsafe { (*p).state } == ProcState::Unused {
            unsafe {
                (*p).pid = allocpid();
                (*p).state = ProcState::Used;
            }

            let Some(tf) = (unsafe { kalloc() }).map(|p| p.cast::<Trapframe>()) else {
                unsafe {
                    freeproc(p);
                    unlock_proc(p);
                }
                return ptr::null_mut();
            };
            let tf = tf.as_ptr();
            unsafe { (*p).trapframe = tf };

            let Some(pt) = (unsafe { proc_pagetable(p) }) else {
                unsafe {
                    freeproc(p);
                    unlock_proc(p);
                }
                return ptr::null_mut();
            };
            let pt = pt.as_ptr();
            unsafe { (*p).pagetable = pt };

            unsafe {
                (*p).context = Context::new();
                (*p).context.ra = forkret as *const () as u64;
                (*p).context.sp = (*p).kstack + PGSIZE;
            }

            return p;
        }
        unsafe { unlock_proc(p) };
        i += 1;
    }

    ptr::null_mut()
}

unsafe fn freeproc(p: *mut Proc) {
    if !unsafe { (*p).trapframe }.is_null() {
        unsafe { kfree((*p).trapframe.cast::<c_void>()) };
    }
    unsafe { (*p).trapframe = ptr::null_mut() };

    if !unsafe { (*p).pagetable }.is_null() {
        unsafe { proc_freepagetable((*p).pagetable, (*p).sz) };
    }
    unsafe { (*p).pagetable = ptr::null_mut() };

    unsafe {
        (*p).sz = 0;
        (*p).pid = 0;
        (*p).name[0] = 0;
        (*p).chan = ptr::null_mut();
        (*p).killed = false;
        (*p).xstate = 0;
        (*p).state = ProcState::Unused;
    }
}

pub(crate) unsafe fn proc_pagetable(p: *mut Proc) -> Option<NonNull<u64>> {
    let pagetable = (unsafe { uvmcreate() })?;
    let pagetable = pagetable.as_ptr();

    let trampoline_addr = ptr::addr_of!(trampoline) as u64;
    if unsafe {
        mappages(
            pagetable,
            TRAMPOLINE,
            PGSIZE,
            trampoline_addr,
            (PTE_R | PTE_X) as c_int,
        )
    }
    .is_err()
    {
        unsafe { uvmfree(pagetable, 0) };
        return None;
    }

    if unsafe {
        mappages(
            pagetable,
            TRAPFRAME,
            PGSIZE,
            (*p).trapframe as u64,
            ((1u64 << 1) | (1u64 << 2)) as c_int,
        )
    }
    .is_err()
    {
        unsafe {
            uvmunmap(pagetable, TRAMPOLINE, 1, false);
            uvmfree(pagetable, 0);
        }
        return None;
    }

    NonNull::new(pagetable)
}

pub(crate) unsafe fn proc_freepagetable(pagetable: *mut u64, sz: u64) {
    unsafe {
        uvmunmap(pagetable, TRAMPOLINE, 1, false);
        uvmunmap(pagetable, TRAPFRAME, 1, false);
        uvmfree(pagetable, sz);
    }
}

pub(crate) unsafe fn userinit() {
    let p = unsafe { allocproc() };
    INITPROC.store(p, Ordering::Release);

    unsafe {
        (*p).cwd = namei(c"/".as_ptr()).map_or(ptr::null_mut(), InodeRef::into_raw);
        (*p).state = ProcState::Runnable;
        unlock_proc(p);
    }
}

pub(crate) unsafe fn growproc(n: c_int) -> KResult<()> {
    let p = unsafe { myproc() };
    let mut sz = unsafe { (*p).sz };

    if n > 0 {
        if sz + n as u64 > TRAPFRAME {
            return Err(Errno::Inval);
        }
        sz = unsafe { uvmalloc((*p).pagetable, sz, sz + n as u64, PTE_W as c_int)? };
    } else if n < 0 {
        sz = unsafe { uvmdealloc((*p).pagetable, sz, sz.wrapping_add(n as i64 as u64)) };
    }

    unsafe { (*p).sz = sz };
    Ok(())
}

pub(crate) unsafe fn fork() -> KResult<c_int> {
    let p = unsafe { myproc() };
    let np = unsafe { allocproc() };
    if np.is_null() {
        return Err(Errno::NoMem);
    }

    if unsafe { uvmcopy((*p).pagetable, (*np).pagetable, (*p).sz) }.is_err() {
        unsafe {
            freeproc(np);
            unlock_proc(np);
        }
        return Err(Errno::NoMem);
    }
    unsafe { (*np).sz = (*p).sz };

    unsafe {
        copy_raw(
            (*np).trapframe.cast::<u8>(),
            (*p).trapframe.cast::<u8>(),
            TRAPFRAME_SIZE,
        );
        (*(*np).trapframe).a0 = 0;
    }

    let mut i = 0usize;
    while i < NOFILE {
        let f = unsafe { (*p).ofile[i] };
        if !f.is_null() {
            unsafe { (*np).ofile[i] = filedup(f) };
        }
        i += 1;
    }
    unsafe { (*np).cwd = idup((*p).cwd) };

    unsafe {
        copy_cstr_raw((*np).name.as_mut_ptr(), (*p).name.as_ptr(), 16);
    }

    let pid = unsafe { (*np).pid };
    unsafe { unlock_proc(np) };

    {
        let _wait = WAIT_LOCK.lock();
        unsafe { (*np).parent = p };
    }

    unsafe {
        lock_proc(np);
        (*np).state = ProcState::Runnable;
        unlock_proc(np);
    }

    Ok(pid)
}

unsafe fn reparent(p: *mut Proc) {
    let initproc = INITPROC.load(Ordering::Acquire);
    let base = ptr::addr_of_mut!(PROCS).cast::<Proc>();
    let mut i = 0usize;
    while i < NPROC {
        let pp = unsafe { base.add(i) };
        if unsafe { (*pp).parent } == p {
            unsafe {
                (*pp).parent = initproc;
                wakeup(initproc.cast::<c_void>());
            }
        }
        i += 1;
    }
}

pub(crate) unsafe fn exit(status: c_int) -> ! {
    let p = unsafe { myproc() };

    if p == INITPROC.load(Ordering::Acquire) {
        panic!("init exiting");
    }

    let mut fd = 0usize;
    while fd < NOFILE {
        let f = unsafe { (*p).ofile[fd] };
        if !f.is_null() {
            unsafe {
                fileclose(f);
                (*p).ofile[fd] = ptr::null_mut();
            }
        }
        fd += 1;
    }

    {
        let _txn = Txn::begin();
        unsafe {
            iput((*p).cwd);
            (*p).cwd = ptr::null_mut();
        }
    }

    let wait_guard = WAIT_LOCK.lock();
    unsafe {
        reparent(p);
        wakeup((*p).parent.cast::<c_void>());
        lock_proc(p);
        (*p).xstate = status;
        (*p).state = ProcState::Zombie;
    }
    drop(wait_guard);

    unsafe { sched() };
    panic!("zombie exit");
}

pub(crate) unsafe fn wait(addr: u64) -> KResult<c_int> {
    let p = unsafe { myproc() };
    let mut wait_guard = WAIT_LOCK.lock();

    loop {
        let mut havekids = false;
        let base = ptr::addr_of_mut!(PROCS).cast::<Proc>();
        let mut i = 0usize;

        while i < NPROC {
            let pp = unsafe { base.add(i) };
            if unsafe { (*pp).parent } == p {
                unsafe { lock_proc(pp) };
                havekids = true;

                if unsafe { (*pp).state } == ProcState::Zombie {
                    let pid = unsafe { (*pp).pid };

                    if addr != 0
                        && unsafe {
                            copyout(
                                (*p).pagetable,
                                (*p).sz,
                                addr,
                                ptr::addr_of!((*pp).xstate).cast::<u8>(),
                                4,
                            )
                        }
                        .is_err()
                    {
                        unsafe {
                            unlock_proc(pp);
                        }
                        return Err(Errno::Fault);
                    }

                    unsafe {
                        (*pp).parent = ptr::null_mut();
                        freeproc(pp);
                        unlock_proc(pp);
                    }
                    drop(wait_guard);
                    return Ok(pid);
                }

                unsafe { unlock_proc(pp) };
            }
            i += 1;
        }

        if !havekids || unsafe { killed(p) } {
            drop(wait_guard);
            return Err(Errno::Fault);
        }

        wait_guard = wait_guard.sleep(p.cast::<c_void>());
    }
}

pub(crate) unsafe fn scheduler() -> ! {
    let c = unsafe { mycpu() };
    unsafe { (*c).proc = ptr::null_mut() };

    loop {
        unsafe {
            intr_on();
            intr_off();
        }

        let mut found = false;
        let base = ptr::addr_of_mut!(PROCS).cast::<Proc>();
        let mut i = 0usize;

        while i < NPROC {
            let p = unsafe { base.add(i) };
            unsafe { lock_proc(p) };
            if unsafe { (*p).state } == ProcState::Runnable {
                unsafe {
                    (*p).state = ProcState::Running;
                    (*c).proc = p;
                    swtch(ptr::addr_of_mut!((*c).context), ptr::addr_of!((*p).context));
                    (*mycpu()).intena = false;
                    (*c).proc = ptr::null_mut();
                }
                found = true;
            }
            unsafe { unlock_proc(p) };
            i += 1;
        }

        if !found {
            unsafe { asm!("wfi", options(nomem, nostack)) };
        }
    }
}

pub(crate) unsafe fn sched() {
    let p = unsafe { myproc() };

    if !unsafe { holding_proc(p) } {
        panic!("sched p->lock");
    }
    if unsafe { (*mycpu()).noff } != 1 {
        panic!("sched locks");
    }
    if unsafe { (*p).state } == ProcState::Running {
        panic!("sched RUNNING");
    }
    if unsafe { intr_get() } {
        panic!("sched interruptible");
    }

    let intena = unsafe { (*mycpu()).intena };
    unsafe {
        swtch(
            ptr::addr_of_mut!((*p).context),
            ptr::addr_of!((*mycpu()).context),
        );
        (*mycpu()).intena = intena;
    }
}

pub(crate) unsafe fn yield_now() {
    let p = unsafe { myproc() };
    unsafe {
        lock_proc(p);
        (*p).state = ProcState::Runnable;
        sched();
        unlock_proc(p);
    }
}

pub(crate) unsafe fn forkret() {
    let p = unsafe { myproc() };

    // Still holding p->lock from the scheduler.
    unsafe { unlock_proc(p) };

    if FIRST_FORKRET.swap(false, Ordering::Relaxed) {
        unsafe { fsinit(ROOTDEV as c_int) };

        let init = c"/init";
        let argv = [init.as_ptr(), ptr::null()];
        let argc = unsafe { load(init.as_ptr(), argv.as_ptr()) }.unwrap_or(-1);
        unsafe { (*(*p).trapframe).a0 = argc as u64 };
        if argc == -1 {
            panic!("exec");
        }
    }

    unsafe { prepare_return() };

    let satp = make_satp(unsafe { (*p).pagetable });
    let trampoline_addr = ptr::addr_of!(trampoline) as u64;
    let userret_addr = ptr::addr_of!(userret) as u64;
    let trampoline_userret = TRAMPOLINE + (userret_addr - trampoline_addr);
    type UserRet = unsafe extern "C" fn(u64) -> !;
    let f: UserRet = unsafe { core::mem::transmute(trampoline_userret as usize) };
    unsafe { f(satp) };
}

pub(crate) unsafe fn sleep_prepare(chan: *mut c_void) {
    let p = unsafe { myproc() };
    unsafe {
        lock_proc(p);
        if chan.is_null() {
            panic!("sleep_prepare: zero chan");
        }
        (*p).chan = chan;
        unlock_proc(p);
    }
}

pub(crate) unsafe fn sleep() {
    let p = unsafe { myproc() };
    unsafe {
        lock_proc(p);
        if !(*p).chan.is_null() {
            (*p).state = ProcState::Sleeping;
            sched();
        }
        unlock_proc(p);
    }
}

pub(crate) unsafe fn wakeup(chan: *mut c_void) {
    let base = ptr::addr_of_mut!(PROCS).cast::<Proc>();
    let mut i = 0usize;

    while i < NPROC {
        let p = unsafe { base.add(i) };
        unsafe { lock_proc(p) };
        if unsafe { (*p).chan } == chan {
            unsafe {
                (*p).chan = ptr::null_mut();
                if (*p).state == ProcState::Sleeping {
                    (*p).state = ProcState::Runnable;
                }
            }
        }
        unsafe { unlock_proc(p) };
        i += 1;
    }
}

pub(crate) unsafe fn kill(pid: c_int) -> KResult<()> {
    if pid == 0 {
        return Err(Errno::Inval);
    }

    let base = ptr::addr_of_mut!(PROCS).cast::<Proc>();
    let mut i = 0usize;

    while i < NPROC {
        let p = unsafe { base.add(i) };
        unsafe { lock_proc(p) };
        if unsafe { (*p).pid } == pid {
            unsafe {
                (*p).killed = true;
                if (*p).state == ProcState::Sleeping {
                    (*p).state = ProcState::Runnable;
                }
                unlock_proc(p);
            }
            return Ok(());
        }
        unsafe { unlock_proc(p) };
        i += 1;
    }

    Err(Errno::Inval)
}

pub(crate) unsafe fn setkilled(p: *mut Proc) {
    unsafe {
        lock_proc(p);
        (*p).killed = true;
        unlock_proc(p);
    }
}

pub(crate) unsafe fn killed(p: *mut Proc) -> bool {
    unsafe {
        lock_proc(p);
        let k = (*p).killed;
        unlock_proc(p);
        k
    }
}

pub(crate) unsafe fn either_copyout(
    user_dst: bool,
    dst: u64,
    src: *mut c_void,
    len: u64,
) -> KResult<()> {
    let p = unsafe { myproc() };
    if user_dst {
        unsafe { copyout((*p).pagetable, (*p).sz, dst, src.cast::<u8>(), len) }
    } else {
        unsafe { copy_raw(dst as *mut u8, src.cast::<u8>(), len as usize) };
        Ok(())
    }
}

pub(crate) unsafe fn either_copyin(
    dst: *mut c_void,
    user_src: bool,
    src: u64,
    len: u64,
) -> KResult<()> {
    let p = unsafe { myproc() };
    if user_src {
        unsafe { copyin((*p).pagetable, (*p).sz, dst.cast::<u8>(), src, len) }
    } else {
        unsafe { copy_raw(dst.cast::<u8>(), src as *const u8, len as usize) };
        Ok(())
    }
}

pub(crate) unsafe fn procdump() {
    kprintln!();

    let base = ptr::addr_of_mut!(PROCS).cast::<Proc>();
    let mut i = 0usize;

    while i < NPROC {
        let p = unsafe { base.add(i) };
        let state = unsafe { (*p).state };
        if state == ProcState::Unused {
            i += 1;
            continue;
        }

        let name = cstr_as_str(unsafe { &(*p).name });
        kprintln!("{} {} {}", unsafe { (*p).pid }, state.as_str(), name);

        i += 1;
    }
}
