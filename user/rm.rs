#![no_std]
#![no_main]

use xv6user::sys;
use xv6user::{eprintln, String};

fn main(args: &[String]) -> i32 {
    if args.len() < 2 {
        eprintln!("Usage: rm files...");
        sys::exit(1);
    }
    for name in &args[1..] {
        if sys::unlink(name) < 0 {
            eprintln!("rm: {} failed to delete", name);
            break;
        }
    }
    0
}

xv6user::entry!(main);
