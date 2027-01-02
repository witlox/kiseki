#![allow(clippy::unwrap_used, clippy::expect_used)]
//! Programs in C and C++ that read and write with the library, over TLS to a node in this process.

#[path = "common/door.rs"]
mod door;
#[path = "../../kiseki-gateway/tests/common/hydrate.rs"]
#[allow(dead_code)] // The rest is for tests whose log is a spy
mod hydrate;
#[path = "common/library.rs"]
mod library;
#[path = "../../kiseki-gateway/tests/common/lists.rs"]
mod lists;

use door::Door;
use library::{compiled, source};

/// Of a file: written and read back, over its end, by several threads, after a fork, without the
/// right, by another tenant, and what is lost when the node goes away.
#[test]
fn a_program_in_c_reads_and_writes() {
    let mut door = Door::new();
    let at = door.dir.path().join("program");
    let mut program = compiled(&source("files.c"), &at, "cc", "-std=gnu11");
    assert_eq!(door.run(&mut program), "done\n");
}

#[test]
fn a_program_in_cpp_reads_and_writes() {
    let mut door = Door::new();
    let at = door.dir.path().join("program");
    let mut program = compiled(&source("files.cpp"), &at, "c++", "-std=c++11");
    assert_eq!(door.run(&mut program), "done\n");
}
