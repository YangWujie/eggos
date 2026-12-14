//! Processes, scheduling, sleep/wakeup, and user/kernel copy helpers.

use core::arch::asm;
use core::ffi::{c_char, c_int, c_void};
use core::ptr;
use core::sync::atomic::{AtomicBool, Ordering};

use crate::kalloc::{kalloc, kfree};
use crate::printk::{panic, printk};
use crate::spinlock::{acquire, holding, pop_off, push_off, release, SpinLock};
use crate::string::{copy_cstr_raw, copy_raw};
use crate::trap::prepare_return;
use crate::vm::{
    copyin, copyout, kvmmap, mappages, uvmalloc, uvmcopy, uvmcreate, uvmdealloc, uvmfree, uvmunmap,
};

const NPROC: usize = 64;
const NCPU: usize = 8;
const NOFILE: usize = 16;
const PGSIZE: u64 = 4096;
const MAXVA: u64 = 1 << 38;
const TRAMPOLINE: u64 = MAXVA - PGSIZE;
const TRAPFRAME: u64 = TRAMPOLINE - PGSIZE;
const ROOTDEV: c_int = 1;
const SATP_SV39: u64 = 8 << 60;

const UNUSED: c_int = 0;
const USED: c_int = 1;
const SLEEPING: c_int = 2;
const RUNNABLE: c_int = 3;
const RUNNING: c_int = 4;
const ZOMBIE: c_int = 5;

const TRAPFRAME_SIZE: usize = 288;
const A0_INDEX: usize = 9;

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
    pub(crate) regs: [u64; 31],
}

#[repr(C)]
#[allow(dead_code)]
pub struct Proc {
    pub(crate) lock: SpinLock,
    pub(crate) state: c_int,
    pub(crate) chan: *mut c_void,
    pub(crate) killed: c_int,
    pub(crate) xstate: c_int,
    pub(crate) pid: c_int,
    pub(crate) parent: *mut Proc,
    pub(crate) kstack: u64,
    pub(crate) sz: u64,
    pub(crate) pagetable: *mut u64,
    pub(crate) trapframe: *mut Trapframe,
    pub(crate) context: Context,
    pub(crate) ofile: [*mut c_void; NOFILE],
    pub(crate) cwd: *mut c_void,
    pub(crate) name: [u8; 16],
}

impl Proc {
    const fn new() -> Self {
        Self {
            lock: SpinLock::new(b"proc\0"),
            state: UNUSED,
            chan: ptr::null_mut(),
            killed: 0,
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

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Cpu {
    proc: *mut Proc,
    context: Context,
    noff: c_int,
    intena: c_int,
}

impl Cpu {
    const fn new() -> Self {
        Self {
            proc: ptr::null_mut(),
            context: Context::new(),
            noff: 0,
            intena: 0,
        }
    }
}

const _: () = assert!(core::mem::size_of::<Context>() == 112);
const _: () = assert!(core::mem::size_of::<Trapframe>() == TRAPFRAME_SIZE);
const _: () = assert!(core::mem::size_of::<Proc>() == 360);
const _: () = assert!(core::mem::size_of::<Cpu>() == 128);

static mut PROCS: [Proc; NPROC] = [const { Proc::new() }; NPROC];
static mut CPUS: [Cpu; NCPU] = [Cpu::new(); NCPU];

static mut INITPROC: *mut Proc = ptr::null_mut();
static mut NEXT_PID: c_int = 1;
static PID_LOCK: SpinLock = SpinLock::new(b"nextpid\0");
static WAIT_LOCK: SpinLock = SpinLock::new(b"wait_lock\0");
static FIRST_FORKRET: AtomicBool = AtomicBool::new(true);

extern "C" {
    fn swtch(old: *mut Context, new: *const Context);

    fn namei(path: *const c_char) -> *mut c_void;
    fn filedup(f: *mut c_void) -> *mut c_void;
    fn fileclose(f: *mut c_void);
    fn idup(ip: *mut c_void) -> *mut c_void;
    fn iput(ip: *mut c_void);
    fn begin_op();
    fn end_op();
    fn fsinit(dev: c_int);
    fn kexec(path: *const c_char, argv: *const *const c_char) -> c_int;

    static trampoline: u8;
    static userret: u8;
}

#[inline]
fn kstack(i: usize) -> u64 {
    TRAMPOLINE - ((i as u64) + 1) * 2 * PGSIZE
}

#[inline]
fn make_satp(pagetable: *mut u64) -> u64 {
    SATP_SV39 | ((pagetable as u64) >> 12)
}

#[inline]
unsafe fn r_tp() -> u64 {
    let x: u64;
    unsafe { asm!("mv {}, tp", out(reg) x, options(nostack)) };
    x
}

#[inline]
unsafe fn intr_on() {
    unsafe { asm!("csrs sstatus, {}", in(reg) 1u64 << 1, options(nostack)) };
}

#[inline]
unsafe fn intr_off() {
    unsafe { asm!("csrc sstatus, {}", in(reg) 1u64 << 1, options(nostack)) };
}

#[inline]
unsafe fn intr_get() -> bool {
    let x: u64;
    unsafe { asm!("csrr {}, sstatus", out(reg) x, options(nostack)) };
    x & (1 << 1) != 0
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
unsafe fn holding_proc(p: *mut Proc) -> c_int {
    unsafe { holding(ptr::addr_of_mut!((*p).lock)) }
}

#[no_mangle]
pub unsafe extern "C" fn proc_mapstacks(kpgtbl: *mut u64) {
    let mut i = 0usize;
    while i < NPROC {
        let pa = unsafe { kalloc() }.cast::<u8>();
        if pa.is_null() {
            unsafe { panic(b"kalloc\0".as_ptr() as *const c_char) };
        }
        let va = kstack(i);
        unsafe {
            kvmmap(
                kpgtbl,
                va,
                pa as u64,
                PGSIZE,
                ((1u64 << 1) | (1u64 << 2)) as c_int,
            )
        };
        i += 1;
    }
}

#[no_mangle]
pub unsafe extern "C" fn procinit() {
    let base = ptr::addr_of_mut!(PROCS).cast::<Proc>();
    let mut i = 0usize;
    while i < NPROC {
        let p = unsafe { base.add(i) };
        unsafe {
            (*p).state = UNUSED;
            (*p).kstack = kstack(i);
        }
        i += 1;
    }
}

#[no_mangle]
pub unsafe extern "C" fn cpuid() -> c_int {
    unsafe { r_tp() as c_int }
}

#[no_mangle]
pub unsafe extern "C" fn mycpu() -> *mut Cpu {
    let id = unsafe { cpuid() } as usize;
    unsafe { ptr::addr_of_mut!(CPUS).cast::<Cpu>().add(id) }
}

#[no_mangle]
pub unsafe extern "C" fn myproc() -> *mut Proc {
    unsafe { push_off() };
    let p = unsafe { (*mycpu()).proc };
    unsafe { pop_off() };
    p
}

unsafe fn allocpid() -> c_int {
    let _guard = PID_LOCK.lock();
    let pid = unsafe { NEXT_PID };
    unsafe { NEXT_PID = pid + 1 };
    pid
}

unsafe fn allocproc() -> *mut Proc {
    let base = ptr::addr_of_mut!(PROCS).cast::<Proc>();
    let mut i = 0usize;

    while i < NPROC {
        let p = unsafe { base.add(i) };
        unsafe { lock_proc(p) };
        if unsafe { (*p).state } == UNUSED {
            unsafe {
                (*p).pid = allocpid();
                (*p).state = USED;
            }

            let tf = unsafe { kalloc() }.cast::<Trapframe>();
            if tf.is_null() {
                unsafe {
                    freeproc(p);
                    unlock_proc(p);
                }
                return ptr::null_mut();
            }
            unsafe { (*p).trapframe = tf };

            let pt = unsafe { proc_pagetable(p) };
            if pt.is_null() {
                unsafe {
                    freeproc(p);
                    unlock_proc(p);
                }
                return ptr::null_mut();
            }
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
        (*p).killed = 0;
        (*p).xstate = 0;
        (*p).state = UNUSED;
    }
}

#[no_mangle]
pub unsafe extern "C" fn proc_pagetable(p: *mut Proc) -> *mut u64 {
    let pagetable = unsafe { uvmcreate() };
    if pagetable.is_null() {
        return ptr::null_mut();
    }

    let trampoline_addr = ptr::addr_of!(trampoline) as u64;
    if unsafe {
        mappages(
            pagetable,
            TRAMPOLINE,
            PGSIZE,
            trampoline_addr,
            ((1u64 << 1) | (1u64 << 3)) as c_int,
        )
    } < 0
    {
        unsafe { uvmfree(pagetable, 0) };
        return ptr::null_mut();
    }

    if unsafe {
        mappages(
            pagetable,
            TRAPFRAME,
            PGSIZE,
            (*p).trapframe as u64,
            ((1u64 << 1) | (1u64 << 2)) as c_int,
        )
    } < 0
    {
        unsafe {
            uvmunmap(pagetable, TRAMPOLINE, 1, 0);
            uvmfree(pagetable, 0);
        }
        return ptr::null_mut();
    }

    pagetable
}

#[no_mangle]
pub unsafe extern "C" fn proc_freepagetable(pagetable: *mut u64, sz: u64) {
    unsafe {
        uvmunmap(pagetable, TRAMPOLINE, 1, 0);
        uvmunmap(pagetable, TRAPFRAME, 1, 0);
        uvmfree(pagetable, sz);
    }
}

#[no_mangle]
pub unsafe extern "C" fn userinit() {
    let p = unsafe { allocproc() };
    unsafe { INITPROC = p };

    unsafe {
        (*p).cwd = namei(b"/\0".as_ptr() as *const c_char);
        (*p).state = RUNNABLE;
        unlock_proc(p);
    }
}

#[no_mangle]
pub unsafe extern "C" fn growproc(n: c_int) -> c_int {
    let p = unsafe { myproc() };
    let mut sz = unsafe { (*p).sz };

    if n > 0 {
        if sz + n as u64 > TRAPFRAME {
            return -1;
        }
        sz = unsafe { uvmalloc((*p).pagetable, sz, sz + n as u64, (1u64 << 2) as c_int) };
        if sz == 0 {
            return -1;
        }
    } else if n < 0 {
        sz = unsafe { uvmdealloc((*p).pagetable, sz, sz.wrapping_add(n as i64 as u64)) };
    }

    unsafe { (*p).sz = sz };
    0
}

#[no_mangle]
pub unsafe extern "C" fn kfork() -> c_int {
    let p = unsafe { myproc() };
    let np = unsafe { allocproc() };
    if np.is_null() {
        return -1;
    }

    if unsafe { uvmcopy((*p).pagetable, (*np).pagetable, (*p).sz) } < 0 {
        unsafe {
            freeproc(np);
            unlock_proc(np);
        }
        return -1;
    }
    unsafe { (*np).sz = (*p).sz };

    unsafe {
        copy_raw(
            (*np).trapframe.cast::<u8>(),
            (*p).trapframe.cast::<u8>(),
            TRAPFRAME_SIZE,
        );
        (*(*np).trapframe).regs[A0_INDEX] = 0;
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
        (*np).state = RUNNABLE;
        unlock_proc(np);
    }

    pid
}

unsafe fn reparent(p: *mut Proc) {
    let base = ptr::addr_of_mut!(PROCS).cast::<Proc>();
    let mut i = 0usize;
    while i < NPROC {
        let pp = unsafe { base.add(i) };
        if unsafe { (*pp).parent } == p {
            unsafe {
                (*pp).parent = INITPROC;
                wakeup(INITPROC.cast::<c_void>());
            }
        }
        i += 1;
    }
}

#[no_mangle]
pub unsafe extern "C" fn kexit(status: c_int) -> ! {
    let p = unsafe { myproc() };

    if p == unsafe { INITPROC } {
        unsafe { panic(b"init exiting\0".as_ptr() as *const c_char) };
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

    unsafe {
        begin_op();
        iput((*p).cwd);
        end_op();
        (*p).cwd = ptr::null_mut();
    }

    let wait_guard = WAIT_LOCK.lock();
    unsafe {
        reparent(p);
        wakeup((*p).parent.cast::<c_void>());
        lock_proc(p);
        (*p).xstate = status;
        (*p).state = ZOMBIE;
    }
    drop(wait_guard);

    unsafe { sched() };
    unsafe { panic(b"zombie exit\0".as_ptr() as *const c_char) };
}

#[no_mangle]
pub unsafe extern "C" fn kwait(addr: u64) -> c_int {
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

                if unsafe { (*pp).state } == ZOMBIE {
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
                        } < 0
                    {
                        unsafe {
                            unlock_proc(pp);
                        }
                        return -1;
                    }

                    unsafe {
                        (*pp).parent = ptr::null_mut();
                        freeproc(pp);
                        unlock_proc(pp);
                    }
                    drop(wait_guard);
                    return pid;
                }

                unsafe { unlock_proc(pp) };
            }
            i += 1;
        }

        if !havekids || unsafe { killed(p) } != 0 {
            drop(wait_guard);
            return -1;
        }

        unsafe { sleep_prepare(p.cast::<c_void>()) };
        drop(wait_guard);
        unsafe { sleep() };
        wait_guard = WAIT_LOCK.lock();
    }
}

#[no_mangle]
pub unsafe extern "C" fn scheduler() -> ! {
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
            if unsafe { (*p).state } == RUNNABLE {
                unsafe {
                    (*p).state = RUNNING;
                    (*c).proc = p;
                    swtch(ptr::addr_of_mut!((*c).context), ptr::addr_of!((*p).context));
                    (*mycpu()).intena = 0;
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

#[no_mangle]
pub unsafe extern "C" fn sched() {
    let p = unsafe { myproc() };

    if unsafe { holding_proc(p) } == 0 {
        unsafe { panic(b"sched p->lock\0".as_ptr() as *const c_char) };
    }
    if unsafe { (*mycpu()).noff } != 1 {
        unsafe { panic(b"sched locks\0".as_ptr() as *const c_char) };
    }
    if unsafe { (*p).state } == RUNNING {
        unsafe { panic(b"sched RUNNING\0".as_ptr() as *const c_char) };
    }
    if unsafe { intr_get() } {
        unsafe { panic(b"sched interruptible\0".as_ptr() as *const c_char) };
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

#[export_name = "yield"]
pub unsafe extern "C" fn yield_cpu() {
    let p = unsafe { myproc() };
    unsafe {
        lock_proc(p);
        (*p).state = RUNNABLE;
        sched();
        unlock_proc(p);
    }
}

#[no_mangle]
pub unsafe extern "C" fn forkret() {
    let p = unsafe { myproc() };

    // Still holding p->lock from the scheduler.
    unsafe { unlock_proc(p) };

    if FIRST_FORKRET.swap(false, Ordering::Relaxed) {
        unsafe { fsinit(ROOTDEV) };

        let init = b"/init\0";
        let argv = [init.as_ptr() as *const c_char, ptr::null()];
        let argc = unsafe { kexec(init.as_ptr() as *const c_char, argv.as_ptr()) };
        unsafe { (*(*p).trapframe).regs[A0_INDEX] = argc as u64 };
        if argc == -1 {
            unsafe { panic(b"exec\0".as_ptr() as *const c_char) };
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

#[no_mangle]
pub unsafe extern "C" fn sleep_prepare(chan: *mut c_void) {
    let p = unsafe { myproc() };
    unsafe {
        lock_proc(p);
        if chan.is_null() {
            panic(b"sleep_prepare: zero chan\0".as_ptr() as *const c_char);
        }
        (*p).chan = chan;
        unlock_proc(p);
    }
}

#[no_mangle]
pub unsafe extern "C" fn sleep() {
    let p = unsafe { myproc() };
    unsafe {
        lock_proc(p);
        if !(*p).chan.is_null() {
            (*p).state = SLEEPING;
            sched();
        }
        unlock_proc(p);
    }
}

#[no_mangle]
pub unsafe extern "C" fn wakeup(chan: *mut c_void) {
    let base = ptr::addr_of_mut!(PROCS).cast::<Proc>();
    let mut i = 0usize;

    while i < NPROC {
        let p = unsafe { base.add(i) };
        unsafe { lock_proc(p) };
        if unsafe { (*p).chan } == chan {
            unsafe {
                (*p).chan = ptr::null_mut();
                if (*p).state == SLEEPING {
                    (*p).state = RUNNABLE;
                }
            }
        }
        unsafe { unlock_proc(p) };
        i += 1;
    }
}

#[no_mangle]
pub unsafe extern "C" fn kkill(pid: c_int) -> c_int {
    if pid == 0 {
        return -1;
    }

    let base = ptr::addr_of_mut!(PROCS).cast::<Proc>();
    let mut i = 0usize;

    while i < NPROC {
        let p = unsafe { base.add(i) };
        unsafe { lock_proc(p) };
        if unsafe { (*p).pid } == pid {
            unsafe {
                (*p).killed = 1;
                if (*p).state == SLEEPING {
                    (*p).state = RUNNABLE;
                }
                unlock_proc(p);
            }
            return 0;
        }
        unsafe { unlock_proc(p) };
        i += 1;
    }

    -1
}

#[no_mangle]
pub unsafe extern "C" fn setkilled(p: *mut Proc) {
    unsafe {
        lock_proc(p);
        (*p).killed = 1;
        unlock_proc(p);
    }
}

#[no_mangle]
pub unsafe extern "C" fn killed(p: *mut Proc) -> c_int {
    unsafe {
        lock_proc(p);
        let k = (*p).killed;
        unlock_proc(p);
        k
    }
}

#[no_mangle]
pub unsafe extern "C" fn either_copyout(
    user_dst: c_int,
    dst: u64,
    src: *mut c_void,
    len: u64,
) -> c_int {
    let p = unsafe { myproc() };
    if user_dst != 0 {
        unsafe { copyout((*p).pagetable, (*p).sz, dst, src.cast::<u8>(), len) }
    } else {
        unsafe { copy_raw(dst as *mut u8, src.cast::<u8>(), len as usize) };
        0
    }
}

#[no_mangle]
pub unsafe extern "C" fn either_copyin(
    dst: *mut c_void,
    user_src: c_int,
    src: u64,
    len: u64,
) -> c_int {
    let p = unsafe { myproc() };
    if user_src != 0 {
        unsafe { copyin((*p).pagetable, (*p).sz, dst.cast::<u8>(), src, len) }
    } else {
        unsafe { copy_raw(dst.cast::<u8>(), src as *const u8, len as usize) };
        0
    }
}

#[no_mangle]
pub unsafe extern "C" fn procdump() {
    static STATES: [&[u8]; 6] = [
        b"unused\0",
        b"used\0",
        b"sleep \0",
        b"runble\0",
        b"run   \0",
        b"zombie\0",
    ];

    unsafe { printk(b"\n\0".as_ptr()) };

    let base = ptr::addr_of_mut!(PROCS).cast::<Proc>();
    let mut i = 0usize;

    while i < NPROC {
        let p = unsafe { base.add(i) };
        if unsafe { (*p).state } == UNUSED {
            i += 1;
            continue;
        }

        let state = unsafe { (*p).state };
        let s = if state >= 0 && (state as usize) < STATES.len() {
            STATES[state as usize].as_ptr() as *const c_char
        } else {
            b"???\0".as_ptr() as *const c_char
        };

        unsafe {
            printk(
                b"%d %s %s\0".as_ptr(),
                (*p).pid,
                s,
                (*p).name.as_ptr() as *const c_char,
            );
            printk(b"\n\0".as_ptr());
        }

        i += 1;
    }
}
