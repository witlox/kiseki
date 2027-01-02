#![allow(clippy::unwrap_used, clippy::expect_used)]
//! The header `include/kiseki_client.h` is written by hand. This asks a C compiler how it sees
//! what crosses the border, and the linker whether the library has every function of it (ADV-PA-5).
//! What the functions do, `tests/c_library.rs` looks at.

use std::collections::BTreeMap;
use std::mem::offset_of;

#[path = "common/library.rs"]
mod library;

use kiseki_client::ffi::{KisekiCacheStats, KisekiOptions, KisekiStat, KisekiStatus};
use library::{compiled, library, INCLUDE};

type Said = BTreeMap<String, usize>;

fn said(text: &str) -> Said {
    let line = |line: &str| {
        let (name, value) = line.split_once(' ').unwrap();
        (name.to_owned(), value.parse().unwrap())
    };
    text.lines().map(line).collect()
}

macro_rules! layout {
    ($said:ident, $type:ident { $($field:ident),* }) => {
        $said.insert(stringify!($type).to_owned(), size_of::<$type>());
        $($said.insert(
            concat!(stringify!($type), ".", stringify!($field)).to_owned(),
            offset_of!($type, $field),
        );)*
    };
}

#[test]
fn c_and_rust_see_the_same() {
    let dir = tempfile::tempdir().unwrap();
    let shim = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("c-abi-shim/abi_check.c");
    let mut run = compiled(&shim, &dir.path().join("abi"), "cc", "-std=c11");
    let out = run.output().unwrap();
    assert!(out.status.success());

    let mut rust = Said::new();
    rust.insert("KisekiStatus".into(), size_of::<KisekiStatus>());
    let statuses = [
        ("KISEKI_OK", KisekiStatus::Ok),
        ("KISEKI_NOT_FOUND", KisekiStatus::NotFound),
        ("KISEKI_PERMISSION", KisekiStatus::PermissionDenied),
        ("KISEKI_IO_ERROR", KisekiStatus::IoError),
        ("KISEKI_INVALID_ARG", KisekiStatus::InvalidArgument),
        ("KISEKI_NOT_CONNECTED", KisekiStatus::NotConnected),
        ("KISEKI_TIMED_OUT", KisekiStatus::TimedOut),
    ];
    for (number, (name, status)) in statuses.into_iter().enumerate() {
        // Programs are compiled with the numbers, so they stay.
        assert_eq!(status as usize, number, "{name}");
        rust.insert(name.into(), number);
    }
    layout!(
        rust,
        KisekiOptions {
            struct_size,
            address,
            ca_file,
            cert_file,
            key_file,
            token_file,
            bucket,
            connections,
            cache_dir,
            cache_mode,
            cache_max_bytes,
            cache_pool_id
        }
    );
    layout!(
        rust,
        KisekiStat {
            struct_size,
            size,
            id,
            version,
            modified_sec,
            modified_nsec,
            kind,
            mode,
            links
        }
    );
    layout!(
        rust,
        KisekiCacheStats {
            l1_hits,
            l2_hits,
            misses,
            bypasses,
            errors,
            l1_bytes,
            l2_bytes,
            meta_hits,
            meta_misses,
            wipes
        }
    );
    assert_eq!(said(&String::from_utf8(out.stdout).unwrap()), rust);
}

/// Every function of the header is in the library, and the library has no other of that name.
#[test]
fn the_library_has_the_functions_of_the_header() {
    let header = std::fs::read_to_string(format!("{INCLUDE}/kiseki_client.h")).unwrap();
    let c = header
        .split("#ifdef __cplusplus\n} /* extern")
        .next()
        .unwrap();
    let mut declared: Vec<_> = c
        .lines()
        .filter(|line| !line.starts_with([' ', '/', '#', '*']))
        .filter_map(|line| line.split_once('(')?.0.rsplit([' ', '*']).next())
        .filter(|name| name.starts_with("kiseki_"))
        .collect();
    let out = std::process::Command::new("nm")
        .args(["-D", "--defined-only", "--format=just-symbols"])
        .arg(library("ffi"))
        .output()
        .expect("nm");
    let exported = String::from_utf8(out.stdout).unwrap();
    let checks = |name: &&str| !name.starts_with("kiseki_ffi_");
    let of_ours = |name: &&str| name.starts_with("kiseki_");
    let mut exported: Vec<_> = exported.lines().filter(of_ours).filter(checks).collect();
    declared.sort_unstable();
    exported.sort_unstable();
    assert!(declared.len() > 20, "{declared:?}");
    assert_eq!(declared, exported);
}
