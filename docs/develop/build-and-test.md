# Build and Test

For people who change Kiseki, or build it themselves. If you only want to run it, take the
[release](../install/storage-nodes.md) or [try it](../install/try-it.md).

## What you need

| Need | What for | Debian, Ubuntu | Arch |
|---|---|---|---|
| Rust, stable, with `rustfmt` and `clippy` | everything. `rust-toolchain.toml` picks it | [rustup](https://rustup.rs) | `rustup` |
| a C compiler and CMake | the cryptographic library (aws-lc) | `build-essential cmake` | `base-devel cmake` |
| `protoc` | the gRPC definitions | `protobuf-compiler` | `protobuf` |
| libfuse3 with headers | the mount | `libfuse3-dev pkg-config` | `fuse3` |
| `libclang` | the bindings to libfuse3 | `libclang-dev` | `clang` |
| [cargo-nextest](https://nexte.st) | the tests | `cargo install cargo-nextest --locked` | the same |
| `python3` | the checks in `verification/` | `python3` | `python` |
| `bubblewrap` | the proofs only | `bubblewrap` | `bubblewrap` |
| Docker with Compose | the end-to-end tests only | | |

If `libclang` is somewhere unusual, set `LIBCLANG_PATH` to its directory. The `Makefile` finds the common places by itself.
Without it the build script of `kiseki-fuse-sys` fails; to do without the mount, leave its two crates out with
`--exclude kiseki-fuse-sys --exclude kiseki-fuse`.

## Build

```bash
cargo build --release -p kiseki-server --bins                            # kiseki-server, kiseki-admin
cargo build --release -p kiseki-keymanager --bin kiseki-keyserver
cargo build --release -p kiseki-client --features fuse,native,remote-http,remote-nfs --bin kiseki-client
```

The features of `kiseki-client`. None is on by default:

| Feature | Adds |
|---|---|
| `native` | the native API over gRPC and TCP, which a mount uses |
| `fuse` | `kiseki-client mount` |
| `ffi` | the [C library](../clients/python-and-c.md) |
| `python` | the [Python module](../clients/python-and-c.md) |
| `remote-http`, `remote-nfs` | clients over S3 and NFS, for tests and measurements |

### A FIPS build

It needs Go and CMake besides what the normal one needs, and takes some minutes longer. What it is good for: [Security Model](../secure/model.md#fips).

```bash
cargo build --release --locked -p kiseki-server -p kiseki-keymanager --bins \
  --features kiseki-server/fips,kiseki-keymanager/fips
cargo build --release --locked -p kiseki-client --bin kiseki-client --features native,fuse,remote-http,fips
```

The servers say `FIPS build` and the module's version in their log when they start. All nodes, keyservers and mounts of a cluster have to be of
the same kind.

## Test

| Command | Runs | When |
|---|---|---|
| `make` | formatting, clippy, the fast tests, a few scenarios, and the checks of `verification/` | before each commit |
| `make test-slow` | the fast tests, the slow ones, and all scenarios | before a pull request |
| `make e2e` | real clients against servers in Docker | before a release |
| `make test-full` | the last two | |
| `make verify-lean` | the proofs | after a change to a `*_kernel.rs`, to a C entry point, or in `verification/` |
| `make linked-kernels` | whether the finished programs contain the proven functions | CI does it on each pull request |

`make help` lists all targets.

- **Scenarios** are the files in `specs/features/`, and their steps are in `crates/kiseki-acceptance/tests/steps/`.
  Most of those that matter start real servers, so build before you run them by hand; `make` does that. Those tagged `@deferred-feature`
  describe what is not built, and do not run.
- They write into `target/bdd-tmp`, not into `/tmp`, which is in memory on many machines and too small.
- **A slow test** is marked `#[ignore = "slow: <why>"]`. The fast tests leave it out.
- **The tests of `kiseki-chunk-cluster` run by themselves**, because two TLS providers get into each other's way in one
  process.
- **Planted bugs**: `bash verification/run-mutant.sh <invariant>` puts a bug into the code, runs the scenario that has to
  notice it, and takes the bug out again.
- `make e2e` expects a Python environment in `.venv` with the packages of `tests/e2e/pyproject.toml`.

The proofs take about ten minutes. `make verify-lean` needs `cargo-anneal`, which brings its own Lean toolchain. Neither is on the
`PATH`. See [`verification/README.md`](https://github.com/witlox/kiseki/blob/main/verification/README.md).

## The documentation

These pages are in `docs/`, and `docs/SUMMARY.md` is the table of contents.

```bash
cargo install mdbook mdbook-mermaid --locked
mdbook serve                 # http://localhost:3000
```

The decision records are written in `specs/architecture/adr/`. What is in `docs/decisions/adr/` is a copy, made with `make docs-sync`, and
`make` fails if they differ.

## Where things are

| Directory | Has |
|---|---|
| `crates/` | the code. [Overview](../architecture/overview.md) |
| `specs/` | what the system must do: the [theorem](https://github.com/witlox/kiseki/blob/main/specs/theorem.md), the invariants, the scenarios, the decisions |
| `specs/architecture/proto/` | the [gRPC definitions](grpc.md) |
| `verification/` | the [proofs](../architecture/formal-verification.md), and the checks that tie them to the code |
| `tests/e2e/` | the end-to-end tests |
| `infra/` | test clusters |
