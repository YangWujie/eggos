#![no_std]
#![no_main]

use xv6user::sys;
use xv6user::String;

fn main(args: &[String]) -> i32 {
    for (i, arg) in args.iter().skip(1).enumerate() {
        if i > 0 {
            sys::write(1, b" ");
        }
        sys::write(1, arg.as_bytes());
    }
    sys::write(1, b"\n");
    0
}

xv6user::entry!(main);
