#![no_std]
#![no_main]

use xv6user::{println, String};

// A minimal Rust "hello world" user program
fn main(_args: &[String]) -> i32 {
    println!("Hello from xv6!");
    0
}

xv6user::entry!(main);
