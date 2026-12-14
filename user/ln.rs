#![no_std]
#![no_main]

use xv6user::sys;
use xv6user::{eprintln, String};

fn main(args: &[String]) -> i32 {
    if args.len() != 3 {
        eprintln!("Usage: ln old new");
        sys::exit(1);
    }
    if sys::link(&args[1], &args[2]) < 0 {
        eprintln!("link {} {}: failed", args[1], args[2]);
    }
    0
}

xv6user::entry!(main);
