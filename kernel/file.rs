//! File descriptor table and file operations.

use core::ffi::{c_char, c_int, c_void};
use core::ptr;

use crate::pipe::{pipeclose, piperead, pipewrite, Pipe};
use crate::printk::panic;
use crate::proc::myproc;
use crate::spinlock::SpinLock;
use crate::vm::copyout;

const NFILE: usize = 100;
const NDEV: usize = 10;
const MAXOPBLOCKS: usize = 10;
const BSIZE: usize = 1024;

pub(crate) const FD_NONE: c_int = 0;
pub(crate) const FD_PIPE: c_int = 1;
pub(crate) const FD_INODE: c_int = 2;
pub(crate) const FD_DEVICE: c_int = 3;

pub type DevFn = unsafe extern "C" fn(c_int, u64, c_int) -> c_int;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Devsw {
    pub read: Option<DevFn>,
    pub write: Option<DevFn>,
}

#[no_mangle]
pub static mut devsw: [Devsw; NDEV] = [Devsw {
    read: None,
    write: None,
}; NDEV];

#[repr(C)]
#[derive(Clone, Copy)]
pub struct File {
    pub(crate) type_: c_int,
    pub(crate) ref_: c_int,
    pub(crate) readable: c_char,
    pub(crate) writable: c_char,
    pub(crate) pipe: *mut Pipe,
    pub(crate) ip: *mut c_void,
    pub(crate) off: u32,
    pub(crate) major: i16,
}

impl File {
    const fn new() -> Self {
        Self {
            type_: FD_NONE,
            ref_: 0,
            readable: 0,
            writable: 0,
            pipe: ptr::null_mut(),
            ip: ptr::null_mut(),
            off: 0,
            major: 0,
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct Stat {
    pub(crate) dev: c_int,
    pub(crate) ino: u32,
    pub(crate) type_: i16,
    pub(crate) nlink: i16,
    pub(crate) size: u64,
}

const _: () = assert!(core::mem::size_of::<File>() == 40);
const _: () = assert!(core::mem::size_of::<Stat>() == 24);

static FTABLE_LOCK: SpinLock = SpinLock::new(b"ftable\0");
static mut FILES: [File; NFILE] = [File::new(); NFILE];

extern "C" {
    fn ilock(ip: *mut c_void);
    fn iunlock(ip: *mut c_void);
    fn stati(ip: *mut c_void, st: *mut Stat);
    fn readi(ip: *mut c_void, user_dst: c_int, dst: u64, off: u32, n: u32) -> c_int;
    fn writei(ip: *mut c_void, user_src: c_int, src: u64, off: u32, n: u32) -> c_int;
    fn begin_op();
    fn end_op();
    fn iput(ip: *mut c_void);
}

#[no_mangle]
pub unsafe extern "C" fn fileinit() {
    // FTABLE_LOCK is statically initialized.
}

#[no_mangle]
pub unsafe extern "C" fn filealloc() -> *mut File {
    let _guard = FTABLE_LOCK.lock();
    let base = ptr::addr_of_mut!(FILES).cast::<File>();
    let mut i = 0usize;

    while i < NFILE {
        let f = unsafe { base.add(i) };
        if unsafe { (*f).ref_ } == 0 {
            unsafe { (*f).ref_ = 1 };
            return f;
        }
        i += 1;
    }

    ptr::null_mut()
}

#[no_mangle]
pub unsafe extern "C" fn filedup(f: *mut File) -> *mut File {
    let _guard = FTABLE_LOCK.lock();
    if unsafe { (*f).ref_ } < 1 {
        unsafe { panic(b"filedup\0".as_ptr() as *const c_char) };
    }
    unsafe { (*f).ref_ += 1 };
    f
}

#[no_mangle]
pub unsafe extern "C" fn fileclose(f: *mut File) {
    let guard = FTABLE_LOCK.lock();

    if unsafe { (*f).ref_ } < 1 {
        unsafe { panic(b"fileclose\0".as_ptr() as *const c_char) };
    }

    unsafe { (*f).ref_ -= 1 };
    if unsafe { (*f).ref_ } > 0 {
        drop(guard);
        return;
    }

    let ff = unsafe { *f };
    unsafe {
        (*f).ref_ = 0;
        (*f).type_ = FD_NONE;
    }
    drop(guard);

    if ff.type_ == FD_PIPE {
        unsafe { pipeclose(ff.pipe, ff.writable as c_int) };
    } else if ff.type_ == FD_INODE || ff.type_ == FD_DEVICE {
        unsafe {
            begin_op();
            iput(ff.ip);
            end_op();
        }
    }
}

#[no_mangle]
pub unsafe extern "C" fn filestat(f: *mut File, addr: u64) -> c_int {
    let p = unsafe { myproc() };

    if unsafe { (*f).type_ } == FD_INODE || unsafe { (*f).type_ } == FD_DEVICE {
        let mut st = Stat::default();
        unsafe {
            ilock((*f).ip);
            stati((*f).ip, &mut st);
            iunlock((*f).ip);
        }

        if unsafe {
            copyout(
                (*p).pagetable,
                (*p).sz,
                addr,
                &st as *const Stat as *const u8,
                core::mem::size_of::<Stat>() as u64,
            )
        } < 0
        {
            return -1;
        }
        return 0;
    }

    -1
}

#[no_mangle]
pub unsafe extern "C" fn fileread(f: *mut File, addr: u64, n: c_int) -> c_int {
    if unsafe { (*f).readable } == 0 || n < 0 {
        return -1;
    }

    match unsafe { (*f).type_ } {
        FD_PIPE => unsafe { piperead((*f).pipe, addr, n) },
        FD_DEVICE => {
            let major = unsafe { (*f).major };
            if major < 0 || major as usize >= NDEV {
                return -1;
            }
            let dev = unsafe { devsw[major as usize] };
            match dev.read {
                Some(read) => unsafe { read(1, addr, n) },
                None => -1,
            }
        }
        FD_INODE => unsafe {
            ilock((*f).ip);
            let r = readi((*f).ip, 1, addr, (*f).off, n as u32);
            if r > 0 {
                (*f).off += r as u32;
            }
            iunlock((*f).ip);
            r
        },
        _ => unsafe { panic(b"fileread\0".as_ptr() as *const c_char) },
    }
}

#[no_mangle]
pub unsafe extern "C" fn filewrite(f: *mut File, addr: u64, n: c_int) -> c_int {
    if unsafe { (*f).writable } == 0 || n < 0 {
        return -1;
    }

    match unsafe { (*f).type_ } {
        FD_PIPE => unsafe { pipewrite((*f).pipe, addr, n) },
        FD_DEVICE => {
            let major = unsafe { (*f).major };
            if major < 0 || major as usize >= NDEV {
                return -1;
            }
            let dev = unsafe { devsw[major as usize] };
            match dev.write {
                Some(write) => unsafe { write(1, addr, n) },
                None => -1,
            }
        }
        FD_INODE => {
            let max = ((MAXOPBLOCKS - 4) / 2) * BSIZE;
            let mut i = 0 as c_int;

            while i < n {
                let mut n1 = n - i;
                if n1 > max as c_int {
                    n1 = max as c_int;
                }

                unsafe {
                    begin_op();
                    ilock((*f).ip);
                }
                let r =
                    unsafe { writei((*f).ip, 1, addr.wrapping_add(i as u64), (*f).off, n1 as u32) };
                unsafe {
                    if r > 0 {
                        (*f).off += r as u32;
                    }
                    iunlock((*f).ip);
                    end_op();
                }

                if r != n1 {
                    break;
                }
                i += r;
            }

            if i == n {
                n
            } else {
                -1
            }
        }
        _ => unsafe { panic(b"filewrite\0".as_ptr() as *const c_char) },
    }
}
