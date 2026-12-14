#![no_std]

use xv6user::sys;
use xv6user::{println, String, O_RDONLY};

fn wc(fd: i32, name: &str) {
    let mut buf = [0u8; 512];
    let (mut l, mut w, mut c) = (0i32, 0i32, 0i32);
    let mut inword = false;
    loop {
        let n = sys::read(fd, &mut buf);
        if n < 0 {
            println!("wc: read error");
            sys::exit(1);
        }
        if n == 0 {
            break;
        }
        for &ch in &buf[..n as usize] {
            c += 1;
            if ch == b'\n' {
                l += 1;
            }
            if ch == b' '
                || ch == b'\r'
                || ch == b'\t'
                || ch == b'\n'
                || ch == 0x0b
                || ch == 0
            {
                inword = false;
            } else if !inword {
                w += 1;
                inword = true;
            }
        }
    }
    println!("{} {} {} {}", l, w, c, name);
}

fn main(args: &[String]) -> i32 {
    if args.len() <= 1 {
        wc(0, "");
        sys::exit(0);
    }
    for name in &args[1..] {
        let fd = sys::open(name, O_RDONLY);
        if fd < 0 {
            println!("wc: cannot open {}", name);
            sys::exit(1);
        }
        wc(fd, name);
        sys::close(fd);
    }
    0
}

xv6user::entry!(main);
