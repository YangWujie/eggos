//! Pipe implementation.

use core::ffi::{c_int, c_void};
use core::ptr;

use crate::error::{Errno, KResult};
use crate::fs::file::{filealloc, fileclose, File, FileKind};
use crate::mm::kalloc::{kalloc, kfree};
use crate::mm::vm::{copyin, copyout};
use crate::param::PIPESIZE;
use crate::proc::process::{killed, myproc, wakeup};
use crate::sync::spinlock::SpinLock;

pub struct Pipe {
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
}

pub(crate) unsafe fn pipealloc() -> KResult<(*mut File, *mut File)> {
    let Some(file0) = (unsafe { filealloc() }) else {
        return Err(Errno::NoMem);
    };
    let file0 = file0.as_ptr();

    let Some(file1) = (unsafe { filealloc() }) else {
        unsafe { fileclose(file0) };
        return Err(Errno::NoMem);
    };
    let file1 = file1.as_ptr();

    let Some(pi) = (unsafe { kalloc() }).map(|p| p.cast::<Pipe>()) else {
        unsafe {
            fileclose(file0);
            fileclose(file1);
        }
        return Err(Errno::NoMem);
    };
    let pi = pi.as_ptr();

    unsafe {
        ptr::write(pi, Pipe::new());

        (*file0).kind = FileKind::Pipe(pi);
        (*file0).readable = true;
        (*file0).writable = false;

        (*file1).kind = FileKind::Pipe(pi);
        (*file1).readable = false;
        (*file1).writable = true;
    }

    Ok((file0, file1))
}

pub(crate) unsafe fn pipeclose(pi: *mut Pipe, writable: bool) {
    let guard = unsafe { (*pi).lock.lock() };

    unsafe {
        if writable {
            (*pi).writeopen = false;
            wakeup(ptr::addr_of_mut!((*pi).nread).cast::<c_void>());
        } else {
            (*pi).readopen = false;
            wakeup(ptr::addr_of_mut!((*pi).nwrite).cast::<c_void>());
        }
    }

    let free = unsafe { !(*pi).readopen && !(*pi).writeopen };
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
        if unsafe { !(*pi).readopen || killed(pr) } {
            drop(guard);
            return Err(Errno::Fault);
        }

        if unsafe { (*pi).nwrite == (*pi).nread.wrapping_add(PIPESIZE as u32) } {
            unsafe { wakeup(ptr::addr_of_mut!((*pi).nread).cast::<c_void>()) };
            guard = guard.sleep(unsafe { ptr::addr_of!((*pi).nwrite).cast::<c_void>() });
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

    loop {
        if n <= 0 || unsafe { (*pi).nread != (*pi).nwrite || !(*pi).writeopen } {
            break;
        }
        if unsafe { killed(pr) } {
            drop(guard);
            return Err(Errno::Fault);
        }

        guard = guard.sleep(unsafe { ptr::addr_of!((*pi).nread).cast::<c_void>() });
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
