#![no_std]

use core::ptr;
use xv6user::sys;
use xv6user::String;

// Test that fork fails gracefully.
// Tiny executable so that the limit can be filling the proc table.

const N: i32 = 1000;

fn pr(s: &str) {
    sys::write(1, s.as_bytes());
}

fn main(_args: &[String]) -> i32 {
    pr("fork test\n");

    let mut n = 0i32;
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

    if n == N {
        pr("fork claimed to work N times!\n");
        sys::exit(1);
    }

    while n > 0 {
        if sys::wait(ptr::null_mut()) < 0 {
            pr("wait stopped early\n");
            sys::exit(1);
        }
        n -= 1;
    }

    if sys::wait(ptr::null_mut()) != -1 {
        pr("wait got too many\n");
        sys::exit(1);
    }

    pr("fork test OK\n");
    0
}

xv6user::entry!(main);
