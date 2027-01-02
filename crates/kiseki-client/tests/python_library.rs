#![allow(clippy::unwrap_used, clippy::expect_used)]
//! A program in Python that reads and writes with the library, over TLS to a node in this process.
//! This test is not linked with the library, so it needs no Python to be built.

use std::process::Command;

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
use library::{library, source};

#[test]
#[ignore = "slow: builds the Python library, and waits 30 s for a node that is gone"]
fn a_program_in_python_reads_and_writes() {
    let mut door = Door::new();
    let module = door.dir.path().join("kiseki.so");
    std::fs::copy(library("python"), module).unwrap();
    let mut program = Command::new("python3");
    program
        .env("PYTHONPATH", door.dir.path())
        .args(["-W", "error"])
        .arg(source("files.py"));
    assert_eq!(door.run(&mut program), "done\n");
}
