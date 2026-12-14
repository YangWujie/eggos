#![no_std]
#![no_main]

use xv6user::sys;
use xv6user::{println, vec, String, O_CREATE, O_RDWR};

// Stress xv6's logging system by having several processes write concurrently
// to their own file (e.g., logstress f1 f2 f3 f4).
const N: usize = 250;
const SZ: usize = 2000;

fn main(args: &[String]) -> i32 {
    for i in 1..args.len() {
        let pid = sys::fork();
        if pid < 0 {
            println!("{}: fork failed", args[0]);
            sys::exit(1);
        }
        if pid == 0 {
            let fd = sys::open(&args[i], O_CREATE | O_RDWR);
            if fd < 0 {
                println!("{}: create {} failed", args[0], args[i]);
                sys::exit(1);
            }
            let buf = vec![b'0' + i as u8; SZ];
            for _ in 0..N {
                let n = sys::write(fd, &buf);
                if n != SZ as i32 {
                    println!("write failed {}", n);
                    sys::exit(1);
                }
            }
            sys::exit(0);
        }
    }

    for _ in 1..args.len() {
        let mut st: i32 = 0;
        sys::wait(Some(&mut st));
        if st != 0 {
            sys::exit(st);
        }
    }
    0
}

xv6user::entry!(main);
