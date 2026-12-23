#!/usr/bin/env python3
"""Gate: the I-A7 event classes that nothing produces still have no producer.

I-A7 wants every key-lifecycle, policy and topology event recorded. For some of
its classes no production code makes the event, so there is nothing to record.
That is true only for as long as nobody calls the code below. This gate fails
when somebody does: record the event first (route (a), as
`crates/kiseki-server/src/control_audit.rs` does), then take its entry out here
and name the recorded path in the I-A7 row of `enforcement-map.md`.

It also fails when an entry's own definition is gone. An entry that matches
nothing proves nothing.

Three kinds of entry:
  CALLS   a function with no production caller
  LINES   a line that no production code may hold
  PINS    a line that must stay, because it is what keeps the class absent

Caveat: a regex over source text, like the caller search it borrows from
`kernel-coverage.py`. A producer written from scratch under a new name is not
seen. The entries cover the code that exists.

Usage:
    absent-producers.py              # gate
    absent-producers.py --self-test  # each entry fires on a planted producer
"""

from __future__ import annotations

import importlib.util
import re
import shutil
import sys
import tempfile
from pathlib import Path

HERE = Path(__file__).resolve().parent
REPO = HERE.parent
_spec = importlib.util.spec_from_file_location("kc", HERE / "kernel-coverage.py")
kc = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(kc)

# Crates that exist only to test or measure the others.
TEST_CRATES = ("crates/kiseki-acceptance/", "crates/kiseki-profile/")

KM = "crates/kiseki-keymanager/src/"
# (class, function, defining file)
CALLS = [
    ("post-shred cache wipe", "wipe_decrypt_cache", "crates/kiseki-gateway/src/mem_gateway.rs"),
    ("tenant key rotation", "rotate_kek", KM + "tenant_keys.rs"),
    ("timed system key rotation", "run_rotation_monitor", KM + "rotation_monitor.rs"),
    ("quota refusal on a write", "check_quota_consumption", "crates/kiseki-control/src/tenant.rs"),
    ("compliance refusal of a shred", "check_shred_allowed", "crates/kiseki-crypto/src/shred.rs"),
    # The refusal it turns on is recorded, but best effort: commit it first.
    ("workflow_ref denial", "with_workflow_ref_required", "crates/kiseki-gateway/src/native/server.rs"),
    # A split the log starts by itself; `StorageAdminService.SplitShard` records its own.
    ("automatic split", "execute_split", "crates/kiseki-log/src/auto_split.rs"),
]

# Callers that record: the control plane's own registry goes read-only in
# maintenance mode. The change is recorded there, and so is every creation the
# registry then refuses.
RECORDED = {
    "set_read_only": {
        "crates/kiseki-control/src/grpc/control_service.rs::set_maintenance_mode"
    },
}
CALLS.append(
    ("read-only flag on a namespace", "set_read_only", "crates/kiseki-control/src/namespace.rs")
)

EXTERNAL = r"(?:VaultProvider|AwsKmsProvider|AzureKvProvider|GcpKmsProvider|Pkcs11Provider|KmipProvider)"
CC = "crates/kiseki-server/src/cluster_control/"
# Where a control-plane command is declared, matched and applied, not proposed.
COMMAND_HANDLERS = {
    CC + "commands.rs",
    CC + "metrics.rs::op_label",
    CC + "state_machine.rs::apply_command",
    CC + "state_machine.rs::hydrate_shard_map",
    CC + "store.rs::dispatch_hook",
    "crates/kiseki-server/src/storage_admin.rs::forwardable",
}


def command(name: str, cls: str) -> tuple:
    return (
        cls,
        re.compile(rf"\b{name}\s*\{{"),
        CC + "commands.rs",
        re.compile(rf"^\s+{name} \{{"),
        [f"    ctrl.submit(ControlCommand::{name} {{", f"    let c = {name} {{ x }};"],
        COMMAND_HANDLERS,
    )


# How `read_only` may appear: off, declared, tested, reported, or copied from a
# namespace that has it. Any other spelling can turn it on.
READ_ONLY_FINE = (
    r'read_only: false\b|read_only: (?:bool|RwLock)|if \*?\w+\.read_only\b|"read_only": n\.read_only'
    r"|read_only: (?:self|ns)\.read_only,|read_only: flags & "
)

# (class, forbidden line, file that must define what it is about, its
# definition, planted lines, files or functions where the line is no producer)
LINES = [
    (
        "provider configuration or migration",
        re.compile(rf"\b{EXTERNAL}\s*(?:::|\{{)"),
        KM + "vault_provider.rs",
        re.compile(r"^pub struct VaultProvider\b"),
        ["    let p = VaultProvider::new(cfg);", "    let p = AwsKmsProvider::from_env()?;"],
        set(),
    ),
    (
        "blocked replication",
        re.compile(r"\bDataResidencyViolation\b(?!.*=>)|\bReplicationBlocked\b"),
        "crates/kiseki-control/src/federation.rs",
        re.compile(r"^\s+DataResidencyViolation\(String\),"),
        [
            "    return Err(FederationError::DataResidencyViolation(why));",
            "    judge(peer).map_err(FederationError::DataResidencyViolation)?;",
        ],
        set(),
    ),
    (
        "refusal of a write to a read-only namespace",
        re.compile(rf"^(?!.*(?:{READ_ONLY_FINE})).*\bread_only\b"),
        "crates/kiseki-composition/src/namespace.rs",
        re.compile(r"^\s+pub read_only: bool,"),
        [
            "    ns.read_only = asked;",
            "    let ns = Namespace { read_only, ..base };",
            "    let ns = Namespace { read_only: asked, ..base };",
            "    let ns = Namespace { read_only: true, ..base };",
        ],
        # `set_read_only` is in CALLS.
        {"crates/kiseki-control/src/namespace.rs::set_read_only"},
    ),
    command("SetPlacementPolicy", "placement policy change"),
    command("SetWorkloadParams", "workload parameter change"),
    command("RetireShard", "shard retirement"),
]

# (class, file, line that must be there)
PINS = [
    (
        "shard merge",
        "crates/kiseki-server/src/storage_admin.rs",
        re.compile(r"^const MERGE_COPY_AND_RETIRE_WIRED: bool = false;"),
    ),
]


def is_impl_or_type(text: str) -> bool:
    """`impl VaultProvider {` and `pub struct VaultProvider {` open a
    definition; they do not build a value."""
    return bool(re.match(r"\s*(?:pub(?:\([^)]*\))?\s+)?(?:impl|struct|enum|trait)\b", text))


def problems(index: dict, only: str | None = None) -> list[str]:
    """What the tree at `index` has wrong, for every class or for `only`."""
    index = {
        p: rows
        for p, rows in index.items()
        if not p.relative_to(REPO).as_posix().startswith(TEST_CRATES)
    }
    by_rel = {p.relative_to(REPO).as_posix(): rows for p, rows in index.items()}
    out = []

    def defined(rel: str, pat: re.Pattern) -> bool:
        return any(pat.search(t) for _n, t, _f, test in by_rel.get(rel, []) if not test)

    for cls, name, rel in CALLS:
        if only not in (None, cls):
            continue
        if not defined(rel, re.compile(rf"\bfn {name}\b")):
            out.append(f"{cls}: `{name}` is not defined in {rel}; update this gate")
        # Its own definition line is not a call.
        known = {f"{rel}::{name}"} | RECORDED.get(name, set())
        for caller in sorted(kc.referencing_fns(name, index) - known):
            out.append(f"{cls}: `{name}` has a production caller, {caller}")
    for cls, pat, rel, definition, _planted, handlers in LINES:
        if only not in (None, cls):
            continue
        if not defined(rel, definition):
            out.append(f"{cls}: its definition is gone from {rel}; update this gate")
        for path, rows in by_rel.items():
            for n, text, fn, test in rows:
                if path in handlers or f"{path}::{fn}" in handlers:
                    continue
                if test or not pat.search(text) or is_impl_or_type(text):
                    continue
                if path == rel and definition.search(text):
                    continue
                out.append(f"{cls}: {path}:{n} produces it: {text.strip()}")
    for cls, rel, pat in PINS:
        if only not in (None, cls):
            continue
        if not defined(rel, pat):
            out.append(f"{cls}: {rel} no longer holds the line that keeps it off")
    return out


def self_test() -> int:
    """Plant one producer per entry next to the real tree, and take each
    definition away; every one must be reported, and the bare tree must not."""
    real, _ = kc.build_index(kc.src_files())
    failed, ran = 0, 0

    def expect(what: str, index: dict, cls: str, names: str) -> None:
        nonlocal failed, ran
        ran += 1
        if not any(names in p for p in problems(index, cls)):
            failed += 1
            print(f"self-test FAIL: {what} was not reported")

    (REPO / "target").mkdir(exist_ok=True)
    root = Path(tempfile.mkdtemp(prefix="absent-producers-", dir=REPO / "target"))
    try:
        plants = [(c, f"    {fn}(x);") for c, fn, _ in CALLS]
        plants += [(c, line) for c, _p, _r, _d, lines, _h in LINES for line in lines]
        for i, (cls, line) in enumerate(plants):
            f = root / f"plant{i}.rs"
            f.write_text(f"fn planted() {{\n{line}\n}}\n")
            idx, _ = kc.build_index([f])
            expect(f"a producer of '{cls}'", {**real, **idx}, cls, f.name)
            f.write_text(f"#[cfg(test)]\nmod tests {{\n    fn planted() {{\n    {line}\n    }}\n}}\n")
            idx, _ = kc.build_index([f])
            ran += 1
            if any(f.name in p for p in problems({**real, **idx}, cls)):
                failed += 1
                print(f"self-test FAIL: a test-only producer of '{cls}' was reported")
        gone = [(c, r) for c, _f, r in CALLS] + [(c, r) for c, _p, r, _d, _l, _h in LINES]
        for cls, rel in gone + [(c, r) for c, r, _ in PINS]:
            left = {p: r for p, r in real.items() if p != REPO / rel}
            expect(f"'{cls}' without {rel}", left, cls, rel)
    finally:
        shutil.rmtree(root, ignore_errors=True)
    print(f"absent-producers self-test: {ran - failed}/{ran} as expected")
    return 1 if failed else 0


def main() -> int:
    if "--self-test" in sys.argv[1:]:
        return self_test()
    index, _ = kc.build_index(kc.src_files())
    found = problems(index)
    for p in found:
        print(f"absent-producers: {p}")
    if found:
        print("I-A7: record the event first, then update this gate and the I-A7 row.")
        return 1
    print(f"absent-producers: OK, {len(CALLS) + len(LINES) + len(PINS)} I-A7 classes have no producer")
    return 0


if __name__ == "__main__":
    sys.exit(main())
