#![no_std]

use core::ptr;
use xv6user::sys;
use xv6user::{println, String, CONSOLE, O_RDWR};

fn main(_args: &[String]) -> i32 {
    if sys::open("console", O_RDWR) < 0 {
        sys::mknod("console", CONSOLE, 0);
        sys::open("console", O_RDWR);
    }
    sys::dup(0); // stdout
    sys::dup(0); // stderr

    loop {
        println!("init: starting sh");
        let pid = sys::fork();
        if pid < 0 {
            println!("init: fork failed");
            sys::exit(1);
        }
        if pid == 0 {
            sys::exec("sh", &["sh"]);
            println!("init: exec sh failed");
            sys::exit(1);
        }

        loop {
            // Returns when the shell exits, or when a parentless process exits.
            let wpid = sys::wait(ptr::null_mut());
            if wpid == pid {
                break;
            } else if wpid < 0 {
                println!("init: wait returned an error");
                sys::exit(1);
            }
        }
    }
}

xv6user::entry!(main);
