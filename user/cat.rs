#![no_std]
#![no_main]

use xv6user::sys;
use xv6user::{eprintln, String, O_RDONLY};

fn cat(fd: i32) {
    let mut buf = [0u8; 512];
    loop {
        let n = sys::read(fd, &mut buf);
        if n > 0 {
            let n = n as usize;
            if sys::write(1, &buf[..n]) != n as i32 {
                eprintln!("cat: write error");
                sys::exit(1);
            }
        } else if n < 0 {
            eprintln!("cat: read error");
            sys::exit(1);
        } else {
            break;
        }
    }
}

fn main(args: &[String]) -> i32 {
    if args.len() <= 1 {
        cat(0);
        sys::exit(0);
    }
    for name in &args[1..] {
        let fd = sys::open(name, O_RDONLY);
        if fd < 0 {
            eprintln!("cat: cannot open {}", name);
            sys::exit(1);
        }
        cat(fd);
        sys::close(fd);
    }
    0
}

xv6user::entry!(main);
