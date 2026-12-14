#![no_std]
#![no_main]

use xv6user::sys;
use xv6user::{eprintln, vec, String, O_RDONLY};

// Simple grep.  Only supports ^ . * $ operators.

fn matchhere(re: &[u8], text: &[u8]) -> bool {
    if re.is_empty() {
        return true;
    }
    if re.len() >= 2 && re[1] == b'*' {
        return matchstar(re[0], &re[2..], text);
    }
    if re == b"$" {
        return text.is_empty();
    }
    if !text.is_empty() && (re[0] == b'.' || re[0] == text[0]) {
        return matchhere(&re[1..], &text[1..]);
    }
    false
}

// matchstar: search for c*re at beginning of text.
fn matchstar(c: u8, re: &[u8], text: &[u8]) -> bool {
    let mut t = text;
    loop {
        if matchhere(re, t) {
            return true;
        }
        if t.is_empty() {
            return false;
        }
        let ch = t[0];
        t = &t[1..];
        if !(ch == c || c == b'.') {
            return false;
        }
    }
}

fn match_re(re: &[u8], text: &[u8]) -> bool {
    if !re.is_empty() && re[0] == b'^' {
        return matchhere(&re[1..], text);
    }
    // Must look at the empty string too.
    let mut i = 0usize;
    loop {
        if matchhere(re, &text[i..]) {
            return true;
        }
        if i == text.len() {
            return false;
        }
        i += 1;
    }
}

fn grep(pattern: &[u8], fd: i32) {
    let mut buf = vec![0u8; 1024];
    let mut m = 0usize;
    loop {
        let n = sys::read(fd, &mut buf[m..]);
        if n <= 0 {
            break;
        }
        m += n as usize;

        let mut start = 0usize;
        while let Some(rel) = buf[start..m].iter().position(|&c| c == b'\n') {
            let nl = start + rel;
            if match_re(pattern, &buf[start..nl]) {
                sys::write(1, &buf[start..=nl]);
            }
            start = nl + 1;
        }
        if start > 0 {
            buf.copy_within(start..m, 0);
            m -= start;
        }
    }
}

fn main(args: &[String]) -> i32 {
    if args.len() <= 1 {
        eprintln!("usage: grep pattern [file ...]");
        sys::exit(1);
    }
    let pattern = args[1].as_bytes();

    if args.len() <= 2 {
        grep(pattern, 0);
        sys::exit(0);
    }

    for name in &args[2..] {
        let fd = sys::open(name, O_RDONLY);
        if fd < 0 {
            eprintln!("grep: cannot open {}", name);
            sys::exit(1);
        }
        grep(pattern, fd);
        sys::close(fd);
    }
    0
}

xv6user::entry!(main);
