#![no_std]

//! The xv6 shell, ported to Rust.

use core::ptr;
use xv6user::sys;
use xv6user::{eprintln, Box, String, Vec};
use xv6user::{O_CREATE, O_RDONLY, O_RDWR, O_TRUNC, O_WRONLY};

const MAXARGS: usize = 10;

#[derive(Clone, Copy)]
struct Span {
    start: usize,
    end: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TokenKind {
    Eof,
    Word,
    Less,
    Greater,
    Append,
    Pipe,
    Amp,
    Semi,
    LParen,
    RParen,
}

struct Token {
    kind: TokenKind,
    span: Span,
}

struct Redirection {
    file: Span,
    mode: i32,
    fd: i32,
}

enum Cmd {
    Exec {
        argv: Vec<Span>,
    },
    Redir {
        cmd: Box<Cmd>,
        file: Span,
        mode: i32,
        fd: i32,
    },
    Pipe {
        left: Box<Cmd>,
        right: Box<Cmd>,
    },
    List {
        left: Box<Cmd>,
        right: Box<Cmd>,
    },
    Back {
        cmd: Box<Cmd>,
    },
}

fn is_ws(c: u8) -> bool {
    matches!(c, b' ' | b'\t' | b'\r' | b'\n' | 0x0b)
}

fn is_sym(c: u8) -> bool {
    matches!(c, b'<' | b'|' | b'>' | b'&' | b';' | b'(' | b')')
}

fn cstr_len(buf: &[u8]) -> usize {
    let mut i = 0;
    while i < buf.len() && buf[i] != 0 {
        i += 1;
    }
    i
}

fn panic(s: &str) -> ! {
    eprintln!("{}", s);
    sys::exit(1)
}

fn fork1() -> i32 {
    let pid = sys::fork();
    if pid == -1 {
        panic("fork");
    }
    pid
}

// ---------------------------------------------------------------------------
// Parsing
// ---------------------------------------------------------------------------

struct Parser<'a> {
    buf: &'a [u8],
    pos: usize,
    end: usize,
}

impl<'a> Parser<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self {
            buf,
            pos: 0,
            end: cstr_len(buf),
        }
    }

    fn current(&self) -> u8 {
        if self.pos < self.end {
            self.buf[self.pos]
        } else {
            0
        }
    }

    fn skip_ws(&mut self) {
        while self.pos < self.end && is_ws(self.buf[self.pos]) {
            self.pos += 1;
        }
    }

    fn peek(&mut self, tokens: &[u8]) -> bool {
        self.skip_ws();
        let c = self.current();
        c != 0 && tokens.contains(&c)
    }

    fn next_token(&mut self) -> Token {
        self.skip_ws();
        let start = self.pos;

        let kind = match self.current() {
            0 => TokenKind::Eof,
            b'|' => {
                self.pos += 1;
                TokenKind::Pipe
            }
            b'(' => {
                self.pos += 1;
                TokenKind::LParen
            }
            b')' => {
                self.pos += 1;
                TokenKind::RParen
            }
            b';' => {
                self.pos += 1;
                TokenKind::Semi
            }
            b'&' => {
                self.pos += 1;
                TokenKind::Amp
            }
            b'<' => {
                self.pos += 1;
                TokenKind::Less
            }
            b'>' => {
                self.pos += 1;
                if self.pos < self.end && self.buf[self.pos] == b'>' {
                    self.pos += 1;
                    TokenKind::Append
                } else {
                    TokenKind::Greater
                }
            }
            _ => {
                while self.pos < self.end
                    && !is_ws(self.buf[self.pos])
                    && !is_sym(self.buf[self.pos])
                {
                    self.pos += 1;
                }
                TokenKind::Word
            }
        };

        let stop = self.pos;
        self.skip_ws();
        Token {
            kind,
            span: Span { start, end: stop },
        }
    }

    fn parse_line(&mut self) -> Cmd {
        let mut cmd = self.parse_pipe();
        while self.peek(b"&") {
            self.next_token();
            cmd = Cmd::Back { cmd: Box::new(cmd) };
        }
        if self.peek(b";") {
            self.next_token();
            let right = self.parse_line();
            cmd = Cmd::List {
                left: Box::new(cmd),
                right: Box::new(right),
            };
        }
        cmd
    }

    fn parse_pipe(&mut self) -> Cmd {
        let cmd = self.parse_exec();
        if self.peek(b"|") {
            self.next_token();
            let right = self.parse_pipe();
            Cmd::Pipe {
                left: Box::new(cmd),
                right: Box::new(right),
            }
        } else {
            cmd
        }
    }

    fn parse_redirs(&mut self, redirs: &mut Vec<Redirection>) {
        while self.peek(b"<>") {
            let op = self.next_token().kind;
            let file = self.next_token();
            if file.kind != TokenKind::Word {
                panic("missing file for redirection");
            }
            let (mode, fd) = match op {
                TokenKind::Less => (O_RDONLY, 0),
                TokenKind::Greater => (O_WRONLY | O_CREATE | O_TRUNC, 1),
                TokenKind::Append => (O_WRONLY | O_CREATE, 1),
                _ => (O_RDONLY, 0),
            };
            redirs.push(Redirection {
                file: file.span,
                mode,
                fd,
            });
        }
    }

    fn parse_block(&mut self) -> Cmd {
        if !self.peek(b"(") {
            panic("parseblock");
        }
        self.next_token();
        let cmd = self.parse_line();
        if !self.peek(b")") {
            panic("syntax - missing )");
        }
        self.next_token();
        let mut redirs = Vec::new();
        self.parse_redirs(&mut redirs);
        apply_redirs(cmd, redirs)
    }

    fn parse_exec(&mut self) -> Cmd {
        if self.peek(b"(") {
            return self.parse_block();
        }

        let mut redirs = Vec::new();
        self.parse_redirs(&mut redirs);

        let mut argv: Vec<Span> = Vec::new();
        while !self.peek(b"|)&;") {
            let token = self.next_token();
            match token.kind {
                TokenKind::Eof => break,
                TokenKind::Word => {}
                _ => panic("syntax"),
            }
            argv.push(token.span);
            if argv.len() >= MAXARGS {
                panic("too many args");
            }
            self.parse_redirs(&mut redirs);
        }

        apply_redirs(Cmd::Exec { argv }, redirs)
    }
}

fn apply_redirs(mut cmd: Cmd, redirs: Vec<Redirection>) -> Cmd {
    for redir in redirs {
        cmd = Cmd::Redir {
            cmd: Box::new(cmd),
            file: redir.file,
            mode: redir.mode,
            fd: redir.fd,
        };
    }
    cmd
}

fn nulterminate(cmd: &mut Cmd, buf: &mut [u8]) {
    match cmd {
        Cmd::Exec { argv } => {
            for span in argv.iter() {
                if span.end < buf.len() {
                    buf[span.end] = 0;
                }
            }
        }
        Cmd::Redir { cmd, file, .. } => {
            nulterminate(cmd, buf);
            if file.end < buf.len() {
                buf[file.end] = 0;
            }
        }
        Cmd::Pipe { left, right } | Cmd::List { left, right } => {
            nulterminate(left, buf);
            nulterminate(right, buf);
        }
        Cmd::Back { cmd } => nulterminate(cmd, buf),
    }
}

fn parse_command(buf: &mut [u8]) -> Cmd {
    let (mut cmd, leftover) = {
        let mut parser = Parser::new(buf);
        let cmd = parser.parse_line();
        parser.skip_ws();
        let leftover = if parser.pos != parser.end {
            Some((parser.pos, parser.end))
        } else {
            None
        };
        (cmd, leftover)
    };

    if let Some((start, end)) = leftover {
        let rest = core::str::from_utf8(&buf[start..end]).unwrap_or("");
        eprintln!("leftovers: {}", rest);
        panic("syntax");
    }

    nulterminate(&mut cmd, buf);
    cmd
}

// ---------------------------------------------------------------------------
// Execution
// ---------------------------------------------------------------------------

fn runcmd(cmd: &Cmd, buf: &[u8]) -> ! {
    match cmd {
        Cmd::Exec { argv } => {
            if argv.is_empty() {
                sys::exit(1);
            }
            let mut ptrs: Vec<*const u8> =
                argv.iter().map(|span| buf[span.start..].as_ptr()).collect();
            ptrs.push(ptr::null());
            let path = buf[argv[0].start..].as_ptr();
            unsafe { sys::exec_raw(path, ptrs.as_ptr()) };
            let name = core::str::from_utf8(&buf[argv[0].start..argv[0].end]).unwrap_or("");
            eprintln!("exec {} failed", name);
            sys::exit(0);
        }

        Cmd::Redir {
            cmd,
            file,
            mode,
            fd,
        } => {
            sys::close(*fd);
            if unsafe { sys::open_raw(buf[file.start..].as_ptr(), *mode) } < 0 {
                let name = core::str::from_utf8(&buf[file.start..file.end]).unwrap_or("");
                eprintln!("open {} failed", name);
                sys::exit(1);
            }
            runcmd(cmd, buf)
        }

        Cmd::List { left, right } => {
            if fork1() == 0 {
                runcmd(left, buf);
            }
            sys::wait(ptr::null_mut());
            runcmd(right, buf)
        }

        Cmd::Pipe { left, right } => {
            let mut p = [0i32; 2];
            if sys::pipe(p.as_mut_ptr()) < 0 {
                panic("pipe");
            }
            if fork1() == 0 {
                sys::close(1);
                sys::dup(p[1]);
                sys::close(p[0]);
                sys::close(p[1]);
                runcmd(left, buf);
            }
            if fork1() == 0 {
                sys::close(0);
                sys::dup(p[0]);
                sys::close(p[0]);
                sys::close(p[1]);
                runcmd(right, buf);
            }
            sys::close(p[0]);
            sys::close(p[1]);
            sys::wait(ptr::null_mut());
            sys::wait(ptr::null_mut());
            sys::exit(0);
        }

        Cmd::Back { cmd } => {
            if fork1() == 0 {
                runcmd(cmd, buf);
            }
            sys::exit(0);
        }
    }
}

// ---------------------------------------------------------------------------
// Main
// ---------------------------------------------------------------------------

fn getcmd(buf: &mut [u8]) -> bool {
    sys::write(2, b"$ ");
    for b in buf.iter_mut() {
        *b = 0;
    }
    let mut i = 0usize;
    while i + 1 < buf.len() {
        let mut c: u8 = 0;
        let cc = sys::sys_read(0, &mut c, 1);
        if cc < 1 {
            break;
        }
        buf[i] = c;
        i += 1;
        if c == b'\n' || c == b'\r' {
            break;
        }
    }
    buf[0] != 0
}

fn main(_args: &[String]) -> i32 {
    let mut buf = [0u8; 100];

    // Ensure that three file descriptors are open.
    loop {
        let fd = sys::open("console", O_RDWR);
        if fd < 0 {
            break;
        }
        if fd >= 3 {
            sys::close(fd);
            break;
        }
    }

    // Read and run input commands.
    while getcmd(&mut buf) {
        let mut i = 0usize;
        while buf[i] == b' ' || buf[i] == b'\t' {
            i += 1;
        }
        if buf[i] == b'\n' {
            continue; // blank command
        }

        if buf[i] == b'c' && buf[i + 1] == b'd' && buf[i + 2] == b' ' {
            // chdir must be called by the parent, not the child.
            let len = cstr_len(&buf[i..]);
            if len > 0 {
                buf[i + len - 1] = 0; // chop newline
            }
            let plen = cstr_len(&buf[i + 3..]);
            let path = &buf[i + 3..i + 3 + plen];
            if unsafe { sys::chdir_raw(path.as_ptr()) } < 0 {
                let s = core::str::from_utf8(path).unwrap_or("");
                eprintln!("cannot cd {}", s);
            }
        } else {
            if fork1() == 0 {
                let cmd = parse_command(&mut buf);
                runcmd(&cmd, &buf);
            }
            sys::wait(ptr::null_mut());
        }
    }
    0
}

xv6user::entry!(main);
