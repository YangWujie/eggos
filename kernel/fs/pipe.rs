//! Pipe implementation.

#![warn(clippy::undocumented_unsafe_blocks)]

use core::ffi::c_int;
use core::ptr::{self, NonNull};

use crate::error::{Errno, KResult};
use crate::fs::file::{filealloc, FileKind, FileRef};
use crate::mm::kalloc::PhysPage;
use crate::mm::vm::UserAddr;
use crate::param::PIPESIZE;
use crate::proc::process::{wakeup, CurrentProc};
use crate::sync::spinlock::SpinLock;
use crate::sync::wait::WaitChannel;

struct Pipe {
    lock: SpinLock,
    data: [u8; PIPESIZE],
    nread: u32,
    nwrite: u32,
    readopen: bool,
    writeopen: bool,
}

impl Pipe {
    const fn new() -> Self {
        Self {
            lock: SpinLock::new(b"pipe\0"),
            data: [0; PIPESIZE],
            nread: 0,
            nwrite: 0,
            readopen: true,
            writeopen: true,
        }
    }

    #[inline]
    fn read_chan(pi: *mut Pipe) -> WaitChannel {
        // SAFETY: the pointer is only used as a stable identity token for the
        // pipe page's `nread` field and is never dereferenced by the channel.
        WaitChannel::from_raw(unsafe { ptr::addr_of!((*pi).nread) })
    }

    #[inline]
    fn write_chan(pi: *mut Pipe) -> WaitChannel {
        // SAFETY: the pointer is only used as a stable identity token for the
        // pipe page's `nwrite` field and is never dereferenced by the channel.
        WaitChannel::from_raw(unsafe { ptr::addr_of!((*pi).nwrite) })
    }
}

/// Owned handle to one end of a pipe.
pub(crate) struct PipeEnd {
    pi: NonNull<Pipe>,
    writable: bool,
}

impl PipeEnd {
    fn new(pi: *mut Pipe, writable: bool) -> Self {
        Self {
            pi: NonNull::new(pi).expect("pipe endpoint"),
            writable,
        }
    }

    #[inline]
    fn as_ptr(&self) -> *mut Pipe {
        self.pi.as_ptr()
    }

    pub(crate) fn read(
        &self,
        current: &mut CurrentProc,
        addr: UserAddr,
        n: c_int,
    ) -> KResult<c_int> {
        // SAFETY: `PipeEnd` owns a live, initialized `NonNull<Pipe>` for the
        // duration of this call.
        unsafe { piperead(self.as_ptr(), current, addr, n) }
    }

    pub(crate) fn write(
        &self,
        current: &mut CurrentProc,
        addr: UserAddr,
        n: c_int,
    ) -> KResult<c_int> {
        // SAFETY: `PipeEnd` owns a live, initialized `NonNull<Pipe>` for the
        // duration of this call.
        unsafe { pipewrite(self.as_ptr(), current, addr, n) }
    }
}

impl Drop for PipeEnd {
    fn drop(&mut self) {
        // SAFETY: `self.pi` remains valid until this final endpoint is closed;
        // `pipeclose` frees the page only when both ends are closed.
        unsafe { pipeclose(self.as_ptr(), self.writable) };
    }
}

pub(crate) fn pipealloc() -> KResult<(FileRef, FileRef)> {
    // SAFETY: allocated file-table slots are initialized by this function
    // before being installed in the current process.
    let Some(mut file0) = (unsafe { filealloc() }) else {
        return Err(Errno::NoMem);
    };

    // SAFETY: as above, second file-table slot is freshly allocated.
    let Some(mut file1) = (unsafe { filealloc() }) else {
        return Err(Errno::NoMem);
    };

    let Some(page) = PhysPage::alloc() else {
        return Err(Errno::NoMem);
    };
    let pi = page.into_ptr().cast::<Pipe>();

    // SAFETY: `page` is a freshly allocated page transferred to the pipe
    // lifetime; `ptr::write` initializes the whole `Pipe` value before
    // endpoints can access it (the allocator's junk bytes remain outside it).
    unsafe { ptr::write(pi, Pipe::new()) };

    file0.init(FileKind::Pipe(PipeEnd::new(pi, false)), true, false);
    file1.init(FileKind::Pipe(PipeEnd::new(pi, true)), false, true);

    Ok((file0, file1))
}

unsafe fn pipeclose(pi: *mut Pipe, writable: bool) {
    // SAFETY: `pi` points to the pipe page owned by the endpoint being dropped;
    // the lock serializes open-flag updates with readers/writers.
    let guard = unsafe { (*pi).lock.lock() };

    if writable {
        // SAFETY: pipe open flags are protected by the pipe lock.
        unsafe { (*pi).writeopen = false };
        wakeup(Pipe::read_chan(pi));
    } else {
        // SAFETY: pipe open flags are protected by the pipe lock.
        unsafe { (*pi).readopen = false };
        wakeup(Pipe::write_chan(pi));
    }

    // SAFETY: both open flags are read while holding the pipe lock and no
    // other endpoint remains once both are false.
    let free = unsafe { !(*pi).readopen && !(*pi).writeopen };
    drop(guard);

    if free {
        // SAFETY: both endpoints are gone and the lock was dropped, so this
        // function exclusively owns the pipe page and can reclaim it.
        unsafe { drop(PhysPage::from_phys(pi as u64)) };
    }
}

/// Write to a pipe page.
///
/// # Safety
///
/// `pi` must point to a live, initialized `Pipe` that remains valid and
/// exclusively accessible through the pipe endpoints for the call.
unsafe fn pipewrite(
    pi: *mut Pipe,
    current: &mut CurrentProc,
    addr: UserAddr,
    n: c_int,
) -> KResult<c_int> {
    // SAFETY: `pi` is valid for the endpoint lifetime; the lock serializes
    // buffer fields and open flags with the other pipe operations.
    let mut guard = unsafe { (*pi).lock.lock() };
    let mut i = 0 as c_int;

    while i < n {
        // SAFETY: pipe open flags are protected by the pipe lock.
        if unsafe { !(*pi).readopen } || current.killed() {
            drop(guard);
            return Err(Errno::Fault);
        }

        // SAFETY: ring indices are protected by the pipe lock.
        if unsafe { (*pi).nwrite == (*pi).nread.wrapping_add(PIPESIZE as u32) } {
            wakeup(Pipe::read_chan(pi));
            guard = guard.sleep(Pipe::write_chan(pi));
        } else {
            let mut buf = [0u8; 1];
            if current
                .copyin(addr.wrapping_add(i as u64), &mut buf)
                .is_err()
            {
                if i == 0 {
                    return Err(Errno::Fault);
                }
                break;
            }
            let ch = buf[0];

            // SAFETY: the pipe lock is held, `index < PIPESIZE`, and updates to
            // the buffer/ring counters are serialized with piperead.
            unsafe {
                let index = ((*pi).nwrite as usize) % PIPESIZE;
                (*pi).data[index] = ch;
                (*pi).nwrite = (*pi).nwrite.wrapping_add(1);
            }
            i += 1;
        }
    }

    wakeup(Pipe::read_chan(pi));
    drop(guard);
    Ok(i)
}

/// Read from a pipe page.
///
/// # Safety
///
/// `pi` must point to a live, initialized `Pipe` that remains valid and
/// exclusively accessible through the pipe endpoints for the call.
unsafe fn piperead(
    pi: *mut Pipe,
    current: &mut CurrentProc,
    addr: UserAddr,
    n: c_int,
) -> KResult<c_int> {
    // SAFETY: `pi` is valid for the endpoint lifetime; the lock serializes
    // buffer fields and open flags with the other pipe operations.
    let mut guard = unsafe { (*pi).lock.lock() };

    loop {
        // SAFETY: ring indices and open flags are protected by the pipe lock.
        if n <= 0 || unsafe { (*pi).nread != (*pi).nwrite || !(*pi).writeopen } {
            break;
        }
        if current.killed() {
            drop(guard);
            return Err(Errno::Fault);
        }

        guard = guard.sleep(Pipe::read_chan(pi));
    }

    let mut i = 0 as c_int;
    while i < n {
        // SAFETY: ring indices are protected by the pipe lock.
        if unsafe { (*pi).nread == (*pi).nwrite } {
            break;
        }

        // SAFETY: the pipe lock is held and `index < PIPESIZE`; data is
        // synchronized with writer updates under the same lock.
        let ch = unsafe {
            let index = ((*pi).nread as usize) % PIPESIZE;
            (*pi).data[index]
        };

        if current.copyout(addr.wrapping_add(i as u64), &[ch]).is_err() {
            if i == 0 {
                return Err(Errno::Fault);
            }
            break;
        }

        // SAFETY: ring indices are protected by the pipe lock.
        unsafe { (*pi).nread = (*pi).nread.wrapping_add(1) };
        i += 1;
    }

    wakeup(Pipe::write_chan(pi));
    drop(guard);
    Ok(i)
}
