#![no_std]

use core::ptr;
use xv6user::sys;
use xv6user::{println, String, O_CREATE, O_RDWR, O_RDONLY};

fn main(_args: &[String]) -> i32 {
    println!("stressfs starting");

    let mut data = [b'a'; 512];
    let mut i = 0i32;
    while i < 4 {
        if sys::fork() > 0 {
            break;
        }
        i += 1;
    }

    println!("write {}", i);

    let mut path = *b"stressfs0\0";
    path[8] = b'0' + i as u8;
    let fd = sys::open_bytes(&path, O_CREATE | O_RDWR);
    for _ in 0..20 {
        sys::write(fd, &data);
    }
    sys::close(fd);

    println!("read");

    let fd = sys::open_bytes(&path, O_RDONLY);
    for _ in 0..20 {
        sys::read(fd, &mut data);
    }
    sys::close(fd);

    sys::wait(ptr::null_mut());
    0
}

xv6user::entry!(main);
