#![no_std]
#![no_main]

//! Rust port of xv6's `usertests`: test bodies followed by the test runner.

use core::cell::UnsafeCell;
use core::ptr::{self, NonNull};
use xv6user::abi::{Errno, STAT_SIZE, SYS_GETPID};
use xv6user::sys;
use xv6user::testing::{free_raw, malloc_raw};
use xv6user::{
    format, print, print_to, println, vec, Stat, String, Vec, O_CREATE, O_RDONLY, O_RDWR, O_TRUNC,
    O_WRONLY, T_DIR,
};

const BSIZE: usize = 1024;
const MAXOPBLOCKS: usize = 10;
const BUFSZ: usize = (MAXOPBLOCKS + 2) * BSIZE;
const MAXFILE: usize = 12 + BSIZE / 4;
const MAXPATH: usize = 128;
const PGSIZE: usize = 4096;
const MAXVA: usize = 1 << 38;

/// Single-threaded scratch storage shared by tests, like the C globals.
struct Scratch<const N: usize> {
    bytes: UnsafeCell<[u8; N]>,
}

// SAFETY: xv6 user programs are single-threaded, so tests access scratch
// storage sequentially.
unsafe impl<const N: usize> Sync for Scratch<N> {}

impl<const N: usize> Scratch<N> {
    const fn new() -> Self {
        Self {
            bytes: UnsafeCell::new([0; N]),
        }
    }

    fn as_ptr(&self) -> *mut u8 {
        self.bytes.get().cast::<u8>()
    }

    fn slice_mut(&self, n: usize) -> &'static mut [u8] {
        assert!(n <= N, "scratch slice too large");
        // SAFETY: tests run single-threaded and only one slice is live at a time.
        unsafe { core::slice::from_raw_parts_mut(self.as_ptr(), n) }
    }
}

// Global scratch buffer shared by many tests, like the C `char buf[BUFSZ]`.
static BUF: Scratch<BUFSZ> = Scratch::new();
// `uninit` for bsstest; must not be explicitly zero-initialized by the program,
// but in Rust a static array is automatically zero-initialized in .bss.
static UNINIT: Scratch<10000> = Scratch::new();

fn buf() -> *mut u8 {
    BUF.as_ptr()
}

fn buf_slice(n: usize) -> &'static mut [u8] {
    BUF.slice_mut(n)
}

fn uninit_ptr() -> *mut u8 {
    UNINIT.as_ptr()
}

fn memset(p: *mut u8, c: u8, n: usize) {
    for i in 0..n {
        unsafe { ptr::write_volatile(p.add(i), c) };
    }
}

fn sbrk_error(p: *mut u8) -> bool {
    (p as isize) < 0
}

fn cstr(s: &str) -> Vec<u8> {
    sys::cstr(s)
}

// what if you pass ridiculous pointers to system calls
// that read user memory with copyin?
fn copyin(s: &str) {
    let _ = s;
    let addrs: [u64; 5] = [
        0x80000000,
        0x3fffffe000,
        0x3ffffff000,
        0x4000000000,
        0xffffffffffffffff,
    ];

    for &addr in addrs.iter() {
        let fd = sys::open("copyin1", O_CREATE | O_WRONLY);
        if fd < 0 {
            println!("open(copyin1) failed");
            sys::exit(1);
        }
        let n = unsafe { sys::sys_write(fd, addr as *const u8, 8192) };
        if n >= 0 {
            println!(
                "write(fd, 0x{:x}, 8192) returned {}, not a negative error",
                addr, n
            );
            sys::exit(1);
        }
        sys::close(fd);
        sys::unlink("copyin1");

        let n = unsafe { sys::sys_write(1, addr as *const u8, 8192) };
        if n > 0 {
            println!(
                "write(1, 0x{:x}, 8192) returned {}, not negative or 0",
                addr, n
            );
            sys::exit(1);
        }

        let mut fds = [0i32; 2];
        if sys::pipe(&mut fds) < 0 {
            println!("pipe() failed");
            sys::exit(1);
        }
        let n = unsafe { sys::sys_write(fds[1], addr as *const u8, 8192) };
        if n > 0 {
            println!(
                "write(pipe, 0x{:x}, 8192) returned {}, not negative or 0",
                addr, n
            );
            sys::exit(1);
        }
        sys::close(fds[0]);
        sys::close(fds[1]);
    }
}

// what if you pass ridiculous pointers to system calls
// that write user memory with copyout?
fn copyout(s: &str) {
    let _ = s;
    let addrs: [u64; 6] = [
        0,
        0x80000000,
        0x3fffffe000,
        0x3ffffff000,
        0x4000000000,
        0xffffffffffffffff,
    ];

    for &addr in addrs.iter() {
        let fd = sys::open("README", 0);
        if fd < 0 {
            println!("open(README) failed");
            sys::exit(1);
        }
        let n = unsafe { sys::sys_read(fd, addr as *mut u8, 8192) };
        if n > 0 {
            println!(
                "read(fd, 0x{:x}, 8192) returned {}, not negative or 0",
                addr, n
            );
            sys::exit(1);
        }
        sys::close(fd);

        let mut fds = [0i32; 2];
        if sys::pipe(&mut fds) < 0 {
            println!("pipe() failed");
            sys::exit(1);
        }
        let n = sys::write(fds[1], b"x");
        if n != 1 {
            println!("pipe write failed");
            sys::exit(1);
        }
        let n = unsafe { sys::sys_read(fds[0], addr as *mut u8, 8192) };
        if n > 0 {
            println!(
                "read(pipe, 0x{:x}, 8192) returned {}, not negative or 0",
                addr, n
            );
            sys::exit(1);
        }
        sys::close(fds[0]);
        sys::close(fds[1]);
    }
}

// what if you pass ridiculous string pointers to system calls?
fn copyinstr1(s: &str) {
    let _ = s;
    let addrs: [u64; 5] = [
        0x80000000,
        0x3fffffe000,
        0x3ffffff000,
        0x4000000000,
        0xffffffffffffffff,
    ];

    for &addr in addrs.iter() {
        let fd = unsafe { sys::open_raw(addr as *const u8, O_CREATE | O_WRONLY) };
        if fd >= 0 {
            println!("open(0x{:x}) returned {}, not a negative error", addr, fd);
            sys::exit(1);
        }
    }
}

// what if a string system call argument is exactly the size
// of the kernel buffer it is copied into, so that the null
// would fall just beyond the end of the kernel buffer?
fn copyinstr2(s: &str) {
    let _ = s;
    let mut b = vec![b'x'; MAXPATH];
    b.push(0);
    let bs = String::from_utf8_lossy(&b[..MAXPATH]).into_owned();

    let ret = unsafe { sys::unlink_raw(b.as_ptr()) };
    if ret >= 0 {
        println!("unlink({}) unexpectedly returned {}", bs, ret);
        sys::exit(1);
    }

    let fd = unsafe { sys::open_raw(b.as_ptr(), O_CREATE | O_WRONLY) };
    if fd >= 0 {
        println!("open({}) unexpectedly returned {}", bs, fd);
        sys::exit(1);
    }

    let ret = unsafe { sys::link_raw(b.as_ptr(), b.as_ptr()) };
    if ret >= 0 {
        println!("link({}, {}) unexpectedly returned {}", bs, bs, ret);
        sys::exit(1);
    }

    let arg = cstr("xx");
    let args = [arg.as_ptr(), ptr::null()];
    let ret = unsafe { sys::exec_raw(b.as_ptr(), args.as_ptr()) };
    if ret >= 0 {
        println!("exec({}) unexpectedly returned {}", bs, ret);
        sys::exit(1);
    }

    let pid = sys::fork();
    if pid < 0 {
        println!("fork failed");
        sys::exit(1);
    }
    if pid == 0 {
        let mut big = vec![b'x'; PGSIZE];
        big.push(0);
        let bp = big.as_ptr();
        let args2 = [bp, bp, bp, ptr::null()];
        let ret = unsafe { sys::exec_raw(cstr("echo").as_ptr(), args2.as_ptr()) };
        if ret >= 0 {
            println!("exec(echo, BIG) unexpectedly returned {}", ret);
            sys::exit(1);
        }
        sys::exit(747); // OK
    }

    let mut st: i32 = 0;
    sys::wait(Some(&mut st));
    if st != 747 {
        println!("exec(echo, BIG) succeeded, should have failed");
        sys::exit(1);
    }
}

// what if a string argument crosses over the end of last user page?
fn copyinstr3(s: &str) {
    let _ = s;
    sys::sbrk(8192);
    let mut top = sys::sbrk(0) as usize;
    if !top.is_multiple_of(PGSIZE) {
        sys::sbrk((PGSIZE - (top % PGSIZE)) as i32);
    }
    top = sys::sbrk(0) as usize;
    if !top.is_multiple_of(PGSIZE) {
        println!("oops");
        sys::exit(1);
    }

    let b = (top - 1) as *mut u8;
    unsafe {
        *b = b'x';
    }

    let ret = unsafe { sys::unlink_raw(b as *const u8) };
    if ret != Errno::Fault.neg_code() {
        println!(
            "unlink({}) returned {}, not -EFAULT",
            unsafe { sys::cstr_to_string(b as *const u8) },
            ret
        );
        sys::exit(1);
    }

    let fd = unsafe { sys::open_raw(b as *const u8, O_CREATE | O_WRONLY) };
    if fd != Errno::Fault.neg_code() {
        println!(
            "open({}) returned {}, not -EFAULT",
            unsafe { sys::cstr_to_string(b as *const u8) },
            fd
        );
        sys::exit(1);
    }

    let ret = unsafe { sys::link_raw(b as *const u8, b as *const u8) };
    if ret != Errno::Fault.neg_code() {
        println!(
            "link({}, {}) returned {}, not -EFAULT",
            unsafe { sys::cstr_to_string(b as *const u8) },
            unsafe { sys::cstr_to_string(b as *const u8) },
            ret
        );
        sys::exit(1);
    }

    let arg = cstr("xx");
    let args = [arg.as_ptr(), ptr::null()];
    let ret = unsafe { sys::exec_raw(b as *const u8, args.as_ptr()) };
    if ret != Errno::Fault.neg_code() {
        println!(
            "exec({}) returned {}, not -EFAULT",
            unsafe { sys::cstr_to_string(b as *const u8) },
            ret
        );
        sys::exit(1);
    }
}

// See if the kernel refuses to read/write user memory that the
// application doesn't have anymore, because it returned it.
fn rwsbrk(s: &str) {
    let _ = s;

    let a = sys::sbrk(8192);

    if sbrk_error(a) {
        println!("sbrk(rwsbrk) failed");
        sys::exit(1);
    }

    if sbrk_error(sys::sbrk(-8192)) {
        println!("sbrk(rwsbrk) shrink failed");
        sys::exit(1);
    }

    let fd = sys::open("rwsbrk", O_CREATE | O_WRONLY);
    if fd < 0 {
        println!("open(rwsbrk) failed");
        sys::exit(1);
    }
    let p = (a as usize + PGSIZE) as *const u8;
    let n = unsafe { sys::sys_write(fd, p, 1024) };
    if n >= 0 {
        println!(
            "write(fd, 0x{:x}, 1024) returned {}, not a negative error",
            p as usize, n
        );
        sys::exit(1);
    }
    sys::close(fd);
    sys::unlink("rwsbrk");

    let fd = sys::open("README", O_RDONLY);
    if fd < 0 {
        println!("open(README) failed");
        sys::exit(1);
    }
    let p = (a as usize + PGSIZE) as *mut u8;
    let n = unsafe { sys::sys_read(fd, p, 10) };
    if n >= 0 {
        println!(
            "read(fd, 0x{:x}, 10) returned {}, not a negative error",
            p as usize, n
        );
        sys::exit(1);
    }
    sys::close(fd);

    sys::exit(0);
}

// test O_TRUNC.
fn truncate1(s: &str) {
    let mut buf = [0u8; 32];

    sys::unlink("truncfile");
    let fd1 = sys::open("truncfile", O_CREATE | O_WRONLY | O_TRUNC);
    sys::write(fd1, b"abcd");
    sys::close(fd1);

    let fd2 = sys::open("truncfile", O_RDONLY);
    let mut n = sys::read(fd2, &mut buf);
    if n != 4 {
        println!("{}: read {} bytes, wanted 4", s, n);
        sys::exit(1);
    }

    let fd1 = sys::open("truncfile", O_WRONLY | O_TRUNC);

    let fd3 = sys::open("truncfile", O_RDONLY);
    n = sys::read(fd3, &mut buf);
    if n != 0 {
        println!("aaa fd3={}", fd3);
        println!("{}: read {} bytes, wanted 0", s, n);
        sys::exit(1);
    }

    n = sys::read(fd2, &mut buf);
    if n != 0 {
        println!("bbb fd2={}", fd2);
        println!("{}: read {} bytes, wanted 0", s, n);
        sys::exit(1);
    }

    sys::write(fd1, b"abcdef");

    n = sys::read(fd3, &mut buf);
    if n != 6 {
        println!("{}: read {} bytes, wanted 6", s, n);
        sys::exit(1);
    }

    n = sys::read(fd2, &mut buf);
    if n != 2 {
        println!("{}: read {} bytes, wanted 2", s, n);
        sys::exit(1);
    }

    sys::unlink("truncfile");

    sys::close(fd1);
    sys::close(fd2);
    sys::close(fd3);
}

// write to an open FD whose file has just been truncated.
// this causes a write at an offset beyond the end of the file.
// such writes fail on xv6 (unlike POSIX) but at least
// they don't crash.
fn truncate2(s: &str) {
    sys::unlink("truncfile");

    let fd1 = sys::open("truncfile", O_CREATE | O_TRUNC | O_WRONLY);
    sys::write(fd1, b"abcd");

    let fd2 = sys::open("truncfile", O_TRUNC | O_WRONLY);

    let n = sys::write(fd1, b"x");
    if n != Errno::Inval.neg_code() {
        println!("{}: write returned {}, expected -EINVAL", s, n);
        sys::exit(1);
    }

    sys::unlink("truncfile");
    sys::close(fd1);
    sys::close(fd2);
}

fn truncate3(s: &str) {
    sys::close(sys::open("truncfile", O_CREATE | O_TRUNC | O_WRONLY));

    let pid = sys::fork();
    if pid < 0 {
        println!("{}: fork failed", s);
        sys::exit(1);
    }

    if pid == 0 {
        for _ in 0..100 {
            let mut buf = [0u8; 32];
            let fd = sys::open("truncfile", O_WRONLY);
            if fd < 0 {
                println!("{}: open failed", s);
                sys::exit(1);
            }
            let n = sys::write(fd, b"1234567890");
            if n != 10 {
                println!("{}: write got {}, expected 10", s, n);
                sys::exit(1);
            }
            sys::close(fd);
            let fd = sys::open("truncfile", O_RDONLY);
            sys::read(fd, &mut buf);
            sys::close(fd);
        }
        sys::exit(0);
    }

    for _ in 0..150 {
        let fd = sys::open("truncfile", O_CREATE | O_WRONLY | O_TRUNC);
        if fd < 0 {
            println!("{}: open failed", s);
            sys::exit(1);
        }
        let n = sys::write(fd, b"xxx");
        if n != 3 {
            println!("{}: write got {}, expected 3", s, n);
            sys::exit(1);
        }
        sys::close(fd);
    }

    let mut xstatus: i32 = 0;
    sys::wait(Some(&mut xstatus));
    sys::unlink("truncfile");
    sys::exit(xstatus);
}

// does chdir() call iput(p->cwd) in a transaction?
fn iputtest(s: &str) {
    if sys::mkdir("iputdir") < 0 {
        println!("{}: mkdir failed", s);
        sys::exit(1);
    }
    if sys::chdir("iputdir") < 0 {
        println!("{}: chdir iputdir failed", s);
        sys::exit(1);
    }
    if sys::unlink("../iputdir") < 0 {
        println!("{}: unlink ../iputdir failed", s);
        sys::exit(1);
    }
    if sys::chdir("/") < 0 {
        println!("{}: chdir / failed", s);
        sys::exit(1);
    }
}

// does exit() call iput(p->cwd) in a transaction?
fn exitiputtest(s: &str) {
    let pid = sys::fork();
    if pid < 0 {
        println!("{}: fork failed", s);
        sys::exit(1);
    }
    if pid == 0 {
        if sys::mkdir("iputdir") < 0 {
            println!("{}: mkdir failed", s);
            sys::exit(1);
        }
        if sys::chdir("iputdir") < 0 {
            println!("{}: child chdir failed", s);
            sys::exit(1);
        }
        if sys::unlink("../iputdir") < 0 {
            println!("{}: unlink ../iputdir failed", s);
            sys::exit(1);
        }
        sys::exit(0);
    }
    let mut xstatus: i32 = 0;
    sys::wait(Some(&mut xstatus));
    sys::exit(xstatus);
}

// does the error path in open() for attempt to write a
// directory call iput() in a transaction?
// needs a hacked kernel that pauses just after the namei()
// call in sys_open():
//    if((ip = namei(path)) == 0)
//      return -1;
//    {
//      int i;
//      for(i = 0; i < 10000; i++)
//        yield();
//    }
fn openiputtest(s: &str) {
    if sys::mkdir("oidir") < 0 {
        println!("{}: mkdir oidir failed", s);
        sys::exit(1);
    }
    let pid = sys::fork();
    if pid < 0 {
        println!("{}: fork failed", s);
        sys::exit(1);
    }
    if pid == 0 {
        let fd = sys::open("oidir", O_RDWR);
        if fd >= 0 {
            println!("{}: open directory for write succeeded", s);
            sys::exit(1);
        }
        sys::exit(0);
    }
    sys::pause(1);
    if sys::unlink("oidir") != 0 {
        println!("{}: unlink failed", s);
        sys::exit(1);
    }
    let mut xstatus: i32 = 0;
    sys::wait(Some(&mut xstatus));
    sys::exit(xstatus);
}

// simple file system tests

fn opentest(s: &str) {
    let fd = sys::open("echo", 0);
    if fd < 0 {
        println!("{}: open echo failed!", s);
        sys::exit(1);
    }
    sys::close(fd);
    let fd = sys::open("doesnotexist", 0);
    if fd >= 0 {
        println!("{}: open doesnotexist succeeded!", s);
        sys::exit(1);
    }
}

fn writetest(s: &str) {
    const N: i32 = 100;
    const SZ: i32 = 10;

    let fd = sys::open("small", O_CREATE | O_RDWR);
    if fd < 0 {
        println!("{}: error: creat small failed!", s);
        sys::exit(1);
    }
    let mut i = 0;
    while i < N {
        if sys::write(fd, b"aaaaaaaaaa") != SZ {
            println!("{}: error: write aa {} new file failed", s, i);
            sys::exit(1);
        }
        if sys::write(fd, b"bbbbbbbbbb") != SZ {
            println!("{}: error: write bb {} new file failed", s, i);
            sys::exit(1);
        }
        i += 1;
    }
    sys::close(fd);
    let fd = sys::open("small", O_RDONLY);
    if fd < 0 {
        println!("{}: error: open small failed!", s);
        sys::exit(1);
    }
    let i = sys::read(fd, buf_slice((N * SZ * 2) as usize));
    if i != N * SZ * 2 {
        println!("{}: read failed", s);
        sys::exit(1);
    }
    sys::close(fd);

    if sys::unlink("small") < 0 {
        println!("{}: unlink small failed", s);
        sys::exit(1);
    }
}

fn writebig(s: &str) {
    let fd = sys::open("big", O_CREATE | O_RDWR);
    if fd < 0 {
        println!("{}: error: creat big failed!", s);
        sys::exit(1);
    }

    for i in 0..MAXFILE {
        unsafe {
            *(buf() as *mut i32) = i as i32;
        }
        if unsafe { sys::sys_write(fd, buf() as *const u8, BSIZE) } != BSIZE as i32 {
            println!("{}: error: write big file failed i={}", s, i);
            sys::exit(1);
        }
    }

    sys::close(fd);

    let fd = sys::open("big", O_RDONLY);
    if fd < 0 {
        println!("{}: error: open big failed!", s);
        sys::exit(1);
    }

    let mut n: i32 = 0;
    loop {
        let i = unsafe { sys::sys_read(fd, buf(), BSIZE) };
        if i == 0 {
            if n != MAXFILE as i32 {
                print!("{}: read only {} blocks from big", s, n);
                sys::exit(1);
            }
            break;
        } else if i != BSIZE as i32 {
            println!("{}: read failed {}", s, i);
            sys::exit(1);
        }
        let content = unsafe { *(buf() as *const i32) };
        if content != n {
            println!("{}: read content of block {} is {}", s, n, content);
            sys::exit(1);
        }
        n += 1;
    }
    sys::close(fd);
    if sys::unlink("big") < 0 {
        println!("{}: unlink big failed", s);
        sys::exit(1);
    }
}

// many creates, followed by unlink test
fn createtest(s: &str) {
    let _ = s;
    const N: i32 = 52;

    let mut name = [b'a', b'0', 0u8];
    let mut i = 0;
    while i < N {
        name[1] = b'0' + i as u8;
        let fd = unsafe { sys::open_raw(name.as_ptr(), O_CREATE | O_RDWR) };
        sys::close(fd);
        i += 1;
    }
    name[0] = b'a';
    name[2] = 0;
    i = 0;
    while i < N {
        name[1] = b'0' + i as u8;
        unsafe { sys::unlink_raw(name.as_ptr()) };
        i += 1;
    }
}

fn dirtest(s: &str) {
    if sys::mkdir("dir0") < 0 {
        println!("{}: mkdir failed", s);
        sys::exit(1);
    }

    if sys::chdir("dir0") < 0 {
        println!("{}: chdir dir0 failed", s);
        sys::exit(1);
    }

    if sys::chdir("..") < 0 {
        println!("{}: chdir .. failed", s);
        sys::exit(1);
    }

    if sys::unlink("dir0") < 0 {
        println!("{}: unlink dir0 failed", s);
        sys::exit(1);
    }
}

fn exectest(s: &str) {
    let mut buf = [0u8; 3];

    sys::unlink("echo-ok");
    let pid = sys::fork();
    if pid < 0 {
        println!("{}: fork failed", s);
        sys::exit(1);
    }
    if pid == 0 {
        let errfd = sys::dup(1);
        if errfd < 0 {
            println!("{}: dup failed", s);
            sys::exit(1);
        }
        sys::close(1);
        let fd = sys::open("echo-ok", O_CREATE | O_WRONLY);
        if fd < 0 {
            print_to(errfd, format_args!("{}: create failed\n", s));
            sys::exit(1);
        }
        if fd != 1 {
            print_to(errfd, format_args!("{}: wrong fd\n", s));
            sys::exit(1);
        }
        if sys::exec("echo", &["echo", "OK"]) < 0 {
            print_to(errfd, format_args!("{}: exec echo failed\n", s));
            sys::exit(1);
        }
        // won't get to here
    }
    let mut xstatus: i32 = 0;
    if sys::wait(Some(&mut xstatus)) != pid {
        println!("{}: wait failed!", s);
    }
    if xstatus != 0 {
        println!("{}: nonzero wait status {}", s, xstatus);
        sys::exit(1);
    }

    let fd = sys::open("echo-ok", O_RDONLY);
    if fd < 0 {
        println!("{}: open failed", s);
        sys::exit(1);
    }
    if sys::read(fd, &mut buf[..2]) != 2 {
        println!("{}: read failed", s);
        sys::exit(1);
    }
    sys::unlink("echo-ok");
    if buf[0] == b'O' && buf[1] == b'K' {
        sys::exit(0);
    } else {
        println!("{}: wrong output", s);
        sys::exit(1);
    }
}

// A zero-length pipe read must not wait for data or consume any.
fn pipezeroread(s: &str) {
    let mut fds = [0i32; 2];
    let mut c = b'z';

    if sys::pipe(&mut fds) < 0 {
        println!("{}: pipe failed", s);
        sys::exit(1);
    }
    // Keep the write end open so an empty pipe is not at EOF.
    if unsafe { sys::sys_read(fds[0], &mut c, 0) } != 0 || c != b'z' {
        println!("{}: zero-length read on empty pipe failed", s);
        sys::exit(1);
    }
    if sys::write(fds[1], b"x") != 1
        || unsafe { sys::sys_read(fds[0], &mut c, 0) } != 0
        || c != b'z'
        || unsafe { sys::sys_read(fds[0], &mut c, 1) } != 1
        || c != b'x'
    {
        println!("{}: zero-length read consumed data", s);
        sys::exit(1);
    }
    sys::close(fds[0]);
    sys::close(fds[1]);
}

fn pipezero(s: &str) {
    let reader = sys::fork();
    if reader < 0 {
        println!("{}: fork failed", s);
        sys::exit(1);
    }
    if reader == 0 {
        pipezeroread(s);
        sys::exit(0);
    }
    let timer = sys::fork();
    if timer < 0 {
        sys::kill(reader);
        sys::wait(None);
        println!("{}: fork failed", s);
        sys::exit(1);
    }
    if timer == 0 {
        sys::pause(50);
        sys::exit(0);
    }

    // Reap both children, even if the reader blocks indefinitely.
    let mut status: i32 = 0;
    let pid = sys::wait(Some(&mut status));
    if pid == timer {
        sys::kill(reader);
        sys::wait(None);
        println!("{}: zero-length read timed out", s);
        sys::exit(1);
    }
    sys::kill(timer);
    sys::wait(None);
    if pid != reader || status != 0 {
        sys::exit(1);
    }
}

// simple fork and pipe read/write

fn pipe1(s: &str) {
    const N: i32 = 5;
    const SZ: i32 = 1033;

    let mut fds = [0i32; 2];
    let mut seq: i32;
    let mut xstatus: i32 = 0;

    if sys::pipe(&mut fds) != 0 {
        println!("{}: pipe() failed", s);
        sys::exit(1);
    }
    let pid = sys::fork();
    seq = 0;
    if pid == 0 {
        sys::close(fds[0]);
        let mut n = 0;
        while n < N {
            let mut i = 0;
            while i < SZ {
                unsafe {
                    *buf().add(i as usize) = seq as u8;
                }
                seq += 1;
                i += 1;
            }
            if unsafe { sys::sys_write(fds[1], buf() as *const u8, SZ as usize) } != SZ {
                println!("{}: pipe1 oops 1", s);
                sys::exit(1);
            }
            n += 1;
        }
        sys::exit(0);
    } else if pid > 0 {
        sys::close(fds[1]);
        let mut total: i32 = 0;
        let mut cc: i32 = 1;
        loop {
            let n = unsafe { sys::sys_read(fds[0], buf(), cc as usize) };
            if n <= 0 {
                break;
            }
            let mut i = 0;
            while i < n {
                let byte = unsafe { *buf().add(i as usize) };
                if (byte as i32) != (seq & 0xff) {
                    println!("{}: pipe1 oops 2", s);
                    return;
                }
                seq += 1;
                i += 1;
            }
            total += n;
            cc *= 2;
            if cc > BUFSZ as i32 {
                cc = BUFSZ as i32;
            }
        }
        if total != N * SZ {
            println!("{}: pipe1 oops 3 total {}", s, total);
            sys::exit(1);
        }
        sys::close(fds[0]);
        sys::wait(Some(&mut xstatus));
        sys::exit(xstatus);
    } else {
        println!("{}: fork() failed", s);
        sys::exit(1);
    }
}

// test if child is killed (status = -1)
fn killstatus(s: &str) {
    let mut xst: i32 = 0;

    for _ in 0..100 {
        let pid1 = sys::fork();
        if pid1 < 0 {
            println!("{}: fork failed", s);
            sys::exit(1);
        }
        if pid1 == 0 {
            loop {
                sys::getpid();
            }
        }
        sys::pause(1);
        sys::kill(pid1);
        sys::wait(Some(&mut xst));
        if xst != -1 {
            println!("{}: status should be -1", s);
            sys::exit(1);
        }
    }
    sys::exit(0);
}

// test that kill on unused process 0 doesn't set the killed flag
fn killzero(s: &str) {
    let mut xst: i32 = 0;

    sys::kill(0);

    let pid = sys::fork();
    if pid < 0 {
        println!("{}: fork failed", s);
        sys::exit(1);
    }
    if pid == 0 {
        sys::exit(7);
    }
    if sys::wait(Some(&mut xst)) != pid {
        println!("{}: wait wrong pid", s);
        sys::exit(1);
    }
    if xst != 7 {
        println!("{}: child exited with status {}, expected 7", s, xst);
        sys::exit(1);
    }
    sys::exit(0);
}

// meant to be run w/ at most two CPUs
fn preempt(s: &str) {
    let mut pfds = [0i32; 2];

    let pid1 = sys::fork();
    if pid1 < 0 {
        print!("{}: fork failed", s);
        sys::exit(1);
    }
    if pid1 == 0 {
        loop {
            core::hint::spin_loop();
        }
    }

    let pid2 = sys::fork();
    if pid2 < 0 {
        println!("{}: fork failed", s);
        sys::exit(1);
    }
    if pid2 == 0 {
        loop {
            core::hint::spin_loop();
        }
    }

    sys::pipe(&mut pfds);
    let pid3 = sys::fork();
    if pid3 < 0 {
        println!("{}: fork failed", s);
        sys::exit(1);
    }
    if pid3 == 0 {
        sys::close(pfds[0]);
        if sys::write(pfds[1], b"x") != 1 {
            print!("{}: preempt write error", s);
        }
        sys::close(pfds[1]);
        loop {
            core::hint::spin_loop();
        }
    }

    sys::close(pfds[1]);
    if unsafe { sys::sys_read(pfds[0], buf(), BUFSZ) } != 1 {
        print!("{}: preempt read error", s);
        return;
    }
    sys::close(pfds[0]);
    print!("kill... ");
    sys::kill(pid1);
    sys::kill(pid2);
    sys::kill(pid3);
    print!("wait... ");
    sys::wait(None);
    sys::wait(None);
    sys::wait(None);
}

// try to find any races between exit and wait
fn exitwait(s: &str) {
    for i in 0..100 {
        let pid = sys::fork();
        if pid < 0 {
            println!("{}: fork failed", s);
            sys::exit(1);
        }
        if pid != 0 {
            let mut xstate: i32 = 0;
            if sys::wait(Some(&mut xstate)) != pid {
                println!("{}: wait wrong pid", s);
                sys::exit(1);
            }
            if i != xstate {
                println!("{}: wait wrong exit status", s);
                sys::exit(1);
            }
        } else {
            sys::exit(i);
        }
    }
}

// try to find races in the reparenting
// code that handles a parent exiting
// when it still has live children.
fn reparent(s: &str) {
    let master_pid = sys::getpid();
    for _ in 0..200 {
        let pid = sys::fork();
        if pid < 0 {
            println!("{}: fork failed", s);
            sys::exit(1);
        }
        if pid != 0 {
            if sys::wait(None) != pid {
                println!("{}: wait wrong pid", s);
                sys::exit(1);
            }
        } else {
            let pid2 = sys::fork();
            if pid2 < 0 {
                sys::kill(master_pid);
                sys::exit(1);
            }
            sys::exit(0);
        }
    }
    sys::exit(0);
}

// what if two children exit() at the same time?
fn twochildren(s: &str) {
    for _ in 0..1000 {
        let pid1 = sys::fork();
        if pid1 < 0 {
            println!("{}: fork failed", s);
            sys::exit(1);
        }
        if pid1 == 0 {
            sys::exit(0);
        } else {
            let pid2 = sys::fork();
            if pid2 < 0 {
                println!("{}: fork failed", s);
                sys::exit(1);
            }
            if pid2 == 0 {
                sys::exit(0);
            } else {
                sys::wait(None);
                sys::wait(None);
            }
        }
    }
}

// concurrent forks to try to expose locking bugs.
fn forkfork(s: &str) {
    const N: i32 = 2;

    for _ in 0..N {
        let pid = sys::fork();
        if pid < 0 {
            print!("{}: fork failed", s);
            sys::exit(1);
        }
        if pid == 0 {
            for _ in 0..200 {
                let pid1 = sys::fork();
                if pid1 < 0 {
                    sys::exit(1);
                }
                if pid1 == 0 {
                    sys::exit(0);
                }
                sys::wait(None);
            }
            sys::exit(0);
        }
    }

    let mut xstatus: i32 = 0;
    for _ in 0..N {
        sys::wait(Some(&mut xstatus));
        if xstatus != 0 {
            print!("{}: fork in child failed", s);
            sys::exit(1);
        }
    }
}

fn forkforkfork(s: &str) {
    sys::unlink("stopforking");

    let pid = sys::fork();
    if pid < 0 {
        print!("{}: fork failed", s);
        sys::exit(1);
    }
    if pid == 0 {
        loop {
            let fd = sys::open("stopforking", 0);
            if fd >= 0 {
                sys::exit(0);
            }
            if sys::fork() < 0 {
                sys::close(sys::open("stopforking", O_CREATE | O_RDWR));
            }
        }
    }

    sys::pause(20); // two seconds
    sys::close(sys::open("stopforking", O_CREATE | O_RDWR));
    sys::wait(None);
    sys::pause(10); // one second
}

// regression test. does reparent() violate the parent-then-child
// locking order when giving away a child to init, so that exit()
// deadlocks against init's wait()? also used to trigger a "panic:
// release" due to exit() releasing a different p->parent->lock than
// it acquired.
fn reparent2(s: &str) {
    let _ = s;
    for _ in 0..800 {
        let pid1 = sys::fork();
        if pid1 < 0 {
            println!("fork failed");
            sys::exit(1);
        }
        if pid1 == 0 {
            sys::fork();
            sys::fork();
            sys::exit(0);
        }
        sys::wait(None);
    }

    sys::exit(0);
}

// allocate all mem, free it, and allocate again
fn mem(s: &str) {
    let pid = sys::fork();
    if pid == 0 {
        // Store the linked list of blocks inside the allocated blocks themselves.
        let mut m1: Option<NonNull<u8>> = None;
        while let Some(m2) = unsafe { malloc_raw(10001) } {
            unsafe {
                *(m2.as_ptr() as *mut Option<NonNull<u8>>) = m1;
            }
            m1 = Some(m2);
        }
        while let Some(m) = m1 {
            let m2 = unsafe { *(m.as_ptr() as *const Option<NonNull<u8>>) };
            unsafe { free_raw(m) };
            m1 = m2;
        }
        let Some(m1) = (unsafe { malloc_raw(1024 * 20) }) else {
            println!("{}: couldn't allocate mem?!!", s);
            sys::exit(1);
        };
        unsafe { free_raw(m1) };
        sys::exit(0);
    } else {
        let mut xstatus: i32 = 0;
        sys::wait(Some(&mut xstatus));
        if xstatus == -1 {
            // probably page fault, so might be lazy lab,
            // so OK.
            sys::exit(0);
        }
        sys::exit(xstatus);
    }
}
// More file system tests

// two processes write to the same file descriptor
// is the offset shared? does inode locking work?
fn sharedfd(s: &str) {
    const N: usize = 1000;
    const SZ: usize = 10;
    let mut b = [0u8; SZ];

    sys::unlink("sharedfd");
    let mut fd = sys::open("sharedfd", O_CREATE | O_RDWR);
    if fd < 0 {
        print!("{}: cannot open sharedfd for writing", s);
        sys::exit(1);
    }
    let pid = sys::fork();
    memset(b.as_mut_ptr(), if pid == 0 { b'c' } else { b'p' }, b.len());
    for _ in 0..N {
        if unsafe { sys::sys_write(fd, b.as_ptr(), b.len()) } != SZ as i32 {
            println!("{}: write sharedfd failed", s);
            sys::exit(1);
        }
    }
    if pid == 0 {
        sys::exit(0);
    } else {
        let mut xstatus: i32 = 0;
        sys::wait(Some(&mut xstatus));
        if xstatus != 0 {
            sys::exit(xstatus);
        }
    }

    sys::close(fd);
    fd = sys::open("sharedfd", 0);
    if fd < 0 {
        println!("{}: cannot open sharedfd for reading", s);
        sys::exit(1);
    }
    let mut nc: i32 = 0;
    let mut np: i32 = 0;
    loop {
        let n = unsafe { sys::sys_read(fd, b.as_mut_ptr(), b.len()) };
        if n <= 0 {
            break;
        }
        for &byte in &b {
            if byte == b'c' {
                nc += 1;
            }
            if byte == b'p' {
                np += 1;
            }
        }
    }
    sys::close(fd);
    sys::unlink("sharedfd");
    if nc == (N * SZ) as i32 && np == (N * SZ) as i32 {
        sys::exit(0);
    } else {
        println!("{}: nc/np test fails", s);
        sys::exit(1);
    }
}

// four processes write different files at the same
// time, to test block allocation.
fn fourfiles(s: &str) {
    const N: usize = 12;
    const NCHILD: usize = 4;
    const SZ: usize = 500;
    let names = ["f0", "f1", "f2", "f3"];

    for (pi, &fname) in names.iter().enumerate() {
        sys::unlink(fname);

        let pid = sys::fork();
        if pid < 0 {
            println!("{}: fork failed", s);
            sys::exit(1);
        }

        if pid == 0 {
            let fd = sys::open(fname, O_CREATE | O_RDWR);
            if fd < 0 {
                println!("{}: create failed", s);
                sys::exit(1);
            }

            memset(buf(), b'0' + (pi as u8), SZ);
            for _ in 0..N {
                let n = unsafe { sys::sys_write(fd, buf(), SZ) };
                if n != SZ as i32 {
                    println!("write failed {}", n);
                    sys::exit(1);
                }
            }
            sys::exit(0);
        }
    }

    let mut xstatus: i32 = 0;
    for _ in 0..NCHILD {
        sys::wait(Some(&mut xstatus));
        if xstatus != 0 {
            sys::exit(xstatus);
        }
    }

    for (i, &fname) in names.iter().enumerate() {
        let fd = sys::open(fname, 0);
        let mut total: i32 = 0;
        loop {
            let n = unsafe { sys::sys_read(fd, buf(), BUFSZ) };
            if n <= 0 {
                break;
            }
            for j in 0..n as usize {
                if unsafe { *buf().add(j) } != b'0' + (i as u8) {
                    println!("{}: wrong char", s);
                    sys::exit(1);
                }
            }
            total += n;
        }
        sys::close(fd);
        if total != (N * SZ) as i32 {
            println!("wrong length {}", total);
            sys::exit(1);
        }
        sys::unlink(fname);
    }
}

// four processes create and delete different files in same directory
fn createdelete(s: &str) {
    const N: usize = 20;
    const NCHILD: usize = 4;
    let mut name = [0u8; 32];

    for pi in 0..NCHILD {
        let pid = sys::fork();
        if pid < 0 {
            println!("{}: fork failed", s);
            sys::exit(1);
        }

        if pid == 0 {
            name[0] = b'p' + (pi as u8);
            name[2] = 0;
            for i in 0..N {
                name[1] = b'0' + (i as u8);
                let fd = unsafe { sys::open_raw(name.as_ptr(), O_CREATE | O_RDWR) };
                if fd < 0 {
                    println!("{}: create failed", s);
                    sys::exit(1);
                }
                sys::close(fd);
                if i > 0 && (i % 2) == 0 {
                    name[1] = b'0' + ((i / 2) as u8);
                    if unsafe { sys::unlink_raw(name.as_ptr()) } < 0 {
                        println!("{}: unlink failed", s);
                        sys::exit(1);
                    }
                }
            }
            sys::exit(0);
        }
    }

    let mut xstatus: i32 = 0;
    for _ in 0..NCHILD {
        sys::wait(Some(&mut xstatus));
        if xstatus != 0 {
            sys::exit(1);
        }
    }

    name[0] = 0;
    name[1] = 0;
    name[2] = 0;
    for i in 0..N {
        for pi in 0..NCHILD {
            name[0] = b'p' + (pi as u8);
            name[1] = b'0' + (i as u8);
            let fd = unsafe { sys::open_raw(name.as_ptr(), 0) };
            if (i == 0 || i >= N / 2) && fd < 0 {
                println!("{}: oops createdelete {} didn't exist", s, unsafe {
                    sys::cstr_to_string(name.as_ptr())
                });
                sys::exit(1);
            } else if (1..N / 2).contains(&i) && fd >= 0 {
                println!("{}: oops createdelete {} did exist", s, unsafe {
                    sys::cstr_to_string(name.as_ptr())
                });
                sys::exit(1);
            }
            if fd >= 0 {
                sys::close(fd);
            }
        }
    }

    for i in 0..N {
        for pi in 0..NCHILD {
            name[0] = b'p' + (pi as u8);
            name[1] = b'0' + (i as u8);
            unsafe { sys::unlink_raw(name.as_ptr()) };
        }
    }
}

// can I unlink a file and still read it?
fn unlinkread(s: &str) {
    const SZ: usize = 5;

    let mut fd = sys::open("unlinkread", O_CREATE | O_RDWR);
    if fd < 0 {
        println!("{}: create unlinkread failed", s);
        sys::exit(1);
    }
    unsafe { sys::sys_write(fd, b"hello".as_ptr(), SZ) };
    sys::close(fd);

    fd = sys::open("unlinkread", O_RDWR);
    if fd < 0 {
        println!("{}: open unlinkread failed", s);
        sys::exit(1);
    }
    if sys::unlink("unlinkread") != 0 {
        println!("{}: unlink unlinkread failed", s);
        sys::exit(1);
    }

    let fd1 = sys::open("unlinkread", O_CREATE | O_RDWR);
    unsafe { sys::sys_write(fd1, b"yyy".as_ptr(), 3) };
    sys::close(fd1);

    if unsafe { sys::sys_read(fd, buf(), BUFSZ) } != SZ as i32 {
        print!("{}: unlinkread read failed", s);
        sys::exit(1);
    }
    if unsafe { *buf() } != b'h' {
        println!("{}: unlinkread wrong data", s);
        sys::exit(1);
    }
    if unsafe { sys::sys_write(fd, buf(), 10) } != 10 {
        println!("{}: unlinkread write failed", s);
        sys::exit(1);
    }
    sys::close(fd);
    sys::unlink("unlinkread");
}

fn linktest(s: &str) {
    const SZ: usize = 5;

    sys::unlink("lf1");
    sys::unlink("lf2");

    let mut fd = sys::open("lf1", O_CREATE | O_RDWR);
    if fd < 0 {
        println!("{}: create lf1 failed", s);
        sys::exit(1);
    }
    if unsafe { sys::sys_write(fd, b"hello".as_ptr(), SZ) } != SZ as i32 {
        println!("{}: write lf1 failed", s);
        sys::exit(1);
    }
    sys::close(fd);

    if sys::link("lf1", "lf2") < 0 {
        println!("{}: link lf1 lf2 failed", s);
        sys::exit(1);
    }
    sys::unlink("lf1");

    if sys::open("lf1", 0) >= 0 {
        println!("{}: unlinked lf1 but it is still there!", s);
        sys::exit(1);
    }

    fd = sys::open("lf2", 0);
    if fd < 0 {
        println!("{}: open lf2 failed", s);
        sys::exit(1);
    }
    if unsafe { sys::sys_read(fd, buf(), BUFSZ) } != SZ as i32 {
        println!("{}: read lf2 failed", s);
        sys::exit(1);
    }
    sys::close(fd);

    if sys::link("lf2", "lf2") >= 0 {
        println!("{}: link lf2 lf2 succeeded! oops", s);
        sys::exit(1);
    }

    sys::unlink("lf2");
    if sys::link("lf2", "lf1") >= 0 {
        println!("{}: link non-existent succeeded! oops", s);
        sys::exit(1);
    }

    if sys::link(".", "lf1") >= 0 {
        println!("{}: link . lf1 succeeded! oops", s);
        sys::exit(1);
    }
}

// test concurrent create/link/unlink of the same file
fn concreate(s: &str) {
    const N: usize = 40;
    #[repr(C)]
    struct De {
        inum: u16,
        name: [u8; 14], // DIRSIZ
    }

    let mut file = [0u8; 3];
    let mut fa = [0u8; N];
    let mut de = De {
        inum: 0,
        name: [0u8; 14],
    };

    file[0] = b'C';
    file[2] = 0;
    for i in 0..N {
        file[1] = b'0' + (i as u8);
        unsafe { sys::unlink_raw(file.as_ptr()) };
        let pid = sys::fork();
        if (pid != 0 && (i % 3) == 1) || (pid == 0 && (i % 5) == 1) {
            unsafe { sys::link_raw(cstr("C0").as_ptr(), file.as_ptr()) };
        } else {
            let fd = unsafe { sys::open_raw(file.as_ptr(), O_CREATE | O_RDWR) };
            if fd < 0 {
                println!("concreate create {} failed", unsafe {
                    sys::cstr_to_string(file.as_ptr())
                });
                sys::exit(1);
            }
            sys::close(fd);
        }
        if pid == 0 {
            sys::exit(0);
        } else {
            let mut xstatus: i32 = 0;
            sys::wait(Some(&mut xstatus));
            if xstatus != 0 {
                sys::exit(1);
            }
        }
    }

    memset(fa.as_mut_ptr(), 0, fa.len());
    let fd = sys::open(".", 0);
    let mut n: i32 = 0;
    loop {
        let r = unsafe {
            sys::sys_read(
                fd,
                &mut de as *mut De as *mut u8,
                core::mem::size_of::<De>(),
            )
        };
        if r <= 0 {
            break;
        }
        if de.inum == 0 {
            continue;
        }
        if de.name[0] == b'C' && de.name[2] == 0 {
            let i = de.name[1] as i32 - b'0' as i32;
            if i < 0 || i >= fa.len() as i32 {
                println!("{}: concreate weird file {}", s, unsafe {
                    sys::cstr_to_string(de.name.as_ptr())
                });
                sys::exit(1);
            }
            if fa[i as usize] != 0 {
                println!("{}: concreate duplicate file {}", s, unsafe {
                    sys::cstr_to_string(de.name.as_ptr())
                });
                sys::exit(1);
            }
            fa[i as usize] = 1;
            n += 1;
        }
    }
    sys::close(fd);

    if n != N as i32 {
        println!("{}: concreate not enough files in directory listing", s);
        sys::exit(1);
    }

    for i in 0..N {
        file[1] = b'0' + (i as u8);
        let pid = sys::fork();
        if pid < 0 {
            println!("{}: fork failed", s);
            sys::exit(1);
        }
        if ((i % 3) == 0 && pid == 0) || ((i % 3) == 1 && pid != 0) {
            sys::close(unsafe { sys::open_raw(file.as_ptr(), 0) });
            sys::close(unsafe { sys::open_raw(file.as_ptr(), 0) });
            sys::close(unsafe { sys::open_raw(file.as_ptr(), 0) });
            sys::close(unsafe { sys::open_raw(file.as_ptr(), 0) });
            sys::close(unsafe { sys::open_raw(file.as_ptr(), 0) });
            sys::close(unsafe { sys::open_raw(file.as_ptr(), 0) });
        } else {
            unsafe { sys::unlink_raw(file.as_ptr()) };
            unsafe { sys::unlink_raw(file.as_ptr()) };
            unsafe { sys::unlink_raw(file.as_ptr()) };
            unsafe { sys::unlink_raw(file.as_ptr()) };
            unsafe { sys::unlink_raw(file.as_ptr()) };
            unsafe { sys::unlink_raw(file.as_ptr()) };
        }
        if pid == 0 {
            sys::exit(0);
        } else {
            sys::wait(None);
        }
    }
}

// another concurrent link/unlink/create test,
// to look for deadlocks.
fn linkunlink(s: &str) {
    sys::unlink("x");
    let pid = sys::fork();
    if pid < 0 {
        println!("{}: fork failed", s);
        sys::exit(1);
    }

    let mut x: u32 = if pid != 0 { 1 } else { 97 };
    for _ in 0..100 {
        x = x.wrapping_mul(1103515245).wrapping_add(12345);
        if x.is_multiple_of(3) {
            sys::close(sys::open("x", O_RDWR | O_CREATE));
        } else if (x % 3) == 1 {
            sys::link("cat", "x");
        } else {
            sys::unlink("x");
        }
    }

    if pid != 0 {
        sys::wait(None);
    } else {
        sys::exit(0);
    }
}

fn subdir(s: &str) {
    sys::unlink("ff");
    if sys::mkdir("dd") != 0 {
        println!("{}: mkdir dd failed", s);
        sys::exit(1);
    }

    let mut fd = sys::open("dd/ff", O_CREATE | O_RDWR);
    if fd < 0 {
        println!("{}: create dd/ff failed", s);
        sys::exit(1);
    }
    unsafe { sys::sys_write(fd, b"ff".as_ptr(), 2) };
    sys::close(fd);

    if sys::unlink("dd") >= 0 {
        println!("{}: unlink dd (non-empty dir) succeeded!", s);
        sys::exit(1);
    }

    if sys::mkdir("/dd/dd") != 0 {
        println!("{}: subdir mkdir dd/dd failed", s);
        sys::exit(1);
    }

    fd = sys::open("dd/dd/ff", O_CREATE | O_RDWR);
    if fd < 0 {
        println!("{}: create dd/dd/ff failed", s);
        sys::exit(1);
    }
    unsafe { sys::sys_write(fd, b"FF".as_ptr(), 2) };
    sys::close(fd);

    fd = sys::open("dd/dd/../ff", 0);
    if fd < 0 {
        println!("{}: open dd/dd/../ff failed", s);
        sys::exit(1);
    }
    let cc = unsafe { sys::sys_read(fd, buf(), BUFSZ) };
    if cc != 2 || unsafe { *buf() } != b'f' {
        println!("{}: dd/dd/../ff wrong content", s);
        sys::exit(1);
    }
    sys::close(fd);

    if sys::link("dd/dd/ff", "dd/dd/ffff") != 0 {
        println!("{}: link dd/dd/ff dd/dd/ffff failed", s);
        sys::exit(1);
    }

    if sys::unlink("dd/dd/ff") != 0 {
        println!("{}: unlink dd/dd/ff failed", s);
        sys::exit(1);
    }
    if sys::open("dd/dd/ff", O_RDONLY) >= 0 {
        println!("{}: open (unlinked) dd/dd/ff succeeded", s);
        sys::exit(1);
    }

    if sys::chdir("dd") != 0 {
        println!("{}: chdir dd failed", s);
        sys::exit(1);
    }
    if sys::chdir("dd/../../dd") != 0 {
        println!("{}: chdir dd/../../dd failed", s);
        sys::exit(1);
    }
    if sys::chdir("dd/../../../dd") != 0 {
        println!("{}: chdir dd/../../../dd failed", s);
        sys::exit(1);
    }
    if sys::chdir("./..") != 0 {
        println!("{}: chdir ./.. failed", s);
        sys::exit(1);
    }

    fd = sys::open("dd/dd/ffff", 0);
    if fd < 0 {
        println!("{}: open dd/dd/ffff failed", s);
        sys::exit(1);
    }
    if unsafe { sys::sys_read(fd, buf(), BUFSZ) } != 2 {
        println!("{}: read dd/dd/ffff wrong len", s);
        sys::exit(1);
    }
    sys::close(fd);

    if sys::open("dd/dd/ff", O_RDONLY) >= 0 {
        println!("{}: open (unlinked) dd/dd/ff succeeded!", s);
        sys::exit(1);
    }

    if sys::open("dd/ff/ff", O_CREATE | O_RDWR) >= 0 {
        println!("{}: create dd/ff/ff succeeded!", s);
        sys::exit(1);
    }
    if sys::open("dd/xx/ff", O_CREATE | O_RDWR) >= 0 {
        println!("{}: create dd/xx/ff succeeded!", s);
        sys::exit(1);
    }
    if sys::open("dd", O_CREATE) >= 0 {
        println!("{}: create dd succeeded!", s);
        sys::exit(1);
    }
    if sys::open("dd", O_RDWR) >= 0 {
        println!("{}: open dd rdwr succeeded!", s);
        sys::exit(1);
    }
    if sys::open("dd", O_WRONLY) >= 0 {
        println!("{}: open dd wronly succeeded!", s);
        sys::exit(1);
    }
    if sys::link("dd/ff/ff", "dd/dd/xx") == 0 {
        println!("{}: link dd/ff/ff dd/dd/xx succeeded!", s);
        sys::exit(1);
    }
    if sys::link("dd/xx/ff", "dd/dd/xx") == 0 {
        println!("{}: link dd/xx/ff dd/dd/xx succeeded!", s);
        sys::exit(1);
    }
    if sys::link("dd/ff", "dd/dd/ffff") == 0 {
        println!("{}: link dd/ff dd/dd/ffff succeeded!", s);
        sys::exit(1);
    }
    if sys::mkdir("dd/ff/ff") == 0 {
        println!("{}: mkdir dd/ff/ff succeeded!", s);
        sys::exit(1);
    }
    if sys::mkdir("dd/xx/ff") == 0 {
        println!("{}: mkdir dd/xx/ff succeeded!", s);
        sys::exit(1);
    }
    if sys::mkdir("dd/dd/ffff") == 0 {
        println!("{}: mkdir dd/dd/ffff succeeded!", s);
        sys::exit(1);
    }
    if sys::unlink("dd/xx/ff") == 0 {
        println!("{}: unlink dd/xx/ff succeeded!", s);
        sys::exit(1);
    }
    if sys::unlink("dd/ff/ff") == 0 {
        println!("{}: unlink dd/ff/ff succeeded!", s);
        sys::exit(1);
    }
    if sys::chdir("dd/ff") == 0 {
        println!("{}: chdir dd/ff succeeded!", s);
        sys::exit(1);
    }
    if sys::chdir("dd/xx") == 0 {
        println!("{}: chdir dd/xx succeeded!", s);
        sys::exit(1);
    }

    if sys::unlink("dd/dd/ffff") != 0 {
        println!("{}: unlink dd/dd/ff failed", s);
        sys::exit(1);
    }
    if sys::unlink("dd/ff") != 0 {
        println!("{}: unlink dd/ff failed", s);
        sys::exit(1);
    }
    if sys::unlink("dd") == 0 {
        println!("{}: unlink non-empty dd succeeded!", s);
        sys::exit(1);
    }
    if sys::unlink("dd/dd") < 0 {
        println!("{}: unlink dd/dd failed", s);
        sys::exit(1);
    }
    if sys::unlink("dd") < 0 {
        println!("{}: unlink dd failed", s);
        sys::exit(1);
    }
}

// test writes that are larger than the log.
fn bigwrite(s: &str) {
    sys::unlink("bigwrite");
    let mut sz: i32 = 499;
    while sz < BUFSZ as i32 {
        let fd = sys::open("bigwrite", O_CREATE | O_RDWR);
        if fd < 0 {
            println!("{}: cannot create bigwrite", s);
            sys::exit(1);
        }
        for _ in 0..2 {
            let cc = unsafe { sys::sys_write(fd, buf(), sz as usize) };
            if cc != sz {
                println!("{}: write({}) ret {}", s, sz, cc);
                sys::exit(1);
            }
        }
        sys::close(fd);
        sys::unlink("bigwrite");
        sz += 471;
    }
}

fn bigfile(s: &str) {
    const N: usize = 20;
    const SZ: usize = 600;

    sys::unlink("bigfile.dat");
    let mut fd = sys::open("bigfile.dat", O_CREATE | O_RDWR);
    if fd < 0 {
        print!("{}: cannot create bigfile", s);
        sys::exit(1);
    }
    for i in 0..N {
        memset(buf(), i as u8, SZ);
        if unsafe { sys::sys_write(fd, buf(), SZ) } != SZ as i32 {
            println!("{}: write bigfile failed", s);
            sys::exit(1);
        }
    }
    sys::close(fd);

    fd = sys::open("bigfile.dat", 0);
    if fd < 0 {
        println!("{}: cannot open bigfile", s);
        sys::exit(1);
    }
    let mut total: i32 = 0;
    let mut i: i32 = 0;
    loop {
        let cc = unsafe { sys::sys_read(fd, buf(), SZ / 2) };
        if cc < 0 {
            println!("{}: read bigfile failed", s);
            sys::exit(1);
        }
        if cc == 0 {
            break;
        }
        if cc != (SZ / 2) as i32 {
            println!("{}: short read bigfile", s);
            sys::exit(1);
        }
        if unsafe { *buf() } != (i / 2) as u8 || unsafe { *buf().add(SZ / 2 - 1) } != (i / 2) as u8
        {
            println!("{}: read bigfile wrong data", s);
            sys::exit(1);
        }
        total += cc;
        i += 1;
    }
    sys::close(fd);
    if total != (N * SZ) as i32 {
        println!("{}: read bigfile wrong total", s);
        sys::exit(1);
    }
    sys::unlink("bigfile.dat");
}

fn fourteen(s: &str) {
    // DIRSIZ is 14.

    if sys::mkdir("12345678901234") != 0 {
        println!("{}: mkdir 12345678901234 failed", s);
        sys::exit(1);
    }
    if sys::mkdir("12345678901234/123456789012345") != 0 {
        println!("{}: mkdir 12345678901234/123456789012345 failed", s);
        sys::exit(1);
    }
    let mut fd = sys::open("123456789012345/123456789012345/123456789012345", O_CREATE);
    if fd < 0 {
        println!(
            "{}: create 123456789012345/123456789012345/123456789012345 failed",
            s
        );
        sys::exit(1);
    }
    sys::close(fd);
    fd = sys::open("12345678901234/12345678901234/12345678901234", 0);
    if fd < 0 {
        println!(
            "{}: open 12345678901234/12345678901234/12345678901234 failed",
            s
        );
        sys::exit(1);
    }
    sys::close(fd);

    if sys::mkdir("12345678901234/12345678901234") == 0 {
        println!("{}: mkdir 12345678901234/12345678901234 succeeded!", s);
        sys::exit(1);
    }
    if sys::mkdir("123456789012345/12345678901234") == 0 {
        println!("{}: mkdir 12345678901234/123456789012345 succeeded!", s);
        sys::exit(1);
    }

    // clean up
    sys::unlink("123456789012345/12345678901234");
    sys::unlink("12345678901234/12345678901234");
    sys::unlink("12345678901234/12345678901234/12345678901234");
    sys::unlink("123456789012345/123456789012345/123456789012345");
    sys::unlink("12345678901234/123456789012345");
    sys::unlink("12345678901234");
}

fn rmdot(s: &str) {
    if sys::mkdir("dots") != 0 {
        println!("{}: mkdir dots failed", s);
        sys::exit(1);
    }
    if sys::chdir("dots") != 0 {
        println!("{}: chdir dots failed", s);
        sys::exit(1);
    }
    if sys::unlink(".") == 0 {
        println!("{}: rm . worked!", s);
        sys::exit(1);
    }
    if sys::unlink("..") == 0 {
        println!("{}: rm .. worked!", s);
        sys::exit(1);
    }
    if sys::chdir("/") != 0 {
        println!("{}: chdir / failed", s);
        sys::exit(1);
    }
    if sys::unlink("dots/.") == 0 {
        println!("{}: unlink dots/. worked!", s);
        sys::exit(1);
    }
    if sys::unlink("dots/..") == 0 {
        println!("{}: unlink dots/.. worked!", s);
        sys::exit(1);
    }
    if sys::unlink("dots") != 0 {
        println!("{}: unlink dots failed!", s);
        sys::exit(1);
    }
}

fn dirfile(s: &str) {
    let mut fd = sys::open("dirfile", O_CREATE);
    if fd < 0 {
        println!("{}: create dirfile failed", s);
        sys::exit(1);
    }
    sys::close(fd);
    if sys::chdir("dirfile") == 0 {
        println!("{}: chdir dirfile succeeded!", s);
        sys::exit(1);
    }
    fd = sys::open("dirfile/xx", 0);
    if fd >= 0 {
        println!("{}: create dirfile/xx succeeded!", s);
        sys::exit(1);
    }
    fd = sys::open("dirfile/xx", O_CREATE);
    if fd >= 0 {
        println!("{}: create dirfile/xx succeeded!", s);
        sys::exit(1);
    }
    if sys::mkdir("dirfile/xx") == 0 {
        println!("{}: mkdir dirfile/xx succeeded!", s);
        sys::exit(1);
    }
    if sys::unlink("dirfile/xx") == 0 {
        println!("{}: unlink dirfile/xx succeeded!", s);
        sys::exit(1);
    }
    if sys::link("README", "dirfile/xx") == 0 {
        println!("{}: link to dirfile/xx succeeded!", s);
        sys::exit(1);
    }
    if sys::unlink("dirfile") != 0 {
        println!("{}: unlink dirfile failed!", s);
        sys::exit(1);
    }

    fd = sys::open(".", O_RDWR);
    if fd >= 0 {
        println!("{}: open . for writing succeeded!", s);
        sys::exit(1);
    }
    fd = sys::open(".", 0);
    if unsafe { sys::sys_write(fd, b"x".as_ptr(), 1) } > 0 {
        println!("{}: write . succeeded!", s);
        sys::exit(1);
    }
    sys::close(fd);
}

// test that iput() is called at the end of _namei().
// also tests empty file names.
fn iref(s: &str) {
    const NINODE: i32 = 50;

    for _ in 0..NINODE + 1 {
        if sys::mkdir("irefd") != 0 {
            println!("{}: mkdir irefd failed", s);
            sys::exit(1);
        }
        if sys::chdir("irefd") != 0 {
            println!("{}: chdir irefd failed", s);
            sys::exit(1);
        }

        sys::mkdir("");
        sys::link("README", "");
        let mut fd = sys::open("", O_CREATE);
        if fd >= 0 {
            sys::close(fd);
        }
        fd = sys::open("xx", O_CREATE);
        if fd >= 0 {
            sys::close(fd);
        }
        sys::unlink("xx");
    }

    // clean up
    for _ in 0..NINODE + 1 {
        sys::chdir("..");
        sys::unlink("irefd");
    }

    sys::chdir("/");
}

// test that fork fails gracefully
// the forktest binary also does this, but it runs out of proc entries first.
// inside the bigger usertests binary, we run out of memory first.
fn forktest(s: &str) {
    const N: i32 = 1000;

    let mut n: i32 = 0;
    while n < N {
        let pid = sys::fork();
        if pid < 0 {
            break;
        }
        if pid == 0 {
            sys::exit(0);
        }
        n += 1;
    }

    if n == 0 {
        println!("{}: no fork at all!", s);
        sys::exit(1);
    }

    if n == N {
        println!("{}: fork claimed to work 1000 times!", s);
        sys::exit(1);
    }

    while n > 0 {
        if sys::wait(None) < 0 {
            println!("{}: wait stopped early", s);
            sys::exit(1);
        }
        n -= 1;
    }

    if sys::wait(None) >= 0 {
        println!("{}: wait got too many", s);
        sys::exit(1);
    }
}
// Ported from user/usertests.c (lines 2094-3025).

fn sbrkbasic(s: &str) {
    const TOOMUCH: usize = 1024 * 1024 * 1024;
    let mut xstatus: i32 = 0;

    // does sbrk() return the expected failure value?
    let pid = sys::fork();
    if pid < 0 {
        println!("fork failed in sbrkbasic");
        sys::exit(1);
    }
    if pid == 0 {
        let a = sys::sbrk(TOOMUCH as i32);
        if sbrk_error(a) {
            // it's OK if this fails.
            sys::exit(0);
        }

        let mut b = a;
        while (b as usize) < a as usize + TOOMUCH {
            unsafe {
                *b = 99;
            }
            b = unsafe { b.add(PGSIZE) };
        }

        // we should not get here! either sbrk(TOOMUCH)
        // should have failed, or (with lazy allocation)
        // a pagefault should have killed this process.
        sys::exit(1);
    }

    sys::wait(Some(&mut xstatus));
    if xstatus == 1 {
        println!("{}: too much memory allocated!", s);
        sys::exit(1);
    }

    // can one sbrk() less than a page?
    let mut a = sys::sbrk(0);
    for i in 0..5000 {
        let b = sys::sbrk(1);
        if b != a {
            println!(
                "{}: sbrk test failed {} 0x{:x} 0x{:x}",
                s, i, a as usize, b as usize
            );
            sys::exit(1);
        }
        unsafe {
            *b = 1;
        }
        a = unsafe { b.add(1) };
    }
    let pid = sys::fork();
    if pid < 0 {
        println!("{}: sbrk test fork failed", s);
        sys::exit(1);
    }
    let _c = sys::sbrk(1);
    let c = sys::sbrk(1);
    if c != unsafe { a.add(1) } {
        println!("{}: sbrk test failed post-fork", s);
        sys::exit(1);
    }
    if pid == 0 {
        sys::exit(0);
    }
    sys::wait(Some(&mut xstatus));
    sys::exit(xstatus);
}

fn sbrkmuch(s: &str) {
    const BIG: usize = 100 * 1024 * 1024;

    let oldbrk = sys::sbrk(0);

    // can one grow address space to something big?
    let a = sys::sbrk(0);
    let amt = BIG.wrapping_sub(a as usize);
    let p = sys::sbrk(amt as i32);
    if p != a {
        println!(
            "{}: sbrk test failed to grow big address space; enough phys mem?",
            s
        );
        sys::exit(1);
    }

    let lastaddr = (BIG - 1) as *mut u8;
    unsafe {
        *lastaddr = 99;
    }

    // can one de-allocate?
    let mut a = sys::sbrk(0);
    let mut c = sys::sbrk(-(PGSIZE as i32));
    if sbrk_error(c) {
        println!("{}: sbrk could not deallocate", s);
        sys::exit(1);
    }
    c = sys::sbrk(0);
    if c as usize != a as usize - PGSIZE {
        println!(
            "{}: sbrk deallocation produced wrong address, a 0x{:x} c 0x{:x}",
            s, a as usize, c as usize
        );
        sys::exit(1);
    }

    // can one re-allocate that page?
    a = sys::sbrk(0);
    c = sys::sbrk(PGSIZE as i32);
    if c != a || sys::sbrk(0) != unsafe { a.add(PGSIZE) } {
        println!(
            "{}: sbrk re-allocation failed, a 0x{:x} c 0x{:x}",
            s, a as usize, c as usize
        );
        sys::exit(1);
    }
    if unsafe { *lastaddr } == 99 {
        // should be zero
        println!("{}: sbrk de-allocation didn't really deallocate", s);
        sys::exit(1);
    }

    a = sys::sbrk(0);
    let cur = sys::sbrk(0);
    let diff = cur as isize - oldbrk as isize;
    c = sys::sbrk(-(diff as i32));
    if c != a {
        println!(
            "{}: sbrk downsize failed, a 0x{:x} c 0x{:x}",
            s, a as usize, c as usize
        );
        sys::exit(1);
    }
}

// can we read the kernel's memory?
fn kernmem(s: &str) {
    const KERNBASE: usize = 0x80000000;

    let mut a = KERNBASE;
    while a < KERNBASE + 2000000 {
        let pid = sys::fork();
        if pid < 0 {
            println!("{}: fork failed", s);
            sys::exit(1);
        }
        if pid == 0 {
            let v = unsafe { *(a as *const u8) as i8 as u32 };
            println!("{}: oops could read 0x{:x} = {:x}", s, a, v);
            sys::exit(1);
        }
        let mut xstatus: i32 = 0;
        sys::wait(Some(&mut xstatus));
        if xstatus != -1 {
            // did kernel kill child?
            sys::exit(1);
        }
        a += 50000;
    }
}

// user code should not be able to write to addresses above MAXVA.
#[allow(non_snake_case)]
fn MAXVAplus(s: &str) {
    let mut a: usize = MAXVA;
    while a != 0 {
        let pid = sys::fork();
        if pid < 0 {
            println!("{}: fork failed", s);
            sys::exit(1);
        }
        if pid == 0 {
            unsafe {
                *(a as *mut u8) = 99;
            }
            println!("{}: oops wrote 0x{:x}", s, a);
            sys::exit(1);
        }
        let mut xstatus: i32 = 0;
        sys::wait(Some(&mut xstatus));
        if xstatus != -1 {
            // did kernel kill child?
            sys::exit(1);
        }
        a <<= 1;
    }
}

// if we run the system out of memory, does it clean up the last
// failed allocation?
fn sbrkfail(s: &str) {
    const BIG: usize = 100 * 1024 * 1024;
    let mut fds = [0i32; 2];
    let mut scratch: u8 = 0;
    let mut pids = [0i32; 10];
    let mut failed = 0;
    let mut xstatus: i32 = 0;

    if sys::pipe(&mut fds) != 0 {
        println!("{}: pipe() failed", s);
        sys::exit(1);
    }
    for pid in &mut pids {
        *pid = sys::fork();
        if *pid == 0 {
            // allocate a lot of memory
            let want = BIG.wrapping_sub(sys::sbrk(0) as usize);
            let r = sys::sbrk(want as i32);
            if sbrk_error(r) {
                unsafe { sys::sys_write(fds[1], b"0".as_ptr(), 1) };
            } else {
                unsafe { sys::sys_write(fds[1], b"1".as_ptr(), 1) };
            }
            // sit around until killed
            loop {
                sys::pause(1000);
            }
        }
        if *pid >= 0 {
            unsafe { sys::sys_read(fds[0], &mut scratch, 1) };
            if scratch == b'0' {
                failed = 1;
            }
        }
    }
    if failed == 0 {
        println!("{}: no allocation failed; allocate more?", s);
    }

    // if those failed allocations freed up the pages they did allocate,
    // we'll be able to allocate here
    let c = sys::sbrk(PGSIZE as i32);
    for &pid in &pids {
        if pid < 0 {
            continue;
        }
        sys::kill(pid);
        sys::wait(None);
    }
    if sbrk_error(c) {
        println!("{}: failed sbrk leaked memory", s);
        sys::exit(1);
    }

    // test running fork with the above allocated page
    let pid = sys::fork();
    if pid < 0 {
        println!("{}: fork failed", s);
        sys::exit(1);
    }
    if pid == 0 {
        // allocate a lot of memory. this should produce an error
        let a = sys::sbrk((10 * BIG) as i32);
        if sbrk_error(a) {
            sys::exit(0);
        }
        println!("{}: allocate a lot of memory succeeded {}", s, 10 * BIG);
        sys::exit(1);
    }
    sys::wait(Some(&mut xstatus));
    if xstatus != 0 {
        sys::exit(1);
    }
}

// test reads/writes from/to allocated memory
fn sbrkarg(s: &str) {
    let a = sys::sbrk(PGSIZE as i32);
    let fd = sys::open("sbrk", O_CREATE | O_WRONLY);
    sys::unlink("sbrk");
    if fd < 0 {
        println!("{}: open sbrk failed", s);
        sys::exit(1);
    }
    let n = unsafe { sys::sys_write(fd, a, PGSIZE) };
    if n < 0 {
        println!("{}: write sbrk failed", s);
        sys::exit(1);
    }
    sys::close(fd);

    // test writes to allocated memory
    let a = sys::sbrk(PGSIZE as i32);
    if unsafe { sys::pipe_raw(a as *mut i32) } != 0 {
        println!("{}: pipe() failed", s);
        sys::exit(1);
    }
}

fn validatetest(s: &str) {
    let hi: usize = 1100 * 1024;
    let nosuch = cstr("nosuchfile");

    let mut p: usize = 0;
    while p <= hi {
        // try to crash the kernel by passing in a bad string pointer
        if unsafe { sys::link_raw(nosuch.as_ptr(), p as *const u8) } >= 0 {
            println!("{}: link unexpectedly succeeded for pointer 0x{:x}", s, p);
            sys::exit(1);
        }
        p += PGSIZE;
    }
}

fn badmknod(s: &str) {
    sys::unlink("badmknod");
    let invalid = [
        (-1, 0),
        (0x1_0001, 0),
        (1, -1),
        (1, 0x1_0001),
        (i32::MAX, 0),
    ];
    for &(major, minor) in &invalid {
        if sys::mknod("badmknod", major, minor) != Errno::Inval.neg_code() {
            println!("{}: mknod({}, {}) should fail with EINVAL", s, major, minor);
            sys::exit(1);
        }
        let fd = sys::open("badmknod", 0);
        if fd >= 0 {
            println!(
                "{}: mknod({}, {}) unexpectedly created badmknod",
                s, major, minor
            );
            sys::exit(1);
        }
        sys::unlink("badmknod");
    }

    if sys::mknod("badmknod", 1, 0) != 0 {
        println!("{}: valid mknod failed", s);
        sys::exit(1);
    }
    let fd = sys::open("badmknod", 0);
    if fd < 0 {
        println!("{}: opening valid mknod failed", s);
        sys::exit(1);
    }
    sys::close(fd);
    if sys::unlink("badmknod") != 0 {
        println!("{}: unlink valid mknod failed", s);
        sys::exit(1);
    }
}

// does uninitialized data start out zero?
fn bsstest(s: &str) {
    for i in 0..10000 {
        let v = unsafe { ptr::read_volatile(uninit_ptr().add(i)) };
        if v != 0 {
            println!("{}: bss test failed", s);
            sys::exit(1);
        }
    }
}

// does exec return an error if the arguments
// are larger than a page? or does it write
// below the stack and wreck the instructions/data?
fn bigargtest(s: &str) {
    const MAXARG: usize = 32;

    sys::unlink("bigarg-ok");
    let pid = sys::fork();
    if pid == 0 {
        let mut big = vec![b' '; 400];
        big[400 - 1] = 0;
        let mut ptrs: Vec<*const u8> = Vec::with_capacity(MAXARG);
        for _ in 0..MAXARG - 1 {
            ptrs.push(big.as_ptr());
        }
        ptrs.push(ptr::null());
        // this exec() should fail (and return) because the
        // arguments are too large.
        let path = cstr("echo");
        unsafe { sys::exec_raw(path.as_ptr(), ptrs.as_ptr()) };
        let fd = sys::open("bigarg-ok", O_CREATE);
        sys::close(fd);
        sys::exit(0);
    } else if pid < 0 {
        println!("{}: bigargtest: fork failed", s);
        sys::exit(1);
    }

    let mut xstatus: i32 = 0;
    sys::wait(Some(&mut xstatus));
    if xstatus != 0 {
        sys::exit(xstatus);
    }
    let fd = sys::open("bigarg-ok", 0);
    if fd < 0 {
        println!("{}: bigarg test failed!", s);
        sys::exit(1);
    }
    sys::close(fd);
}

// what happens when the file system runs out of blocks?
// answer: balloc panics, so this test is not useful.
#[allow(dead_code)] // Kept for reference; not registered in the runner.
fn fsfull() {
    let mut nfiles: i32 = 0;
    let mut fsblocks: i32 = 0;

    println!("fsfull test");

    loop {
        let mut name = [0u8; 64];
        name[0] = b'f';
        name[1] = b'0'.wrapping_add((nfiles / 1000) as u8);
        name[2] = b'0'.wrapping_add(((nfiles % 1000) / 100) as u8);
        name[3] = b'0'.wrapping_add(((nfiles % 100) / 10) as u8);
        name[4] = b'0'.wrapping_add((nfiles % 10) as u8);
        name[5] = 0;
        println!("writing {}", unsafe { sys::cstr_to_string(name.as_ptr()) });
        let fd = unsafe { sys::open_raw(name.as_ptr(), O_CREATE | O_RDWR) };
        if fd < 0 {
            println!("open {} failed", unsafe {
                sys::cstr_to_string(name.as_ptr())
            });
            break;
        }
        let mut total: i32 = 0;
        loop {
            let cc = unsafe { sys::sys_write(fd, buf(), BSIZE) };
            if cc < BSIZE as i32 {
                break;
            }
            total += cc;
            fsblocks += 1;
        }
        println!("wrote {} bytes", total);
        sys::close(fd);
        if total == 0 {
            break;
        }
        nfiles += 1;
    }

    while nfiles >= 0 {
        let mut name = [0u8; 64];
        name[0] = b'f';
        name[1] = b'0'.wrapping_add((nfiles / 1000) as u8);
        name[2] = b'0'.wrapping_add(((nfiles % 1000) / 100) as u8);
        name[3] = b'0'.wrapping_add(((nfiles % 100) / 10) as u8);
        name[4] = b'0'.wrapping_add((nfiles % 10) as u8);
        name[5] = 0;
        unsafe { sys::unlink_raw(name.as_ptr()) };
        nfiles -= 1;
    }

    println!("fsfull test finished, {} blocks", fsblocks);
}

fn argptest(s: &str) {
    let fd = sys::open("init", O_RDONLY);
    if fd < 0 {
        println!("{}: open failed", s);
        sys::exit(1);
    }
    let p = sys::sbrk(0);
    unsafe { sys::sys_read(fd, p.sub(1), -1i32 as usize) };
    sys::close(fd);
}

// check that there's an invalid page beneath
// the user stack, to catch stack overflow.
fn stacktest(s: &str) {
    const USERSTACK: usize = 1;

    let pid = sys::fork();
    if pid == 0 {
        let sp: usize;
        unsafe {
            core::arch::asm!("mv {}, sp", out(reg) sp);
        }
        let sp = (sp as *mut u8).wrapping_sub(USERSTACK * PGSIZE);
        // the *sp should cause a trap.
        let v = unsafe { ptr::read_volatile(sp) } as i8;
        println!("{}: stacktest: read below stack {}", s, v);
        sys::exit(1);
    } else if pid < 0 {
        println!("{}: fork failed", s);
        sys::exit(1);
    }
    let mut xstatus: i32 = 0;
    sys::wait(Some(&mut xstatus));
    if xstatus == -1 {
        // kernel killed child?
        sys::exit(0);
    } else {
        sys::exit(xstatus);
    }
}

// check that writes to a few forbidden addresses
// cause a fault, e.g. process's text and TRAMPOLINE.
fn nowrite(s: &str) {
    let addrs: [usize; 6] = [
        0,
        0x80000000,
        0x3fffffe000,
        0x3ffffff000,
        0x4000000000,
        0xffffffffffffffff,
    ];

    for &addr in addrs.iter() {
        let pid = sys::fork();
        if pid == 0 {
            let a = addr as *mut i32;
            unsafe {
                ptr::write_volatile(a, 10);
            }
            println!("{}: write to 0x{:x} did not fail!", s, addr);
            sys::exit(0);
        } else if pid < 0 {
            println!("{}: fork failed", s);
            sys::exit(1);
        }
        let mut xstatus: i32 = 0;
        sys::wait(Some(&mut xstatus));
        if xstatus == 0 {
            // kernel did not kill child!
            sys::exit(1);
        }
    }
    sys::exit(0);
}

// regression test. copyin(), copyout(), and copyinstr() used to cast
// the virtual page address to uint, which (with certain wild system
// call arguments) resulted in a kernel page faults.
fn pgbug(_s: &str) {
    let argv = [ptr::null::<u8>()];
    let big = 0xeaeb0b5b00002f5e_usize;
    unsafe { sys::exec_raw(big as *const u8, argv.as_ptr()) };
    unsafe { sys::pipe_raw(big as *mut i32) };

    sys::exit(0);
}

// regression test. does the kernel panic if a process sbrk()s its
// size to be less than a page, or zero, or reduces the break by an
// amount too small to cause a page to be freed?
fn sbrkbugs(_s: &str) {
    let pid = sys::fork();
    if pid < 0 {
        println!("fork failed");
        sys::exit(1);
    }
    if pid == 0 {
        let sz = sys::sbrk(0) as usize;
        // free all user memory; there used to be a bug that
        // would not adjust p->sz correctly in this case,
        // causing exit() to panic.
        sys::sbrk(-(sz as i32));
        // user page fault here.
        sys::exit(0);
    }
    sys::wait(None);

    let pid = sys::fork();
    if pid < 0 {
        println!("fork failed");
        sys::exit(1);
    }
    if pid == 0 {
        let sz = sys::sbrk(0) as i32;
        // set the break to somewhere in the very first
        // page; there used to be a bug that would incorrectly
        // free the first page.
        sys::sbrk(-(sz - 3500));
        sys::exit(0);
    }
    sys::wait(None);

    let pid = sys::fork();
    if pid < 0 {
        println!("fork failed");
        sys::exit(1);
    }
    if pid == 0 {
        // set the break in the middle of a page.
        let cur = sys::sbrk(0) as usize;
        sys::sbrk((10 * PGSIZE + 2048).wrapping_sub(cur) as i32);

        // reduce the break a bit, but not enough to
        // cause a page to be freed. this used to cause
        // a panic.
        sys::sbrk(-10);

        sys::exit(0);
    }
    sys::wait(None);

    sys::exit(0);
}

// if process size was somewhat more than a page boundary, and then
// shrunk to be somewhat less than that page boundary, can the kernel
// still copyin() from addresses in the last page?
fn sbrklast(_s: &str) {
    let mut top = sys::sbrk(0) as usize;
    if !top.is_multiple_of(PGSIZE) {
        sys::sbrk((PGSIZE - (top % PGSIZE)) as i32);
    }
    sys::sbrk(PGSIZE as i32);
    sys::sbrk(10);
    sys::sbrk(-20);
    top = sys::sbrk(0) as usize;
    let p = (top - 64) as *mut u8;
    unsafe {
        *p = b'x';
        *p.add(1) = 0;
    }
    let fd = unsafe { sys::open_raw(p, O_RDWR | O_CREATE) };
    unsafe { sys::sys_write(fd, p, 1) };
    sys::close(fd);
    let fd = unsafe { sys::open_raw(p, O_RDWR) };
    unsafe {
        *p = 0;
    }
    unsafe { sys::sys_read(fd, p, 1) };
    if unsafe { *p } != b'x' {
        sys::exit(1);
    }
}

// does sbrk handle signed int32 wrap-around with
// negative arguments?
fn sbrk8000(_s: &str) {
    sys::sbrk(0x80000004u32 as i32);
    let top = sys::sbrk(0);
    unsafe {
        let v = ptr::read_volatile(top.sub(1));
        ptr::write_volatile(top.sub(1), v.wrapping_add(1));
    }
}

// regression test. test whether exec() leaks memory if one of the
// arguments is invalid. the test passes if the kernel doesn't panic.
fn badarg(_s: &str) {
    let argv = [0xffffffffusize as *const u8, ptr::null()];
    let path = cstr("echo");
    for _ in 0..50000 {
        unsafe { sys::exec_raw(path.as_ptr(), argv.as_ptr()) };
    }

    sys::exit(0);
}

fn nosys(_s: &str) {
    let expected = Errno::NoSys.neg_code() as isize;
    for num in [0usize, 999, (1usize << 32) | SYS_GETPID] {
        let ret = unsafe { sys::syscall_raw(num, 0, 0, 0) };
        if ret != expected {
            println!("syscall {} returned {}, expected {}", num, ret, expected);
            sys::exit(1);
        }
    }
}

const REGION_SZ: usize = 1024 * 1024 * 1024;

// Touch a page every 64 pages, which with lazy allocation
// causes one page to be allocated.
fn lazy_alloc(_s: &str) {
    let prev_end = sys::sbrklazy(REGION_SZ as i32);
    if sbrk_error(prev_end) {
        println!("sbrklazy() failed");
        sys::exit(1);
    }
    let new_end = prev_end as usize + REGION_SZ;

    let mut i = unsafe { prev_end.add(PGSIZE) };
    while (i as usize) < new_end {
        unsafe {
            *(i as *mut *mut u8) = i;
        }
        i = unsafe { i.add(64 * PGSIZE) };
    }

    let mut i = unsafe { prev_end.add(PGSIZE) };
    while (i as usize) < new_end {
        if unsafe { *(i as *mut *mut u8) } != i {
            println!("failed to read value from memory");
            sys::exit(1);
        }
        i = unsafe { i.add(64 * PGSIZE) };
    }

    sys::exit(0);
}

// Touch a page every 64 pages in region, which with lazy allocation
// causes one page to be allocated. Check that freeing the region
// frees the allocated pages.
fn lazy_unmap(_s: &str) {
    let prev_end = sys::sbrklazy(REGION_SZ as i32);
    if sbrk_error(prev_end) {
        println!("sbrklazy() failed");
        sys::exit(1);
    }
    let new_end = prev_end as usize + REGION_SZ;

    let mut i = unsafe { prev_end.add(PGSIZE) };
    while (i as usize) < new_end {
        unsafe {
            *(i as *mut *mut u8) = i;
        }
        i = unsafe { i.add(PGSIZE * PGSIZE) };
    }

    let mut i = unsafe { prev_end.add(PGSIZE) };
    while (i as usize) < new_end {
        let pid = sys::fork();
        if pid < 0 {
            println!("error forking");
            sys::exit(1);
        } else if pid == 0 {
            sys::sbrklazy(-(REGION_SZ as i32));
            unsafe {
                *(i as *mut *mut u8) = i;
            }
            sys::exit(0);
        } else {
            let mut status: i32 = 0;
            sys::wait(Some(&mut status));
            if status == 0 {
                println!("memory not unmapped");
                sys::exit(1);
            }
        }
        i = unsafe { i.add(PGSIZE * PGSIZE) };
    }

    sys::exit(0);
}

fn lazy_copy(_s: &str) {
    // copyinstr on lazy page
    {
        let p = sys::sbrk(0);
        sys::sbrklazy((4 * PGSIZE) as i32);
        unsafe { sys::open_raw(p.add(8192), 0) };
    }

    {
        let xx = sys::sbrk(0);
        let ret = sys::sbrk(-(((xx as usize) + 1) as i32));
        if ret != xx {
            println!("sbrk(sbrk(0)+1) returned 0x{:x}, not old sz", ret as usize);
            sys::exit(1);
        }
    }

    // read() and write() to these addresses should fail.
    let bad: [usize; 6] = [
        0x3fffffc000,
        0x3fffffd000,
        0x3fffffe000,
        0x3ffffff000,
        0x4000000000,
        0x8000000000,
    ];
    for &b in bad.iter() {
        let fd = sys::open("README", 0);
        if fd < 0 {
            println!("cannot open README");
            sys::exit(1);
        }
        if unsafe { sys::sys_read(fd, b as *mut u8, 512) } >= 0 {
            println!("read succeeded");
            sys::exit(1);
        }
        sys::close(fd);
        let fd = sys::open("junk", O_CREATE | O_RDWR | O_TRUNC);
        if fd < 0 {
            println!("cannot open junk");
            sys::exit(1);
        }
        if unsafe { sys::sys_write(fd, b as *const u8, 512) } >= 0 {
            println!("write succeeded");
            sys::exit(1);
        }
        sys::close(fd);
    }

    sys::exit(0);
}

fn lazy_copyinstr(s: &str) {
    let mut p = sys::sbrk(0);
    sys::sbrk((PGSIZE - (p as usize % PGSIZE)) as i32);

    p = sys::sbrk(0);
    if !(p as usize).is_multiple_of(PGSIZE) {
        println!("{}: sbrk did not align", s);
        sys::exit(1);
    }

    sys::sbrklazy((2 * PGSIZE) as i32);
    unsafe {
        *p.add(4095) = b'/';
    }
    let fd = unsafe { sys::open_raw(p.add(4095), O_RDONLY) };
    if fd < 0 {
        print!("could not open /");
        sys::exit(1);
    }

    let mut st = Stat::default();
    let r = sys::fstat(fd, &mut st);
    if r < 0 {
        print!("could not stat /");
        sys::exit(1);
    }

    if st.kind != T_DIR {
        print!("/ is not T_DIR");
        sys::exit(1);
    }

    sys::close(fd);
}

fn lazy_sbrk(_s: &str) {
    const TRAPFRAME: usize = MAXVA - 2 * PGSIZE;

    // sbrk() takes just int, so take 2^30-sized steps towards MAXVA
    let mut p = sys::sbrk(0);
    while (p as usize) < MAXVA - (1 << 30) {
        p = sys::sbrklazy(1 << 30);
        if sbrk_error(p) {
            println!("sbrklazy({}) returned 0x{:x}", 1 << 30, p as usize);
            sys::exit(1);
        }

        p = sys::sbrklazy(0);
    }

    let n = (TRAPFRAME - PGSIZE) - p as usize;

    let p1 = sys::sbrklazy(n as i32);
    if sbrk_error(p1) || p1 != p {
        println!(
            "sbrklazy({}) returned 0x{:x}, not expected 0x{:x}",
            n, p1 as usize, p as usize
        );
        sys::exit(1);
    }

    p = sys::sbrk(PGSIZE as i32);
    if sbrk_error(p) || p as usize != TRAPFRAME - PGSIZE {
        println!(
            "sbrk({}) returned 0x{:x}, not expected TRAPFRAME-PGSIZE",
            PGSIZE, p as usize
        );
        sys::exit(1);
    }

    unsafe {
        *p = 1;
    }
    if unsafe { *p.add(1) } != 0 {
        println!("sbrk() returned non-zero-filled memory");
        sys::exit(1);
    }

    p = sys::sbrk(1);
    if !sbrk_error(p) {
        println!("sbrk(1) returned 0x{:x}, expected error", p as usize);
        sys::exit(1);
    }

    p = sys::sbrklazy(1);
    if !sbrk_error(p) {
        println!("sbrklazy(1) returned 0x{:x}, expected error", p as usize);
        sys::exit(1);
    }

    sys::exit(0);
}

fn partial_write(s: &str) {
    // Create testfile containing "A".
    // write() 2 bytes that span page boundary: first is "X", second is unmapped.
    // Potential problem: write errors, forgets to log the updated first byte.
    // read() from file returns "X".
    // Flush buffer cache with some large writes.
    // read() from file should still return "X" (but might return "A" due to bug).

    sys::unlink("testfile");
    let mut fd = sys::open("testfile", O_CREATE | O_RDWR);
    if fd < 0 {
        println!("{}: cannot create testfile", s);
        sys::exit(1);
    }

    let mut cc = unsafe { sys::sys_write(fd, b"A".as_ptr(), 1) };
    if cc != 1 {
        println!("{}: could not write A", s);
        sys::exit(1);
    }

    sys::close(fd);
    fd = sys::open("testfile", O_RDWR);
    if fd < 0 {
        println!("{}: cannot re-open testfile", s);
        sys::exit(1);
    }

    let mut p = sys::sbrk(0);
    sys::sbrk((PGSIZE - (p as usize % PGSIZE)) as i32);

    p = sys::sbrk(0);
    if !(p as usize).is_multiple_of(PGSIZE) {
        println!("{}: sbrk did not align", s);
        sys::exit(1);
    }

    unsafe {
        *p.sub(1) = b'X';
    }

    cc = unsafe { sys::sys_write(fd, p.sub(1), 2) };
    if cc >= 0 {
        println!("{}: write succeeded, should have failed", s);
        sys::exit(1);
    }

    sys::close(fd);

    fd = sys::open("testfile", O_RDONLY);
    if fd < 0 {
        println!("{}: cannot re-open testfile", s);
        sys::exit(1);
    }

    let mut b: u8 = 0;
    cc = unsafe { sys::sys_read(fd, &mut b, 1) };
    if cc != 1 {
        println!("{}: cannot read testfile", s);
        sys::exit(1);
    }

    sys::close(fd);

    if b != b'X' {
        println!("{}: read returned {}, expected X", s, b as char);
        sys::exit(1);
    }

    fd = sys::open("bigfile", O_CREATE | O_RDWR);
    let mut big = vec![0u8; 1024];
    for _ in 0..64 {
        memset(big.as_mut_ptr(), 0, 1024);
        cc = unsafe { sys::sys_write(fd, big.as_ptr(), 1024) };
        if cc != 1024 {
            println!("{}: could not write to bigfile", s);
            sys::exit(-1);
        }
    }
    sys::close(fd);

    sys::unlink("bigfile");

    fd = sys::open("testfile", O_RDONLY);
    if fd < 0 {
        println!("{}: cannot re-open testfile", s);
        sys::exit(1);
    }

    cc = unsafe { sys::sys_read(fd, &mut b, 1) };
    if cc != 1 {
        println!("{}: cannot read testfile", s);
        sys::exit(1);
    }

    sys::close(fd);

    if b != b'X' {
        println!("{}: read returned {}, expected X", s, b as char);
        sys::exit(1);
    }

    sys::unlink("testfile");
}

fn unlinkcwd(s: &str) {
    if sys::mkdir("/a") < 0 {
        println!("{}: mkdir /a failed", s);
        sys::exit(1);
    }
    if sys::mkdir("/a/b") < 0 {
        println!("{}: mkdir /a/b failed", s);
        sys::exit(1);
    }
    if sys::chdir("/a/b") < 0 {
        println!("{}: chdir failed", s);
        sys::exit(1);
    }
    if sys::unlink("/a/b") < 0 {
        println!("{}: unlink /a/b failed", s);
        sys::exit(1);
    }
    if sys::unlink("/a") < 0 {
        println!("{}: unlink /a failed", s);
        sys::exit(1);
    }
    if sys::open("../", O_RDONLY) > 0 {
        println!("{}: open ../ non-existing directory", s);
    }
    if sys::open("../c", O_CREATE) > 0 {
        println!("{}: create ../c non-existing file", s);
    }
}
// directory that uses indirect blocks
fn bigdir(s: &str) {
    const N: i32 = 500;

    sys::unlink("bd");

    let fd = sys::open("bd", O_CREATE);
    if fd < 0 {
        println!("{}: bigdir create failed", s);
        sys::exit(1);
    }
    sys::close(fd);

    for i in 0..N {
        let name = format!(
            "x{}{}",
            (b'0' + (i / 64) as u8) as char,
            (b'0' + (i % 64) as u8) as char
        );
        if sys::link("bd", &name) != 0 {
            println!("{}: bigdir i={} link(bd, {}) failed", s, i, name);
            sys::exit(1);
        }
    }

    sys::unlink("bd");
    for i in 0..N {
        let name = format!(
            "x{}{}",
            (b'0' + (i / 64) as u8) as char,
            (b'0' + (i % 64) as u8) as char
        );
        if sys::unlink(&name) != 0 {
            print!("{}: bigdir unlink failed", s);
            sys::exit(1);
        }
    }
}

// concurrent writes to try to provoke deadlock in the virtio disk
// driver.
fn manywrites(s: &str) {
    let nchildren = 4;
    let howmany = 30; // increase to look for deadlock

    for ci in 0..nchildren {
        let pid = sys::fork();
        if pid < 0 {
            println!("fork failed");
            sys::exit(1);
        }

        if pid == 0 {
            let name = format!("b{}", (b'a' + ci as u8) as char);
            sys::unlink(&name);

            for _ in 0..howmany {
                for _ in 0..ci + 1 {
                    let fd = sys::open(&name, O_CREATE | O_RDWR);
                    if fd < 0 {
                        println!("{}: cannot create {}", s, name);
                        sys::exit(1);
                    }
                    let sz = BUFSZ as i32;
                    let cc = sys::write(fd, buf_slice(BUFSZ));
                    if cc != sz {
                        println!("{}: write({}) ret {}", s, sz, cc);
                        sys::exit(1);
                    }
                    sys::close(fd);
                }
                sys::unlink(&name);
            }

            sys::unlink(&name);
            sys::exit(0);
        }
    }

    for _ in 0..nchildren {
        let mut st: i32 = 0;
        sys::wait(Some(&mut st));
        if st != 0 {
            sys::exit(st);
        }
    }
    sys::exit(0);
}

// regression test. does write() with an invalid buffer pointer cause
// a block to be allocated for a file that is then not freed when the
// file is deleted? if the kernel has this bug, it will panic: balloc:
// out of blocks. assumed_free may need to be raised to be more than
// the number of free blocks. this test takes a long time.
fn badwrite(_s: &str) {
    let assumed_free = 600;

    sys::unlink("junk");
    for _ in 0..assumed_free {
        let fd = sys::open("junk", O_CREATE | O_WRONLY);
        if fd < 0 {
            println!("open junk failed");
            sys::exit(1);
        }
        unsafe { sys::sys_write(fd, 0xffffffffffusize as *const u8, 1) };
        sys::close(fd);
        sys::unlink("junk");
    }

    let fd = sys::open("junk", O_CREATE | O_WRONLY);
    if fd < 0 {
        println!("open junk failed");
        sys::exit(1);
    }
    if sys::write(fd, b"x") != 1 {
        println!("write failed");
        sys::exit(1);
    }
    sys::close(fd);
    sys::unlink("junk");

    sys::exit(0);
}

// test the exec() code that cleans up if it runs out
// of memory. it's really a test that such a condition
// doesn't cause a panic.
fn execout(_s: &str) {
    for avail in 0..15 {
        let pid = sys::fork();
        if pid < 0 {
            println!("fork failed");
            sys::exit(1);
        } else if pid == 0 {
            // allocate all of memory.
            loop {
                let a = sys::sbrk(PGSIZE as i32);
                if sbrk_error(a) {
                    break;
                }
                unsafe { ptr::write_volatile(a.add(PGSIZE - 1), 1u8) };
            }

            // free a few pages, in order to let exec() make some
            // progress.
            for _ in 0..avail {
                sys::sbrk(-(PGSIZE as i32));
            }

            sys::close(1);
            let path = [b'e', b'c', b'h', b'o', 0u8];
            let a0 = [b'e', b'c', b'h', b'o', 0u8];
            let a1 = [b'x', 0u8];
            let argv = [a0.as_ptr(), a1.as_ptr(), ptr::null()];
            unsafe { sys::exec_raw(path.as_ptr(), argv.as_ptr()) };
            sys::exit(0);
        } else {
            sys::wait(None);
        }
    }

    sys::exit(0);
}

// can the kernel tolerate running out of disk space?
fn diskfull(s: &str) {
    let mut done = 0i32;

    sys::unlink("diskfulldir");

    let mut fi = 0i32;
    while done == 0 && b'0' as i32 + fi < 0o177 {
        let name = format!("big{}", (b'0' as i32 + fi) as u8 as char);
        sys::unlink(&name);
        let fd = sys::open(&name, O_CREATE | O_RDWR | O_TRUNC);
        if fd < 0 {
            // oops, ran out of inodes before running out of blocks.
            println!("{}: could not create file {}", s, name);
            break;
        }
        for _ in 0..MAXFILE {
            if sys::write(fd, buf_slice(BSIZE)) != BSIZE as i32 {
                done = 1;
                sys::close(fd);
                break;
            }
        }
        sys::close(fd);
        fi += 1;
    }

    // now that there are no free blocks, test that dirlink()
    // merely fails (doesn't panic) if it can't extend
    // directory content. one of these file creations
    // is expected to fail.
    let nzz = 128;
    for i in 0..nzz {
        let name = format!(
            "zz{}{}",
            (b'0' + (i / 32) as u8) as char,
            (b'0' + (i % 32) as u8) as char
        );
        sys::unlink(&name);
        let fd = sys::open(&name, O_CREATE | O_RDWR | O_TRUNC);
        if fd < 0 {
            break;
        }
        sys::close(fd);
    }

    // this mkdir() is expected to fail.
    if sys::mkdir("diskfulldir") == 0 {
        println!("{}: mkdir(diskfulldir) unexpectedly succeeded!", s);
    }

    sys::unlink("diskfulldir");

    for i in 0..nzz {
        let name = format!(
            "zz{}{}",
            (b'0' + (i / 32) as u8) as char,
            (b'0' + (i % 32) as u8) as char
        );
        sys::unlink(&name);
    }

    let mut i = 0i32;
    while b'0' as i32 + i < 0o177 {
        let name = format!("big{}", (b'0' as i32 + i) as u8 as char);
        sys::unlink(&name);
        i += 1;
    }
}

fn outofinodes(_s: &str) {
    let nzz = 32 * 32;
    for i in 0..nzz {
        let name = format!(
            "zz{}{}",
            (b'0' + (i / 32) as u8) as char,
            (b'0' + (i % 32) as u8) as char
        );
        sys::unlink(&name);
        let fd = sys::open(&name, O_CREATE | O_RDWR | O_TRUNC);
        if fd < 0 {
            // failure is eventually expected.
            break;
        }
        sys::close(fd);
    }

    for i in 0..nzz {
        let name = format!(
            "zz{}{}",
            (b'0' + (i / 32) as u8) as char,
            (b'0' + (i % 32) as u8) as char
        );
        sys::unlink(&name);
    }
}

// Ported test retained for reference; too large for the standard run.
#[allow(dead_code)]
fn linkoverflow(s: &str) {
    const TARGET: i32 = 32768;
    const DIRS: i32 = 64;
    let mut st = Stat::default();

    sys::unlink("/lof");
    let fd = sys::open("/lof", O_CREATE | O_RDWR);
    if fd < 0 {
        println!("{}: cannot create /lof", s);
        sys::exit(1);
    }
    sys::close(fd);

    for i in 0..TARGET {
        let d = i % DIRS;
        let f = i / DIRS;

        let pn = format!(
            "/d_{}{}",
            (b'a' + (d / 16) as u8) as char,
            (b'a' + (d % 16) as u8) as char
        );
        if f == 0 && sys::mkdir(&pn) < 0 {
            println!("{}: mkdir({}) failed", s, pn);
            sys::exit(1);
        }

        let pn = format!(
            "{}/l{}{}{}",
            pn,
            (b'a' + (f / 256) as u8) as char,
            (b'a' + ((f / 16) % 16) as u8) as char,
            (b'a' + (f % 16) as u8) as char
        );

        if sys::link("/lof", &pn) < 0 {
            if sys::stat("/lof", &mut st) < 0 {
                println!("{}: stat(/lof) failed", s);
                sys::exit(1);
            }
            if st.nlink == i16::MAX {
                // overflow check succeeded.
                break;
            }
            println!("{}: link failed after {} links (nlink={})", s, i, st.nlink);
            sys::exit(1);
        }

        if i % 100 == 0 {
            println!("{}: i={}, pn={}", s, i, pn);
        }
    }

    if sys::stat("/lof", &mut st) < 0 {
        println!("{}: stat(/lof) failed", s);
        sys::exit(1);
    }

    sys::unlink("/lof");

    if st.nlink < 0 {
        println!("{}: negative link count: {}", s, st.nlink);
        sys::exit(1);
    }
}

// O_TRUNC must not take effect if open() fails because NOFILE or global
// NFILE is exhausted.
fn truncnofile(s: &str) {
    const NOFILE: usize = 16;
    const NCHILD: usize = 12;

    sys::unlink("truncfail");
    let fd = sys::open("truncfail", O_CREATE | O_WRONLY | O_TRUNC);
    if fd < 0 {
        println!("{}: create truncfail failed", s);
        sys::exit(1);
    }
    if sys::write(fd, b"keepme") != 6 {
        println!("{}: write truncfail failed", s);
        sys::exit(1);
    }
    sys::close(fd);

    // Exhaust this process's NOFILE slots.
    let mut fillers = [-1i32; NOFILE];
    let mut nfill = 0usize;
    loop {
        let f = sys::open("truncfail", O_RDONLY);
        if f < 0 {
            break;
        }
        if nfill >= fillers.len() {
            println!("{}: more than NOFILE descriptors", s);
            sys::exit(1);
        }
        fillers[nfill] = f;
        nfill += 1;
    }
    if nfill == 0 {
        println!("{}: could not open any descriptors", s);
        sys::exit(1);
    }

    let bad = sys::open("truncfail", O_WRONLY | O_TRUNC);
    if bad >= 0 {
        println!("{}: O_TRUNC open succeeded with full fd table", s);
        sys::close(bad);
        sys::exit(1);
    }
    for f in &fillers[..nfill] {
        sys::close(*f);
    }

    let mut st = Stat::default();
    if sys::stat("truncfail", &mut st) < 0 || st.size != 6 {
        println!("{}: NOFILE exhaustion truncated file (size={})", s, st.size);
        sys::exit(1);
    }
    let fd = sys::open("truncfail", O_RDONLY);
    if fd < 0 {
        println!("{}: reopen truncfail failed", s);
        sys::exit(1);
    }
    let mut data = [0u8; 8];
    let n = sys::read(fd, &mut data);
    sys::close(fd);
    if n != 6 || &data[..6] != b"keepme" {
        println!("{}: NOFILE exhaustion changed file contents", s);
        sys::exit(1);
    }

    // Now exhaust the global NFILE table with children and retry.
    let mut pfd = [0i32; 2];
    if sys::pipe(&mut pfd) < 0 {
        println!("{}: pipe failed", s);
        sys::exit(1);
    }
    let mut pids = [0i32; NCHILD];
    for slot in pids.iter_mut() {
        let pid = sys::fork();
        if pid < 0 {
            println!("{}: fork failed", s);
            sys::exit(1);
        }
        if pid == 0 {
            loop {
                let f = sys::open("truncfail", O_RDONLY);
                if f < 0 {
                    break;
                }
            }
            if sys::write(pfd[1], b"R") != 1 {
                sys::exit(2);
            }
            loop {
                if sys::pause(1000) < 0 {
                    sys::exit(0);
                }
            }
        }
        *slot = pid;
    }
    sys::close(pfd[1]);

    let mut ready = [0u8; NCHILD];
    let mut got = 0usize;
    while got < NCHILD {
        let n = sys::read(pfd[0], &mut ready[got..]);
        if n <= 0 {
            println!("{}: NFILE children failed to report", s);
            sys::exit(1);
        }
        got += n as usize;
    }

    let mut failed = false;
    for &b in &ready {
        if b != b'R' {
            println!("{}: child could not fill NFILE", s);
            failed = true;
        }
    }

    let bad = sys::open("truncfail", O_WRONLY | O_TRUNC);
    if bad >= 0 {
        println!("{}: O_TRUNC open succeeded with NFILE full", s);
        sys::close(bad);
        failed = true;
    }

    for &pid in &pids {
        sys::kill(pid);
    }
    for _ in &pids {
        let mut status = 0i32;
        sys::wait(Some(&mut status));
    }
    sys::close(pfd[0]);

    let mut st = Stat::default();
    if sys::stat("truncfail", &mut st) < 0 || st.size != 6 {
        println!("{}: NFILE exhaustion truncated file (size={})", s, st.size);
        failed = true;
    }
    let fd = sys::open("truncfail", O_RDONLY);
    if fd < 0 {
        println!("{}: reopen after NFILE failed", s);
        failed = true;
    } else {
        let mut data = [0u8; 8];
        let n = sys::read(fd, &mut data);
        sys::close(fd);
        if n != 6 || &data[..6] != b"keepme" {
            println!("{}: NFILE exhaustion changed file contents", s);
            failed = true;
        }
    }
    sys::unlink("truncfail");
    if failed {
        sys::exit(1);
    }
}

// Concurrent inode cache eviction/reuse across harts.
fn inode_stress(s: &str) {
    const NINODE_PLUS: usize = 70;
    const NCHILD: usize = 5;
    const ROUNDS: usize = 8;

    let mut names: Vec<String> = Vec::with_capacity(NINODE_PLUS);
    for i in 0..NINODE_PLUS {
        let name = format!("ic{:02}", i);
        sys::unlink(&name);
        let fd = sys::open(&name, O_CREATE | O_RDWR | O_TRUNC);
        if fd < 0 {
            println!("{}: create {} failed", s, name);
            sys::exit(1);
        }
        let len = 16 + (i % 32);
        let mut data = [0u8; 64];
        for (j, slot) in data[..len].iter_mut().enumerate() {
            *slot = (i as u8).wrapping_add(j as u8);
        }
        if sys::write(fd, &data[..len]) != len as i32 {
            println!("{}: write {} failed", s, name);
            sys::exit(1);
        }
        sys::close(fd);
        names.push(name);
    }

    let mut pids = [0i32; NCHILD];
    for (child, slot) in pids.iter_mut().enumerate() {
        let pid = sys::fork();
        if pid < 0 {
            println!("{}: fork failed", s);
            sys::exit(1);
        }
        if pid == 0 {
            let mut rng = 0x9e37_79b9u32 ^ ((child as u32 + 1).wrapping_mul(0x85eb_ca6b));
            for _ in 0..(ROUNDS * NINODE_PLUS) {
                rng ^= rng << 13;
                rng ^= rng >> 17;
                rng ^= rng << 5;
                let idx = (rng as usize) % NINODE_PLUS;
                let name = &names[idx];
                let fd = sys::open(name, O_RDONLY);
                if fd < 0 {
                    println!("{}: open {} failed", s, name);
                    sys::exit(1);
                }
                let mut st = Stat::default();
                if sys::fstat(fd, &mut st) < 0 {
                    println!("{}: fstat {} failed", s, name);
                    sys::exit(1);
                }
                let len = 16 + (idx % 32);
                if st.size != len as u64 {
                    println!("{}: {} size {} expected {}", s, name, st.size, len);
                    sys::exit(1);
                }
                let mut data = [0u8; 64];
                let n = sys::read(fd, &mut data[..len]);
                if n != len as i32 {
                    println!("{}: read {} returned {}", s, name, n);
                    sys::exit(1);
                }
                for (j, &b) in data[..len].iter().enumerate() {
                    if b != (idx as u8).wrapping_add(j as u8) {
                        println!("{}: {} corrupt at {}", s, name, j);
                        sys::exit(1);
                    }
                }
                if sys::close(fd) != 0 {
                    println!("{}: close {} failed", s, name);
                    sys::exit(1);
                }
            }
            sys::exit(0);
        }
        *slot = pid;
    }

    let mut failed = false;
    for _ in &pids {
        let mut status = 0i32;
        let r = sys::wait(Some(&mut status));
        if r < 0 || status != 0 {
            println!("{}: child failed status={} wait={}", s, status, r);
            failed = true;
        }
    }
    for name in &names {
        if sys::unlink(name) < 0 {
            println!("{}: unlink {} failed", s, name);
            failed = true;
        }
    }
    if failed {
        sys::exit(1);
    }
}

// Zero and negative read/write counts.
fn io_counts(s: &str) {
    const PIPESIZE: usize = 512;
    let neg1 = (-1i32) as usize;
    let min_count = i32::MIN as usize;
    let mut one = [0u8; 1];

    sys::unlink("countfile");
    let fd = sys::open("countfile", O_CREATE | O_RDWR | O_TRUNC);
    if fd < 0 {
        println!("{}: create countfile failed", s);
        sys::exit(1);
    }
    if sys::write(fd, b"abcdef") != 6 {
        println!("{}: initial write failed", s);
        sys::exit(1);
    }
    sys::close(fd);

    let fd = sys::open("countfile", O_RDONLY);
    if fd < 0 {
        println!("{}: open countfile failed", s);
        sys::exit(1);
    }
    if unsafe { sys::sys_read(fd, one.as_mut_ptr(), 0) } != 0 {
        println!("{}: read count 0 failed", s);
        sys::exit(1);
    }
    let expected = Errno::Inval.neg_code();
    for count in [neg1, min_count] {
        let ret = unsafe { sys::sys_read(fd, one.as_mut_ptr(), count) };
        if ret != expected {
            println!(
                "{}: read count {} returned {}, expected {}",
                s, count, ret, expected
            );
            sys::exit(1);
        }
    }
    if sys::read(fd, &mut one) != 1 || one[0] != b'a' {
        println!("{}: negative/zero read advanced file offset", s);
        sys::exit(1);
    }
    sys::close(fd);

    let fd = sys::open("countfile", O_WRONLY);
    if fd < 0 {
        println!("{}: reopen countfile failed", s);
        sys::exit(1);
    }
    if unsafe { sys::sys_write(fd, b"Q".as_ptr(), 0) } != 0 {
        println!("{}: zero write count failed", s);
        sys::exit(1);
    }
    for count in [neg1, min_count] {
        let ret = unsafe { sys::sys_write(fd, b"Q".as_ptr(), count) };
        if ret != expected {
            println!(
                "{}: write count {} returned {}, expected {}",
                s, count, ret, expected
            );
            sys::exit(1);
        }
    }
    if sys::write(fd, b"Z") != 1 {
        println!("{}: write after bad counts failed", s);
        sys::exit(1);
    }
    sys::close(fd);
    let fd = sys::open("countfile", O_RDONLY);
    if fd < 0 {
        println!("{}: reopen countfile read failed", s);
        sys::exit(1);
    }
    let mut data = [0u8; 6];
    let n = sys::read(fd, &mut data);
    sys::close(fd);
    if n != 6 || &data != b"Zbcdef" {
        println!("{}: negative/zero write advanced file offset", s);
        sys::exit(1);
    }
    sys::unlink("countfile");

    let mut fds = [0i32; 2];
    if sys::pipe(&mut fds) < 0 {
        println!("{}: pipe failed", s);
        sys::exit(1);
    }
    if unsafe { sys::sys_read(fds[0], one.as_mut_ptr(), 0) } != 0 {
        println!("{}: zero-length read on empty pipe failed", s);
        sys::exit(1);
    }
    let fill = [b'p'; PIPESIZE];
    if sys::write(fds[1], &fill) != PIPESIZE as i32 {
        println!("{}: pipe fill failed", s);
        sys::exit(1);
    }
    if unsafe { sys::sys_write(fds[1], b"p".as_ptr(), 0) } != 0 {
        println!("{}: zero-length write on full pipe failed", s);
        sys::exit(1);
    }
    if unsafe { sys::sys_read(fds[0], one.as_mut_ptr(), 0) } != 0 {
        println!("{}: zero-length read on full pipe failed", s);
        sys::exit(1);
    }
    let ret = unsafe { sys::sys_read(fds[0], one.as_mut_ptr(), neg1) };
    if ret != expected {
        println!(
            "{}: pipe read count {} returned {}, expected {}",
            s, neg1, ret, expected
        );
        sys::exit(1);
    }
    let ret = unsafe { sys::sys_write(fds[1], b"p".as_ptr(), min_count) };
    if ret != expected {
        println!(
            "{}: pipe write count {} returned {}, expected {}",
            s, min_count, ret, expected
        );
        sys::exit(1);
    }
    sys::close(fds[0]);
    sys::close(fds[1]);

    if unsafe { sys::sys_read(0, one.as_mut_ptr(), 0) } != 0
        || unsafe { sys::sys_write(1, b":".as_ptr(), 0) } != 0
    {
        println!("{}: zero console count failed", s);
        sys::exit(1);
    }
    let ret = unsafe { sys::sys_read(0, one.as_mut_ptr(), neg1) };
    if ret != expected {
        println!(
            "{}: console read count {} returned {}, expected {}",
            s, neg1, ret, expected
        );
        sys::exit(1);
    }
    let ret = unsafe { sys::sys_write(1, b"x".as_ptr(), min_count) };
    if ret != expected {
        println!(
            "{}: console write count {} returned {}, expected {}",
            s, min_count, ret, expected
        );
        sys::exit(1);
    }
}

#[repr(align(8))]
struct StatBuf([u8; STAT_SIZE]);

fn stat_padding(s: &str) {
    let fd = sys::open("README", O_RDONLY);
    if fd < 0 {
        println!("{}: open README failed", s);
        sys::exit(1);
    }
    let mut raw = StatBuf([0xAA; STAT_SIZE]);
    // SAFETY: raw is 8-byte aligned and large enough for Stat; the kernel
    // writes STAT_SIZE bytes through this pointer.
    let r = unsafe { sys::fstat_raw(fd, raw.0.as_mut_ptr().cast::<Stat>()) };
    sys::close(fd);
    if r < 0 {
        println!("{}: fstat failed", s);
        sys::exit(1);
    }
    if raw.0[12..16] != [0, 0, 0, 0] {
        println!("{}: fstat leaked Stat padding", s);
        sys::exit(1);
    }
}

// Concurrent shared FileRef dup/read/write/close across fork.
fn shared_file_race(s: &str) {
    const NCHILD: usize = 4;
    const ITERS: usize = 16;
    const CHUNK: usize = 64;
    const TOTAL: usize = NCHILD * ITERS * CHUNK;

    sys::unlink("sharew");
    sys::unlink("sharer");
    let src = buf_slice(TOTAL);
    for (i, b) in src.iter_mut().enumerate() {
        *b = (i % 251) as u8;
    }
    let fd = sys::open("sharer", O_CREATE | O_WRONLY | O_TRUNC);
    if fd < 0 {
        println!("{}: create sharer failed", s);
        sys::exit(1);
    }
    if sys::write(fd, src) != TOTAL as i32 {
        println!("{}: write sharer failed", s);
        sys::exit(1);
    }
    sys::close(fd);

    let swfd = sys::open("sharew", O_CREATE | O_RDWR | O_TRUNC);
    let srfd = sys::open("sharer", O_RDONLY);
    if swfd < 0 || srfd < 0 {
        println!("{}: open shared files failed", s);
        sys::exit(1);
    }

    let mut pids = [0i32; NCHILD];
    for (child, slot) in pids.iter_mut().enumerate() {
        let pid = sys::fork();
        if pid < 0 {
            println!("{}: fork failed", s);
            sys::exit(1);
        }
        if pid == 0 {
            let marker = b'A' + child as u8;
            let wbuf = [marker; CHUNK];
            for _ in 0..ITERS {
                let wd = sys::dup(swfd);
                let rd = sys::dup(srfd);
                if wd < 0 || rd < 0 {
                    println!("{}: dup failed", s);
                    sys::exit(1);
                }
                if sys::write(wd, &wbuf) != CHUNK as i32 {
                    println!("{}: shared write failed", s);
                    sys::exit(1);
                }
                let mut rbuf = [0u8; CHUNK];
                if sys::read(rd, &mut rbuf) != CHUNK as i32 {
                    println!("{}: shared read failed", s);
                    sys::exit(1);
                }
                let first = rbuf[0] as usize;
                for (i, &b) in rbuf.iter().enumerate() {
                    if b as usize != (first + i) % 251 {
                        println!("{}: shared read corrupt at byte {}", s, i);
                        sys::exit(1);
                    }
                }
                if sys::close(wd) != 0 || sys::close(rd) != 0 {
                    println!("{}: close dup failed", s);
                    sys::exit(1);
                }
            }
            if sys::close(swfd) != 0 || sys::close(srfd) != 0 {
                println!("{}: close inherited failed", s);
                sys::exit(1);
            }
            sys::exit(0);
        }
        *slot = pid;
    }

    let mut failed = false;
    for _ in &pids {
        let mut status = 0i32;
        let r = sys::wait(Some(&mut status));
        if r < 0 || status != 0 {
            println!("{}: child failed status={} wait={}", s, status, r);
            failed = true;
        }
    }
    // All shared read requests consumed the file exactly once.
    let mut one = [0u8; 1];
    if sys::read(srfd, &mut one) != 0 {
        println!("{}: shared read offset not at EOF", s);
        failed = true;
    }
    if sys::close(swfd) != 0 || sys::close(srfd) != 0 {
        println!("{}: close parent shared fds failed", s);
        failed = true;
    }
    let mut st = Stat::default();
    if sys::stat("sharew", &mut st) < 0 || st.size != TOTAL as u64 {
        println!("{}: sharew size {} expected {}", s, st.size, TOTAL);
        failed = true;
    }
    let rfd = sys::open("sharew", O_RDONLY);
    if rfd < 0 {
        println!("{}: open sharew failed", s);
        failed = true;
    } else {
        let out = buf_slice(TOTAL);
        let n = sys::read(rfd, out);
        sys::close(rfd);
        if n != TOTAL as i32 {
            println!("{}: read sharew got {}", s, n);
            failed = true;
        } else {
            let mut counts = [0usize; NCHILD];
            for &b in out.iter() {
                if b < b'A' || b >= b'A' + NCHILD as u8 {
                    println!("{}: sharew corrupt byte {}", s, b);
                    failed = true;
                    break;
                }
                counts[(b - b'A') as usize] += 1;
            }
            for (i, count) in counts.iter().enumerate() {
                if *count != ITERS * CHUNK {
                    println!("{}: sharew child {} count {}", s, i, count);
                    failed = true;
                }
            }
        }
    }
    sys::unlink("sharew");
    sys::unlink("sharer");
    if failed {
        sys::exit(1);
    }
}

// ---------------------------------------------------------------------------
// Test runner
// ---------------------------------------------------------------------------

type TestFn = fn(&str);

struct Test {
    f: TestFn,
    s: &'static str,
}

static QUICKTESTS: &[Test] = &[
    Test {
        f: copyin,
        s: "copyin",
    },
    Test {
        f: copyout,
        s: "copyout",
    },
    Test {
        f: copyinstr1,
        s: "copyinstr1",
    },
    Test {
        f: copyinstr2,
        s: "copyinstr2",
    },
    Test {
        f: copyinstr3,
        s: "copyinstr3",
    },
    Test {
        f: rwsbrk,
        s: "rwsbrk",
    },
    Test {
        f: truncate1,
        s: "truncate1",
    },
    Test {
        f: truncate2,
        s: "truncate2",
    },
    Test {
        f: truncate3,
        s: "truncate3",
    },
    Test {
        f: openiputtest,
        s: "openiput",
    },
    Test {
        f: exitiputtest,
        s: "exitiput",
    },
    Test {
        f: iputtest,
        s: "iput",
    },
    Test {
        f: opentest,
        s: "opentest",
    },
    Test {
        f: writetest,
        s: "writetest",
    },
    Test {
        f: writebig,
        s: "writebig",
    },
    Test {
        f: createtest,
        s: "createtest",
    },
    Test {
        f: dirtest,
        s: "dirtest",
    },
    Test {
        f: exectest,
        s: "exectest",
    },
    Test {
        f: pipezero,
        s: "pipezero",
    },
    Test {
        f: pipe1,
        s: "pipe1",
    },
    Test {
        f: killstatus,
        s: "killstatus",
    },
    Test {
        f: killzero,
        s: "killzero",
    },
    Test {
        f: preempt,
        s: "preempt",
    },
    Test {
        f: exitwait,
        s: "exitwait",
    },
    Test {
        f: reparent,
        s: "reparent",
    },
    Test {
        f: twochildren,
        s: "twochildren",
    },
    Test {
        f: forkfork,
        s: "forkfork",
    },
    Test {
        f: forkforkfork,
        s: "forkforkfork",
    },
    Test {
        f: reparent2,
        s: "reparent2",
    },
    Test { f: mem, s: "mem" },
    Test {
        f: sharedfd,
        s: "sharedfd",
    },
    Test {
        f: fourfiles,
        s: "fourfiles",
    },
    Test {
        f: createdelete,
        s: "createdelete",
    },
    Test {
        f: unlinkread,
        s: "unlinkread",
    },
    Test {
        f: linktest,
        s: "linktest",
    },
    Test {
        f: concreate,
        s: "concreate",
    },
    Test {
        f: linkunlink,
        s: "linkunlink",
    },
    Test {
        f: subdir,
        s: "subdir",
    },
    Test {
        f: bigwrite,
        s: "bigwrite",
    },
    Test {
        f: bigfile,
        s: "bigfile",
    },
    Test {
        f: fourteen,
        s: "fourteen",
    },
    Test {
        f: rmdot,
        s: "rmdot",
    },
    Test {
        f: dirfile,
        s: "dirfile",
    },
    Test { f: iref, s: "iref" },
    Test {
        f: forktest,
        s: "forktest",
    },
    Test {
        f: sbrkbasic,
        s: "sbrkbasic",
    },
    Test {
        f: sbrkmuch,
        s: "sbrkmuch",
    },
    Test {
        f: kernmem,
        s: "kernmem",
    },
    Test {
        f: MAXVAplus,
        s: "MAXVAplus",
    },
    Test {
        f: sbrkfail,
        s: "sbrkfail",
    },
    Test {
        f: sbrkarg,
        s: "sbrkarg",
    },
    Test {
        f: validatetest,
        s: "validatetest",
    },
    Test {
        f: bsstest,
        s: "bsstest",
    },
    Test {
        f: bigargtest,
        s: "bigargtest",
    },
    Test {
        f: argptest,
        s: "argptest",
    },
    Test {
        f: stacktest,
        s: "stacktest",
    },
    Test {
        f: nowrite,
        s: "nowrite",
    },
    Test {
        f: pgbug,
        s: "pgbug",
    },
    Test {
        f: sbrkbugs,
        s: "sbrkbugs",
    },
    Test {
        f: sbrklast,
        s: "sbrklast",
    },
    Test {
        f: sbrk8000,
        s: "sbrk8000",
    },
    Test {
        f: badarg,
        s: "badarg",
    },
    Test {
        f: nosys,
        s: "nosys",
    },
    Test {
        f: badmknod,
        s: "badmknod",
    },
    Test {
        f: lazy_alloc,
        s: "lazy_alloc",
    },
    Test {
        f: lazy_unmap,
        s: "lazy_unmap",
    },
    Test {
        f: lazy_copy,
        s: "lazy_copy",
    },
    Test {
        f: lazy_copyinstr,
        s: "lazy_copyinstr",
    },
    Test {
        f: lazy_sbrk,
        s: "lazy_sbrk",
    },
    Test {
        f: partial_write,
        s: "partial_write",
    },
    Test {
        f: unlinkcwd,
        s: "unlinkcwd",
    },
    Test {
        f: truncnofile,
        s: "truncnofile",
    },
    Test {
        f: inode_stress,
        s: "inode_stress",
    },
    Test {
        f: io_counts,
        s: "io_counts",
    },
    Test {
        f: stat_padding,
        s: "stat_padding",
    },
    Test {
        f: shared_file_race,
        s: "shared_file_race",
    },
];

static SLOWTESTS: &[Test] = &[
    Test {
        f: bigdir,
        s: "bigdir",
    },
    Test {
        f: manywrites,
        s: "manywrites",
    },
    Test {
        f: badwrite,
        s: "badwrite",
    },
    Test {
        f: execout,
        s: "execout",
    },
    Test {
        f: diskfull,
        s: "diskfull",
    },
    Test {
        f: outofinodes,
        s: "outofinodes",
    },
];

fn run(f: TestFn, s: &'static str) -> bool {
    print!("test {}: ", s);
    let pid = sys::fork();
    if pid < 0 {
        println!("runtest: fork error");
        sys::exit(1);
    }
    if pid == 0 {
        f(s);
        sys::exit(0);
    }
    let mut xstatus: i32 = 0;
    sys::wait(Some(&mut xstatus));
    if xstatus != 0 {
        println!("FAILED");
    } else {
        println!("OK");
    }
    xstatus == 0
}

fn runtests(tests: &[Test], justone: Option<&str>, continuous: i32) -> i32 {
    let mut ntests = 0;
    for t in tests {
        if justone.is_none() || Some(t.s) == justone {
            ntests += 1;
            if !run(t.f, t.s) && continuous != 2 {
                println!("SOME TESTS FAILED");
                return -1;
            }
        }
    }
    ntests
}

// Use sbrk() to count how many free physical memory pages there are.
fn countfree() -> i32 {
    let mut n = 0;
    let sz0 = sys::sbrk(0) as usize;
    loop {
        let a = sys::sbrk(PGSIZE as i32);
        if sbrk_error(a) {
            break;
        }
        n += 1;
    }
    let cur = sys::sbrk(0) as usize;
    sys::sbrk(-((cur - sz0) as i32));
    n
}

fn drivetests(quick: bool, continuous: i32, justone: Option<&str>) -> i32 {
    loop {
        println!("usertests starting");
        let free0 = countfree();
        let mut ntests = 0;

        let n = runtests(QUICKTESTS, justone, continuous);
        if n < 0 {
            if continuous != 2 {
                return 1;
            }
        } else {
            ntests += n;
        }

        if !quick {
            if justone.is_none() {
                println!("usertests slow tests starting");
            }
            let n = runtests(SLOWTESTS, justone, continuous);
            if n < 0 {
                if continuous != 2 {
                    return 1;
                }
            } else {
                ntests += n;
            }
        }

        let free1 = countfree();
        if free1 < free0 {
            println!(
                "FAILED -- lost some free pages {} (out of {})",
                free1, free0
            );
            if continuous != 2 {
                return 1;
            }
        }
        if justone.is_some() && ntests == 0 {
            println!("NO TESTS EXECUTED");
            return 1;
        }
        if continuous == 0 {
            break;
        }
    }
    0
}

fn main(args: &[String]) -> i32 {
    let mut continuous = 0;
    let mut quick = false;
    let mut justone: Option<&str> = None;

    if args.len() == 2 && args[1] == "-q" {
        quick = true;
    } else if args.len() == 2 && args[1] == "-c" {
        continuous = 1;
    } else if args.len() == 2 && args[1] == "-C" {
        continuous = 2;
    } else if args.len() == 2 && !args[1].starts_with('-') {
        justone = Some(args[1].as_str());
    } else if args.len() > 1 {
        println!("Usage: usertests [-c] [-C] [-q] [testname]");
        sys::exit(1);
    }

    if drivetests(quick, continuous, justone) != 0 {
        sys::exit(1);
    }
    println!("ALL TESTS PASSED");
    0
}

xv6user::entry!(main);
