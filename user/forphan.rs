#![no_std]
#![no_main]

use xv6user::sys;
use xv6user::{eprintln, println, Stat, String, O_CREATE, O_RDONLY, O_WRONLY};

// Create an orphaned file and check if test-xv6.py recovers it.
fn main(args: &[String]) -> i32 {
    let s = &args[0];

    let fd = sys::open("file0", O_CREATE | O_WRONLY);
    if fd < 0 {
        eprintln!("{}: open failed", s);
        sys::exit(1);
    }
    let mut st = Stat::default();
    if sys::fstat(fd, &mut st) < 0 {
        eprintln!("{}: stat failed", s);
        sys::exit(1);
    }
    if sys::unlink("file0") < 0 {
        eprintln!("{}: unlink failed", s);
        sys::exit(1);
    }
    if sys::open("file0", O_RDONLY) != -1 {
        eprintln!("{}: open unexpectedly succeeded", s);
        sys::exit(1);
    }
    println!("wait for kill and reclaim {}", st.ino);

    // Sit around until killed.
    loop {
        sys::pause(1000);
    }
}

xv6user::entry!(main);
