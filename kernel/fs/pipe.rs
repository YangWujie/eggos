//! Pipe implementation.

use core::ffi::{c_int, c_void};
use core::ptr;

use crate::error::{Errno, KResult};
use crate::fs::file::{filealloc, fileclose, File, FD_PIPE};
use crate::mm::kalloc::{kalloc, kfree};
use crate::mm::vm::{copyin, copyout};
use crate::proc::process::{killed, myproc, sleep, sleep_prepare, wakeup};
use crate::sync::spinlock::SpinLock;

const PIPESIZE: usize = 512;

pub struct Pipe {
    lock: SpinLock,
    data: [u8; PIPESIZE],
    nread: u32,
    nwrite: u32,
    readopen: c_int,
    writeopen: c_int,
}

impl Pipe {
    const fn new() -> Self {
        Self {
            lock: SpinLock::new(b"pipe\0"),
            data: [0; PIPESIZE],
            nread: 0,
            nwrite: 0,
            readopen: 1,
            writeopen: 1,
        }
    }
}

#[no_mangle]
pub(crate) unsafe fn pipealloc(f0: *mut *mut File, f1: *mut *mut File) -> KResult<()> {
    unsafe {
        *f0 = ptr::null_mut();
        *f1 = ptr::null_mut();
    }

    let Some(file0) = (unsafe { filealloc() }) else {
        return Err(Errno::NoMem);
    };
    let file0 = file0.as_ptr();
    unsafe { *f0 = file0 };

    let Some(file1) = (unsafe { filealloc() }) else {
        unsafe {
            fileclose(file0);
            *f0 = ptr::null_mut();
        }
        return Err(Errno::NoMem);
    };
    let file1 = file1.as_ptr();
    unsafe { *f1 = file1 };

    let Some(pi) = (unsafe { kalloc() }).map(|p| p.cast::<Pipe>()) else {
        unsafe {
            fileclose(file0);
            fileclose(file1);
            *f0 = ptr::null_mut();
            *f1 = ptr::null_mut();
        }
        return Err(Errno::NoMem);
    };
    let pi = pi.as_ptr();

    unsafe {
        ptr::write(pi, Pipe::new());

        (*file0).kind = FD_PIPE;
        (*file0).readable = 1;
        (*file0).writable = 0;
        (*file0).pipe = pi;

        (*file1).kind = FD_PIPE;
        (*file1).readable = 0;
        (*file1).writable = 1;
        (*file1).pipe = pi;
    }

    Ok(())
}

#[no_mangle]
pub(crate) unsafe extern "C" fn pipeclose(pi: *mut Pipe, writable: c_int) {
    let guard = unsafe { (*pi).lock.lock() };

    unsafe {
        if writable != 0 {
            (*pi).writeopen = 0;
            wakeup(ptr::addr_of_mut!((*pi).nread).cast::<c_void>());
        } else {
            (*pi).readopen = 0;
            wakeup(ptr::addr_of_mut!((*pi).nwrite).cast::<c_void>());
        }
    }

    let free = unsafe { (*pi).readopen == 0 && (*pi).writeopen == 0 };
    drop(guard);

    if free {
        unsafe { kfree(pi.cast::<c_void>()) };
    }
}

pub(crate) unsafe fn pipewrite(pi: *mut Pipe, addr: u64, n: c_int) -> KResult<c_int> {
    let pr = unsafe { myproc() };
    let mut guard = unsafe { (*pi).lock.lock() };
    let mut i = 0 as c_int;

    while i < n {
        if unsafe { (*pi).readopen == 0 || killed(pr) } {
            drop(guard);
            return Err(Errno::Fault);
        }

        if unsafe { (*pi).nwrite == (*pi).nread.wrapping_add(PIPESIZE as u32) } {
            unsafe {
                wakeup(ptr::addr_of_mut!((*pi).nread).cast::<c_void>());
                sleep_prepare(ptr::addr_of_mut!((*pi).nwrite).cast::<c_void>());
            }
            drop(guard);
            unsafe { sleep() };
            guard = unsafe { (*pi).lock.lock() };
        } else {
            let mut ch = 0u8;
            if unsafe {
                copyin(
                    (*pr).pagetable,
                    (*pr).sz,
                    &mut ch,
                    addr.wrapping_add(i as u64),
                    1,
                )
            }
            .is_err()
            {
                if i == 0 {
                    return Err(Errno::Fault);
                }
                break;
            }

            unsafe {
                let index = ((*pi).nwrite as usize) % PIPESIZE;
                (*pi).data[index] = ch;
                (*pi).nwrite = (*pi).nwrite.wrapping_add(1);
            }
            i += 1;
        }
    }

    unsafe { wakeup(ptr::addr_of_mut!((*pi).nread).cast::<c_void>()) };
    drop(guard);
    Ok(i)
}

pub(crate) unsafe fn piperead(pi: *mut Pipe, addr: u64, n: c_int) -> KResult<c_int> {
    let pr = unsafe { myproc() };
    let mut guard = unsafe { (*pi).lock.lock() };

    while n > 0 && unsafe { (*pi).nread == (*pi).nwrite && (*pi).writeopen != 0 } {
        if unsafe { killed(pr) } {
            drop(guard);
            return Err(Errno::Fault);
        }

        unsafe {
            sleep_prepare(ptr::addr_of_mut!((*pi).nread).cast::<c_void>());
        }
        drop(guard);
        unsafe { sleep() };
        guard = unsafe { (*pi).lock.lock() };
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

        if unsafe {
            copyout(
                (*pr).pagetable,
                (*pr).sz,
                addr.wrapping_add(i as u64),
                &ch,
                1,
            )
        }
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

    unsafe { wakeup(ptr::addr_of_mut!((*pi).nwrite).cast::<c_void>()) };
    drop(guard);
    Ok(i)
}
