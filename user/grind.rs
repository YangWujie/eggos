#![no_std]

//! Run random system calls in parallel forever (port of grind.c).

use core::ptr;
use xv6user::sys;
use xv6user::{eprintln, println, vec, Stat, String, O_CREATE, O_RDWR};

fn do_rand(ctx: &mut u64) -> i32 {
    // x = (7^5 * x) mod (2^31 - 1), Park & Miller.
    let mut x: i64 = ((*ctx % 0x7ffffffe) as i64) + 1;
    let hi = x / 127773;
    let lo = x % 127773;
    x = 16807 * lo - 2836 * hi;
    if x < 0 {
        x += 0x7fffffff;
    }
    x -= 1;
    *ctx = x as u64;
    x as i32
}

fn go(which_child: i32, mut seed: u64) -> ! {
    let mut fd: i32 = -1;
    let mut buf = vec![0u8; 999];
    let break0 = sys::sbrk(0) as usize;
    let mut iters: u64 = 0;

    sys::mkdir("grindir");
    if sys::chdir("grindir") != 0 {
        println!("grind: chdir grindir failed");
        sys::exit(1);
    }
    sys::chdir("/");

    loop {
        iters += 1;
        if iters % 500 == 0 {
            sys::write(1, if which_child != 0 { b"B" } else { b"A" });
        }

        let what = do_rand(&mut seed) % 23;
        if what == 1 {
            sys::close(sys::open("grindir/../a", O_CREATE | O_RDWR));
        } else if what == 2 {
            sys::close(sys::open("grindir/../grindir/../b", O_CREATE | O_RDWR));
        } else if what == 3 {
            sys::unlink("grindir/../a");
        } else if what == 4 {
            if sys::chdir("grindir") != 0 {
                println!("grind: chdir grindir failed");
                sys::exit(1);
            }
            sys::unlink("../b");
            sys::chdir("/");
        } else if what == 5 {
            sys::close(fd);
            fd = sys::open("/grindir/../a", O_CREATE | O_RDWR);
        } else if what == 6 {
            sys::close(fd);
            fd = sys::open("/./grindir/./../b", O_CREATE | O_RDWR);
        } else if what == 7 {
            sys::write(fd, &buf);
        } else if what == 8 {
            sys::read(fd, &mut buf);
        } else if what == 9 {
            sys::mkdir("grindir/../a");
            sys::close(sys::open("a/../a/./a", O_CREATE | O_RDWR));
            sys::unlink("a/a");
        } else if what == 10 {
            sys::mkdir("/../b");
            sys::close(sys::open("grindir/../b/b", O_CREATE | O_RDWR));
            sys::unlink("b/b");
        } else if what == 11 {
            sys::unlink("b");
            sys::link("../grindir/./../a", "../b");
        } else if what == 12 {
            sys::unlink("../grindir/../a");
            sys::link(".././b", "/grindir/../a");
        } else if what == 13 {
            let pid = sys::fork();
            if pid == 0 {
                sys::exit(0);
            } else if pid < 0 {
                println!("grind: fork failed");
                sys::exit(1);
            }
            sys::wait(ptr::null_mut());
        } else if what == 14 {
            let pid = sys::fork();
            if pid == 0 {
                sys::fork();
                sys::fork();
                sys::exit(0);
            } else if pid < 0 {
                println!("grind: fork failed");
                sys::exit(1);
            }
            sys::wait(ptr::null_mut());
        } else if what == 15 {
            sys::sbrk(6011);
        } else if what == 16 {
            let cur = sys::sbrk(0) as usize;
            if cur > break0 {
                sys::sbrk(-((cur - break0) as i32));
            }
        } else if what == 17 {
            let pid = sys::fork();
            if pid == 0 {
                sys::close(sys::open("a", O_CREATE | O_RDWR));
                sys::exit(0);
            } else if pid < 0 {
                println!("grind: fork failed");
                sys::exit(1);
            }
            if sys::chdir("../grindir/..") != 0 {
                println!("grind: chdir failed");
                sys::exit(1);
            }
            sys::kill(pid);
            sys::wait(ptr::null_mut());
        } else if what == 18 {
            let pid = sys::fork();
            if pid == 0 {
                sys::kill(sys::getpid());
                sys::exit(0);
            } else if pid < 0 {
                println!("grind: fork failed");
                sys::exit(1);
            }
            sys::wait(ptr::null_mut());
        } else if what == 19 {
            let mut fds = [0i32; 2];
            if sys::pipe(fds.as_mut_ptr()) < 0 {
                println!("grind: pipe failed");
                sys::exit(1);
            }
            let pid = sys::fork();
            if pid == 0 {
                sys::fork();
                sys::fork();
                if sys::write(fds[1], b"x") != 1 {
                    println!("grind: pipe write failed");
                }
                let mut c = 0u8;
                if sys::read(fds[0], core::slice::from_mut(&mut c)) != 1 {
                    println!("grind: pipe read failed");
                }
                sys::exit(0);
            } else if pid < 0 {
                println!("grind: fork failed");
                sys::exit(1);
            }
            sys::close(fds[0]);
            sys::close(fds[1]);
            sys::wait(ptr::null_mut());
        } else if what == 20 {
            let pid = sys::fork();
            if pid == 0 {
                sys::unlink("a");
                sys::mkdir("a");
                sys::chdir("a");
                sys::unlink("../a");
                sys::open("x", O_CREATE | O_RDWR);
                sys::unlink("x");
                sys::exit(0);
            } else if pid < 0 {
                println!("grind: fork failed");
                sys::exit(1);
            }
            sys::wait(ptr::null_mut());
        } else if what == 21 {
            sys::unlink("c");
            // Should always succeed: there must be free i-nodes, fds, blocks.
            let fd1 = sys::open("c", O_CREATE | O_RDWR);
            if fd1 < 0 {
                println!("grind: create c failed");
                sys::exit(1);
            }
            if sys::write(fd1, b"x") != 1 {
                println!("grind: write c failed");
                sys::exit(1);
            }
            let mut st = Stat::default();
            if sys::fstat(fd1, &mut st) != 0 {
                println!("grind: fstat failed");
                sys::exit(1);
            }
            if st.size != 1 {
                println!("grind: fstat reports wrong size {}", st.size as i32);
                sys::exit(1);
            }
            if st.ino > 200 {
                println!("grind: fstat reports crazy i-number {}", st.ino);
                sys::exit(1);
            }
            sys::close(fd1);
            sys::unlink("c");
        } else if what == 22 {
            // echo hi | cat
            let mut aa = [0i32; 2];
            let mut bb = [0i32; 2];
            if sys::pipe(aa.as_mut_ptr()) < 0 {
                eprintln!("grind: pipe failed");
                sys::exit(1);
            }
            if sys::pipe(bb.as_mut_ptr()) < 0 {
                eprintln!("grind: pipe failed");
                sys::exit(1);
            }

            let pid1 = sys::fork();
            if pid1 == 0 {
                sys::close(bb[0]);
                sys::close(bb[1]);
                sys::close(aa[0]);
                sys::close(1);
                if sys::dup(aa[1]) != 1 {
                    eprintln!("grind: dup failed");
                    sys::exit(1);
                }
                sys::close(aa[1]);
                sys::exec("grindir/../echo", &["echo", "hi"]);
                eprintln!("grind: echo: not found");
                sys::exit(2);
            } else if pid1 < 0 {
                eprintln!("grind: fork failed");
                sys::exit(3);
            }

            let pid2 = sys::fork();
            if pid2 == 0 {
                sys::close(aa[1]);
                sys::close(bb[0]);
                sys::close(0);
                if sys::dup(aa[0]) != 0 {
                    eprintln!("grind: dup failed");
                    sys::exit(4);
                }
                sys::close(aa[0]);
                sys::close(1);
                if sys::dup(bb[1]) != 1 {
                    eprintln!("grind: dup failed");
                    sys::exit(5);
                }
                sys::close(bb[1]);
                sys::exec("/cat", &["cat"]);
                eprintln!("grind: cat: not found");
                sys::exit(6);
            } else if pid2 < 0 {
                eprintln!("grind: fork failed");
                sys::exit(7);
            }

            sys::close(aa[0]);
            sys::close(aa[1]);
            sys::close(bb[1]);
            let mut got = [0u8; 4];
            sys::read(bb[0], &mut got[0..1]);
            sys::read(bb[0], &mut got[1..2]);
            sys::read(bb[0], &mut got[2..3]);
            sys::close(bb[0]);

            let mut st1: i32 = 0;
            let mut st2: i32 = 0;
            sys::wait(&mut st1);
            sys::wait(&mut st2);
            if st1 != 0 || st2 != 0 || &got[..3] != b"hi\n" {
                let text = core::str::from_utf8(&got[..3]).unwrap_or("");
                println!("grind: exec pipeline failed {} {} \"{}\"", st1, st2, text);
                sys::exit(1);
            }
        }
    }
}

fn iter(seed: u64) -> ! {
    sys::unlink("a");
    sys::unlink("b");

    let pid1 = sys::fork();
    if pid1 < 0 {
        println!("grind: fork failed");
        sys::exit(1);
    }
    if pid1 == 0 {
        go(0, seed ^ 31);
    }

    let pid2 = sys::fork();
    if pid2 < 0 {
        println!("grind: fork failed");
        sys::exit(1);
    }
    if pid2 == 0 {
        go(1, seed ^ 7177);
    }

    let mut st1: i32 = -1;
    sys::wait(&mut st1);
    if st1 != 0 {
        sys::kill(pid1);
        sys::kill(pid2);
    }
    let mut st2: i32 = -1;
    sys::wait(&mut st2);

    sys::exit(0);
}

fn main(_args: &[String]) -> i32 {
    let mut seed: u64 = 1;
    loop {
        let pid = sys::fork();
        if pid == 0 {
            iter(seed);
        }
        if pid > 0 {
            sys::wait(ptr::null_mut());
        }
        sys::pause(20);
        seed += 1;
    }
}

xv6user::entry!(main);
