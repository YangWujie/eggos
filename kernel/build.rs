//! Generate Rust page-geometry constants from the assembly-visible header.

use std::env;
use std::fs;
use std::path::PathBuf;

fn parse_define(contents: &str, name: &str) -> Option<u64> {
    for line in contents.lines() {
        let line = line.split("//").next()?.trim();
        let Some(rest) = line.strip_prefix("#define") else {
            continue;
        };
        let mut parts = rest.split_whitespace();
        if parts.next() != Some(name) {
            continue;
        }
        return parts.next()?.parse().ok();
    }
    None
}

fn main() {
    println!("cargo:rerun-if-changed=page_consts.h");

    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("manifest dir"));
    let header_path = manifest_dir.join("page_consts.h");
    let header = fs::read_to_string(&header_path).expect("read kernel/page_consts.h");

    let pgsize = parse_define(&header, "PGSIZE").expect("page_consts.h must define PGSIZE");
    let pgshift = parse_define(&header, "PGSHIFT").expect("page_consts.h must define PGSHIFT");
    let ncpu = parse_define(&header, "NCPU").expect("page_consts.h must define NCPU");
    assert_eq!(
        pgsize,
        1u64.checked_shl(pgshift as u32)
            .expect("PGSHIFT out of range"),
        "PGSIZE must equal 1 << PGSHIFT"
    );
    assert!(ncpu > 0, "NCPU must be nonzero");

    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
    let generated = format!(
        "pub(crate) const PGSIZE: u64 = {pgsize};\n\
         pub(crate) const PGSHIFT: u32 = {pgshift};\n\
         pub(crate) const NCPU: usize = {ncpu};\n"
    );
    fs::write(out_dir.join("page_consts.rs"), generated).expect("write generated page constants");
}
