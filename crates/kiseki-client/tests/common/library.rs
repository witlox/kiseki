//! Where the library is, and programs that use it.
#![allow(dead_code)] // Each test file uses a part of it

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// The library of this source, with `features`. Cargo is asked for it: a build of this test links
/// another form of it, and leaves it where only cargo knows.
pub fn library(features: &str) -> PathBuf {
    let out = Command::new(std::env::var_os("CARGO").unwrap_or("cargo".into()))
        .args([
            "build",
            "--locked",
            "-p",
            "kiseki-client",
            "--lib",
            "--features",
            features,
        ])
        .arg("--message-format=json-render-diagnostics")
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .stderr(Stdio::inherit())
        .output()
        .unwrap();
    assert!(out.status.success(), "the library does not build");
    let mut built = None;
    for message in String::from_utf8(out.stdout).unwrap().lines() {
        let message: serde_json::Value = serde_json::from_str(message).unwrap();
        let files = message["filenames"].as_array().into_iter().flatten();
        let files = files.filter_map(|file| file.as_str());
        built = built.or(files
            .map(PathBuf::from)
            .find(|f| f.ends_with("libkiseki_client.so")));
    }
    built.expect("cargo says where it is")
}

pub fn source(name: &str) -> PathBuf {
    let here = Path::new(env!("CARGO_MANIFEST_DIR"));
    here.join("tests/library").join(name)
}

/// The header's directory.
pub const INCLUDE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/include");

/// Compiles `source` into `program`, strictly, and links it with the library. To be run.
pub fn compiled(source: &Path, program: &Path, compiler: &str, standard: &str) -> Command {
    let library = library("ffi");
    let out = Command::new(compiler)
        .args([standard, "-Wall", "-Wextra", "-Werror", "-pedantic"])
        .args(["-I", INCLUDE])
        .args([source, &library])
        .args(["-pthread", "-o"])
        .arg(program)
        .output()
        .expect("a compiler");
    let why = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{why}");
    let mut run = Command::new(program);
    run.env("LD_LIBRARY_PATH", library.parent().unwrap());
    run
}
