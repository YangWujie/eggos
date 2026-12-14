#![no_std]
#![no_main]

use xv6user::sys;
use xv6user::String;

fn main(_args: &[String]) -> i32 {
    sys::sync();
    0
}

xv6user::entry!(main);
