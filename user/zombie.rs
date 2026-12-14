#![no_std]
#![no_main]

use xv6user::sys;
use xv6user::String;

// Create a zombie process that must be reparented at exit.
fn main(_args: &[String]) -> i32 {
    if sys::fork() > 0 {
        sys::pause(5); // Let child exit before parent.
    }
    0
}

xv6user::entry!(main);
