#!/usr/bin/env python3
"""Gate: every labelled source of audit text is one that has been looked at.

I-A3 / `theorem.md` (N): an audit record holds nothing a tenant stores, neither
its content nor the names it gave. `kiseki_audit::AuditText` takes fixed
wording, ids and numbers as they are, and a string only under a label:

  Typed      what an operator or tenant administrator typed for the record
  Named      a name of the control plane or of the hardware
  Reported   an error or refusal of a component
  Principal  who called, from its certificate
  of_record  text that is already in the log, or came from another node's log

The compiler refuses a string without a label. It cannot tell what the string
under a label is. This gate lists each label's argument, by file. A new one
fails: check that it can hold no object name, no path and no content, then add
it to ACCEPTED. One that is gone fails too, so the list stays the truth.

It also fails when a type outside ACCEPTED_IMPLS becomes a piece of audit text;
when a label is used without an argument (`.map(AuditText::of_record)`) or under
another name (`Named as N`); and when a string is leaked into a `&'static str`,
which would pass for wording.

Caveat: a regex over source text. It sees the argument's spelling, not where
the value came from. A type in ACCEPTED_IMPLS is not looked into: what
`ControlCommand` prints is audit text.

Usage:
    audit-sources.py              # gate
    audit-sources.py --list       # what the tree holds
    audit-sources.py --self-test  # each kind of finding fires on a plant
"""

from __future__ import annotations

import importlib.util
import re
import sys
from collections import Counter
from pathlib import Path

HERE = Path(__file__).resolve().parent
REPO = HERE.parent
_spec = importlib.util.spec_from_file_location("kc", HERE / "kernel-coverage.py")
kc = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(kc)

TEXT = "crates/kiseki-audit/src/text.rs"
TEST_CRATES = ("crates/kiseki-acceptance/", "crates/kiseki-profile/")
LABEL = re.compile(r"(?<![\w.])(?:AuditText::)?(Typed|Named|Reported|Principal|of_record|of_pieces)\(")
BARE = re.compile(r"\bAuditText::of_\w+\b(?!\()|(?<![\w.:])(?:kiseki_audit::)?(?:Typed|Named|Reported)\b(?!\()")
USE = re.compile(r"^\s*(?:pub(?:\([^)]*\))?\s+)?use [^;]*;", re.M)
ALIAS = re.compile(r"\b(?:Typed|Named|Reported|Principal|AuditText|Auditable|audit_text) as \w+")
IMPL = re.compile(r"\bAuditable for ([^{$]+?)\s*\{")
MACRO_IMPL = re.compile(r"^(?:displayed|uuid_ids)!\((.*?)\);", re.M | re.S)
LEAK = re.compile(r"\bleak\(")

ACCEPTED_IMPLS = {
    "crates/kiseki-server/src/cluster_control/commands.rs": {"ControlCommand"},
    TEXT: {
        # labels, references and fixed wording
        "&T", "&'static str", "Principal<'_>", "Named<'_>", "Typed<'_>", "Reported<T>", "AuditText",
        # numbers and ids; which chunks are equal is declassified (D12 (b), (c))
        "u8", "u16", "u32", "u64", "u128", "usize", "i32", "i64", "bool", "uuid::Uuid",
        "uuid::fmt::Simple", "OrgId", "NamespaceId", "ShardId", "CompositionId", "NodeId", "ChunkId",
    },
}

# file -> {"Label(argument)": how often}
ACCEPTED: dict[str, dict[str, int]] = {
    "crates/kiseki-advisory/src/grpc.rs": {
        "Reported(error)": 1,
        "Reported(e)": 1,
        # Of a refused hint or declaration: a fixed text, and the name of one of the five profiles.
        "Reported(why)": 1,
        "Reported(&why)": 1,
    },
    "crates/kiseki-audit/src/raft/state_machine.rs": {
        "of_record(actor.clone())": 1,
        "of_record(description.clone())": 1,
    },
    "crates/kiseki-audit/src/raft_store.rs": {
        "of_record(actor.clone())": 1,
        "of_record(description.clone())": 1,
    },
    "crates/kiseki-gateway/src/native/server.rs": {
        "Principal(principal)": 1,
        "Reported(refusal.message())": 3,
    },
    "crates/kiseki-keymanager/src/grpc.rs": {
        "Principal(admin)": 1,
        # Why the system key is rotated, a retirement cancelled, or epochs destroyed.
        "Typed(reason)": 3,
        # Why epochs are retired.
        "Typed(&wanted.reason)": 1,
    },
    "crates/kiseki-keymanager/src/key_audit.rs": {
        "Reported(s.message())": 2,
    },
    "crates/kiseki-keymanager/src/tenant_grpc.rs": {
        "Principal(&actor)": 1,
        "Principal(&name)": 1,
        # Why a shred is proposed, and why one goes without the check for holds.
        "Typed(&req.reason)": 1,
        "Typed(reason)": 1,
        "Typed(&proposed.reason)": 1,
    },
    "crates/kiseki-keymanager/src/tenant_grpc/rotation.rs": {
        # Why a tenant's key is rotated, in that tenant's trail.
        "Typed(reason)": 1,
    },
    "crates/kiseki-server/src/audit_forward.rs": {
        "of_record(req.actor)": 1,
        "of_record(req.description)": 1,
    },
    # A forced removal: node numbers, what the log answered, and the reason that the
    # cluster's admin typed for the record. The admins are cluster admins, by certificate.
    "crates/kiseki-server/src/cluster_control/forced/admin.rs": {
        "Named(&request.proposer)": 1,
        'Named(yes.map_or("nobody",|a|&a.admin))': 1,
        "Reported(e)": 2,
        "Reported(nodes(&missing.silent))": 1,
        "Reported(nodes(&missing.unsure))": 1,
        "Typed(&request.reason)": 1,
    },
    "crates/kiseki-server/src/control_audit.rs": {
        "Named(&h.hold_id)": 1,
        # Who changed a policy over S3: sealed under the tenant's key (I-Acc8).
        "Named(by.as_deref().unwrap_or_default())": 1,
        # Who changed the rights of a file: sealed likewise.
        "Named(by)": 1,
        "Named(change)": 1,
        "Named(hold_id)": 1,
        # A tenancy's id, and an access key's: the server makes the latter, and
        # one of a request is recorded only if it has that form (20 letters). So is a pass's.
        # A Kerberos ticket's is a digest.
        "Named(id)": 4,
        "Named(namespace_id)": 2,
        "Named(ns)": 1,
        "Named(policy)": 1,
        # Who vouched for a session or a pass, in the tenant's own log: the tenant's admin
        # entered both, and I-Acc10 wants them named. They say nothing of whom.
        "Named(provider)": 3,
        "Named(request_id)": 3,
        "Named(scope)": 1,
        "Named(signing_key)": 2,
        "Named(tags)": 1,
        "Principal(actor)": 1,
        "Reported(why)": 1,
        "Typed(&h.reason)": 1,
        "Typed(endpoint)": 1,
        "Typed(reason)": 2,
        "Typed(requester)": 1,
        "Typed(site)": 1,
    },
    # The name in a storage node's certificate.
    "crates/kiseki-keymanager/src/tenant_grpc/own.rs": {
        "Principal(&name)": 1,
    },
    "crates/kiseki-server/src/drain_driver.rs": {
        "Reported(e)": 1,
    },
    "crates/kiseki-server/src/native_audit.rs": {
        "Named(listener)": 1,
        "Principal(actor)": 1,
        "Principal(peer_addr)": 1,
        "Reported(reason)": 2,
    },
    "crates/kiseki-server/src/replicated_audit.rs": {
        "Reported(why)": 1,
    },
    # A device's id, written from its sixteen bytes.
    "crates/kiseki-server/src/devices.rs": {
        "Named(&id)": 1,
        "Named(id)": 1,
    },
    "crates/kiseki-server/src/storage_admin/devices.rs": {
        "Named(&id)": 3,
    },
    "crates/kiseki-server/src/storage_admin.rs": {
        'Named(&format!("{:?}",request.access_level))': 1,
        'Named(&format!("{:?}",request.scope))': 1,
        'Named(&format!("{strategy:?}"))': 1,
        "Named(&pool_name)": 1,
        "Named(&r.pool_name)": 1,
        "Named(&repair_id)": 1,
        "Named(&scrub_id)": 1,
        "Principal(actor)": 1,
        "Reported(reason(status))": 1,
        "Reported(status.message())": 1,
        "Typed(&record.reason)": 1,
        "Typed(&request.requester_id)": 1,
        "Typed(&request.scope_target)": 1,
        "Typed(ns)": 1,
    },
    "crates/kiseki-server/src/web/tenant_reads.rs": {
        "Named(&r.id)": 1,
        "Typed(&r.requester_id)": 1,
    },
    # What the tests of the web page put into a log of their own.
    # An old record with the made-up name of a bucket, which the page must not show.
    "crates/kiseki-server/src/web/ui/panels/tests.rs": {
        "of_record(text.into())": 1,
    },
    "crates/kiseki-server/src/web/ui/tests.rs": {
        "of_record(BAD.into())": 1,
        "of_record(format!(\"{whose}{number}.\"))": 1,
    },
}


def sources(text: str) -> Counter:
    """Each label in `text` with its balanced argument, white space dropped."""
    out: Counter = Counter()
    for m in LABEL.finditer(text):
        depth, i = 1, m.end()
        while depth and i < len(text):
            depth += {"(": 1, ")": -1}.get(text[i], 0)
            i += 1
        arg = re.sub(r"\s+", "", text[m.end() : i - 1]).rstrip(",")
        out[f"{m.group(1)}({arg})"] += 1
    return out


def production() -> dict[str, str]:
    """Each file's production code, comments and tests left out."""
    index, _ = kc.build_index(kc.src_files())
    out = {}
    for path, rows in index.items():
        rel = path.relative_to(REPO).as_posix()
        if rel.startswith(TEST_CRATES):
            continue
        code = [t for _n, t, _f, test in rows if not test]
        out[rel] = "\n".join(re.sub(r"(?<!:)//.*", "", t) for t in code)
    return out


def pieces(text: str) -> set[str]:
    """The types `text` makes a piece of audit text."""
    out = {m.group(1).strip() for m in IMPL.finditer(text)}
    for m in MACRO_IMPL.finditer(text):
        out |= {t.strip() for t in m.group(1).split(",") if t.strip()}
    return out


def problems(files: dict[str, str]) -> list[str]:
    out = []
    for rel in sorted(files.keys() | ACCEPTED_IMPLS.keys()):
        have, want = pieces(files.get(rel, "")), ACCEPTED_IMPLS.get(rel, set())
        out += [f"{rel}: `{t}` becomes a piece of audit text" for t in sorted(have - want)]
        out += [f"{rel}: `{t}` is no piece any more; take it out" for t in sorted(want - have)]
    # `Named` and the others are common words; only files that make audit text count.
    mine = {r: t for r, t in files.items() if re.search(r"kiseki_audit|AuditText|audit_text", t)}
    mine.pop(TEXT, None)
    found = {rel: sources(t) for rel, t in mine.items()}
    for rel in sorted(found.keys() | ACCEPTED.keys()):
        have, want = found.get(rel, Counter()), Counter(ACCEPTED.get(rel, {}))
        for what, n in sorted((have - want).items()):
            out.append(f"{rel}: {what} is new ({n}x): can it hold a name, a path or content?")
        for what, n in sorted((want - have).items()):
            out.append(f"{rel}: {what} is gone ({n}x); take it out of ACCEPTED")
    for rel, text in mine.items():
        for m in ALIAS.finditer(text):
            out.append(f"{rel}: `{m.group(0)}` hides a label from this gate")
        for m in BARE.finditer(USE.sub("", text)):
            out.append(f"{rel}: `{m.group(0)}` without its argument")
        if LEAK.search(text):
            out.append(f"{rel}: a leaked string passes for fixed wording")
    return out


def self_test() -> int:
    real = production()
    head = "use kiseki_audit::audit_text;\n"
    plants = {
        "a labelled name": head + 'audit_text!["got ", Named(&object_name)]',
        "a labelled name in a submodule": 'use super::*;\naudit_text!["got ", Named(&object_name)]',
        "a label over two lines": head + "Reported(\n    err.of(x),\n)",
        "a label as a function": head + "name.map(AuditText::of_record)",
        "a short label as a function": head + "name.map(Named)",
        "a label under another name": "use kiseki_audit::{audit_text, Named as N};",
        "text put together without the macro": head + "AuditText::of_pieces(name)",
        "a new type": "impl kiseki_audit::Auditable for ObjectKey {",
        "a leaked string": head + "audit_text![&*name.leak()]",
    }
    trees = [(what, {**real, "planted.rs": text}, "planted.rs") for what, text in plants.items()]
    trees.append(("a new type in text.rs", {**real, TEXT: real[TEXT] + "\nimpl Auditable for String {"}, "`String`"))
    more = real[TEXT].replace("displayed!(", "displayed!(\n    ObjectKey,", 1)
    trees.append(("a new type through the macro", {**real, TEXT: more}, "`ObjectKey`"))
    rel = next(iter(ACCEPTED))
    trees.append(("an entry without its source", {k: v for k, v in real.items() if k != rel}, "is gone"))
    failed = 0
    for what, files, sign in trees:
        if not any(sign in p for p in problems(files)):
            failed += 1
            print(f"self-test FAIL: {what} was not reported")
    print(f"audit-sources self-test: {len(trees) - failed}/{len(trees)} as expected")
    return 1 if failed else 0


def main() -> int:
    if "--self-test" in sys.argv[1:]:
        return self_test()
    files = production()
    if "--list" in sys.argv[1:]:
        for rel, text in sorted(files.items()):
            if rel != TEXT and re.search(r"kiseki_audit|AuditText|audit_text", text) and (got := sources(text)):
                print(f'    "{rel}": {{')
                for what, n in sorted(got.items()):
                    print(f"        {what!r}: {n},")
                print("    },")
        return 0
    found = problems(files)
    for p in found:
        print(f"audit-sources: {p}")
    if found:
        print("I-A3: audit text holds nothing a tenant stores.")
        return 1
    total = sum(sum(v.values()) for v in ACCEPTED.values())
    print(f"audit-sources: OK, {total} labelled sources in {len(ACCEPTED)} files, all accepted")
    return 0


if __name__ == "__main__":
    sys.exit(main())
