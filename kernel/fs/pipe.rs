//! Pipe implementation.

use core::ffi::c_int;
use core::ptr::{self, NonNull};

use crate::error::{Errno, KResult};
use crate::fs::file::{filealloc, FileKind, FileRef};
use crate::mm::kalloc::PhysPage;
use crate::mm::vm::UserAddr;
use crate::param::PIPESIZE;
use crate::proc::process::{myproc, wakeup};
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
        WaitChannel::from_raw(unsafe { ptr::addr_of!((*pi).nread) })
    }

    #[inline]
    fn write_chan(pi: *mut Pipe) -> WaitChannel {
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

    pub(crate) unsafe fn read(&self, addr: UserAddr, n: c_int) -> KResult<c_int> {
        unsafe { piperead(self.as_ptr(), addr, n) }
    }

    pub(crate) unsafe fn write(&self, addr: UserAddr, n: c_int) -> KResult<c_int> {
        unsafe { pipewrite(self.as_ptr(), addr, n) }
    }
}

impl Drop for PipeEnd {
    fn drop(&mut self) {
        unsafe { pipeclose(self.as_ptr(), self.writable) };
    }
}

pub(crate) unsafe fn pipealloc() -> KResult<(FileRef, FileRef)> {
    let Some(mut file0) = (unsafe { filealloc() }) else {
        return Err(Errno::NoMem);
    };

    let Some(mut file1) = (unsafe { filealloc() }) else {
        return Err(Errno::NoMem);
    };

    let Some(page) = PhysPage::alloc() else {
        return Err(Errno::NoMem);
    };
    let pi = page.into_ptr().cast::<Pipe>();

    unsafe { ptr::write(pi, Pipe::new()) };

    file0.init(FileKind::Pipe(PipeEnd::new(pi, false)), true, false);
    file1.init(FileKind::Pipe(PipeEnd::new(pi, true)), false, true);

    Ok((file0, file1))
}

unsafe fn pipeclose(pi: *mut Pipe, writable: bool) {
    let guard = unsafe { (*pi).lock.lock() };

    if writable {
        unsafe { (*pi).writeopen = false };
        wakeup(Pipe::read_chan(pi));
    } else {
        unsafe { (*pi).readopen = false };
        wakeup(Pipe::write_chan(pi));
    }

    let free = unsafe { !(*pi).readopen && !(*pi).writeopen };
    drop(guard);

    if free {
        unsafe { drop(PhysPage::from_phys(pi as u64)) };
    }
}

unsafe fn pipewrite(pi: *mut Pipe, addr: UserAddr, n: c_int) -> KResult<c_int> {
    let pr = unsafe { myproc() };
    let mut guard = unsafe { (*pi).lock.lock() };
    let mut i = 0 as c_int;

    while i < n {
        if unsafe { !(*pi).readopen } || pr.killed() {
            drop(guard);
            return Err(Errno::Fault);
        }

        if unsafe { (*pi).nwrite == (*pi).nread.wrapping_add(PIPESIZE as u32) } {
            wakeup(Pipe::read_chan(pi));
            guard = guard.sleep(Pipe::write_chan(pi));
        } else {
            let mut buf = [0u8; 1];
            if pr
                .pagetable()
                .copyin(pr.sz(), addr.wrapping_add(i as u64), &mut buf)
                .is_err()
            {
                if i == 0 {
                    return Err(Errno::Fault);
                }
                break;
            }
            let ch = buf[0];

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

unsafe fn piperead(pi: *mut Pipe, addr: UserAddr, n: c_int) -> KResult<c_int> {
    let pr = unsafe { myproc() };
    let mut guard = unsafe { (*pi).lock.lock() };

    loop {
        if n <= 0 || unsafe { (*pi).nread != (*pi).nwrite || !(*pi).writeopen } {
            break;
        }
        if pr.killed() {
            drop(guard);
            return Err(Errno::Fault);
        }

        guard = guard.sleep(Pipe::read_chan(pi));
    }

    let mut i = 0 as c_int;
    while i < n {
        if unsafe { (*pi).nread == (*pi).nwrite } {
            break;
        }

        let ch = unsafe {
            let index = ((*pi).nread as usize) % PIPESIZE;
            (*pi).data[index]
        };

        if pr
            .pagetable()
            .copyout(pr.sz(), addr.wrapping_add(i as u64), &[ch])
            .is_err()
        {
            if i == 0 {
                return Err(Errno::Fault);
            }
            break;
        }

        unsafe { (*pi).nread = (*pi).nread.wrapping_add(1) };
        i += 1;
    }

    wakeup(Pipe::write_chan(pi));
    drop(guard);
    Ok(i)
}
