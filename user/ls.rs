#![no_std]
#![no_main]

use xv6user::sys;
use xv6user::{eprintln, format, println, Stat, String, DIRSIZ, O_RDONLY, T_DEVICE, T_DIR, T_FILE};

fn fmtname(path: &str) -> String {
    let p = match path.rfind('/') {
        Some(i) => &path[i + 1..],
        None => path,
    };

    // Return blank-padded name.
    if p.len() >= DIRSIZ {
        return String::from(p);
    }
    let mut s = String::with_capacity(DIRSIZ);
    s.push_str(p);
    while s.len() < DIRSIZ {
        s.push(' ');
    }
    s
}

fn ls(path: &str) {
    let fd = sys::open(path, O_RDONLY);
    if fd < 0 {
        eprintln!("ls: cannot open {}", path);
        return;
    }

    let mut st = Stat::default();
    if sys::fstat(fd, &mut st) < 0 {
        eprintln!("ls: cannot stat {}", path);
        sys::close(fd);
        return;
    }

    match st.kind {
        T_DEVICE | T_FILE => {
            println!(
                "{} {} {} {}",
                fmtname(path),
                st.kind,
                st.ino,
                st.size as i32
            );
        }
        T_DIR => {
            let mut de = [0u8; 16];
            while sys::read(fd, &mut de) == 16 {
                let inum = u16::from_ne_bytes([de[0], de[1]]);
                if inum == 0 {
                    continue;
                }
                let mut end = 2usize;
                while end < 16 && de[end] != 0 {
                    end += 1;
                }
                let name = core::str::from_utf8(&de[2..end]).unwrap_or("");
                let full = format!("{}/{}", path, name);

                let mut st2 = Stat::default();
                if sys::stat(&full, &mut st2) < 0 {
                    println!("ls: cannot stat {}", full);
                    continue;
                }
                println!(
                    "{} {} {} {}",
                    fmtname(&full),
                    st2.kind,
                    st2.ino,
                    st2.size as i32
                );
            }
        }
        _ => {}
    }
    sys::close(fd);
}

fn main(args: &[String]) -> i32 {
    if args.len() < 2 {
        ls(".");
        sys::exit(0);
    }
    for path in &args[1..] {
        ls(path);
    }
    0
}

xv6user::entry!(main);
