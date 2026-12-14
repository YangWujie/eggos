#![no_std]
#![no_main]

use xv6user::sys;
use xv6user::{atoi_str, eprintln, String};

fn main(args: &[String]) -> i32 {
    if args.len() < 2 {
        eprintln!("usage: kill pid...");
        sys::exit(1);
    }
    for s in &args[1..] {
        sys::kill(atoi_str(s));
    }
    0
}

xv6user::entry!(main);
