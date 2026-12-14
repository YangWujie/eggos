#![no_std]
#![no_main]

use xv6user::sys;
use xv6user::{println, String};

// Create an orphaned directory and check if test-xv6.py recovers it.
fn main(args: &[String]) -> i32 {
    let s = &args[0];

    if sys::mkdir("dd") != 0 {
        println!("{}: mkdir dd failed", s);
        sys::exit(1);
    }
    if sys::chdir("dd") != 0 {
        println!("{}: chdir dd failed", s);
        sys::exit(1);
    }
    if sys::unlink("../dd") < 0 {
        println!("{}: unlink failed", s);
        sys::exit(1);
    }
    println!("wait for kill and reclaim");

    loop {
        sys::pause(1000);
    }
}

xv6user::entry!(main);
