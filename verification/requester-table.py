#!/usr/bin/env python3
"""Gate: every operation of a surface has its row in ADR-059 D6, and who asks is
decided at a listener only (ADR-059 D1).

D6 says what each operation needs. Its second table gives the names that the code
has for them. This gate reads the operations from the code:
  GatewayOps  the methods of the trait
  S3          the handlers in the router
  native      the calls of the service definition
  NFSv4, v3   the operations that the servers dispatch, the data server's too
and fails on one that the table does not have, on a name in the table that the code
does not have, and on a row that the first table does not have.

It also fails when
  - a method of `GatewayOps` that has a row does not take the requester, by itself or
    in its request;
  - production code outside the listeners makes a `Requester`, or there is another way
    to make one than the three of `rights.rs`;
  - a native handler about data leaves no record of the request, or turns to the gateway
    outside of what is recorded (I-NG7);
  - the data server has an operation that nobody has said is or is not recorded (I-NG7);
  - a native handler neither makes out who asks, nor hands its caller on to one that does,
    or finds it out and drops it.

Caveat: a regex over source text. It shows that a row exists, not that the code asks
for what the row says: a handler that has who asks can still answer from the store
without a question, and for NFS only the row is looked at. The tests and mutants of each
surface are what shows that it asks. It does not see
the calls of the framed TCP listener that no service definition has, or a method that
the gateway has beside the trait.

Usage:
    requester-table.py              # gate
    requester-table.py --self-test  # each rule fires on a planted violation
"""

from __future__ import annotations

import importlib.util
import re
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parent
REPO = HERE.parent
_spec = importlib.util.spec_from_file_location("kc", HERE / "kernel-coverage.py")
kc = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(kc)

ADR = "specs/architecture/adr/059-identities-and-rights-inside-a-tenant.md"
OPS = "crates/kiseki-gateway/src/ops.rs"
S3 = "crates/kiseki-gateway/src/s3_server.rs"
PROTO = "specs/architecture/proto/kiseki/v1/gateway_data.proto"
NFS4 = "crates/kiseki-gateway/src/nfs4_server.rs"
NFS3 = "crates/kiseki-gateway/src/nfs3_server.rs"
DS = "crates/kiseki-gateway/src/pnfs_ds_server.rs"
NATIVE = "crates/kiseki-gateway/src/native/server.rs"
POSIX = "crates/kiseki-gateway/src/native/posix.rs"
LEASES = "crates/kiseki-gateway/src/native/leases.rs"
PINS = "crates/kiseki-gateway/src/native/pins.rs"
SEALED = "crates/kiseki-gateway/src/native/sealed.rs"
COLUMNS = ("GatewayOps", "S3", "native", "NFSv4", "NFSv3")
NOBODYS = "says nothing of anybody's data"

# Where a credential becomes a requester. The client library is no part of a
# server: what it says there is not sent, and the server makes its own. The number
# is of the places that were looked at: one more could drop who asked before.
LISTENERS = {
    # Whom another node says that its client is, for a change of a policy (D9).
    "crates/kiseki-server/src/cluster_control/policies.rs": 2,
    # The key of a session acts for whom it was given to: that is found beside it (D4).
    "crates/kiseki-gateway/src/s3_identity.rs": 3,
    "crates/kiseki-server/src/cluster_control/access_keys.rs": 1,
    "crates/kiseki-server/src/cluster_control/sessions.rs": 1,
    # A pass for NFS acts for whom it was given to (D3).
    "crates/kiseki-server/src/cluster_control/passes.rs": 1,
    # A ticket for NFS acts for whom the tenant's provider names so (D3, step 9).
    "crates/kiseki-server/src/cluster_control/tickets.rs": 1,
    "crates/kiseki-gateway/src/nfs_server.rs": 1,
    # Who has no pass has no identity, over NFS and at the data server.
    "crates/kiseki-gateway/src/nfs_connection.rs": 2,
    # One has no identity: whoever's certificate holds hears that the tenant's keys were
    # destroyed, and nothing else (I-CC12). One is of a refused request, for its record.
    "crates/kiseki-gateway/src/native/server.rs": 5,
    # Somebody imagined, to work out which mode a list shows: nobody's request.
    "crates/kiseki-common/src/rights/view.rs": 2,
    # The tenant's admin, by the certificate.
    "crates/kiseki-control/src/grpc/authz.rs": 1,
}
ELSEWHERE = ("crates/kiseki-client/", "crates/kiseki-acceptance/", "crates/kiseki-profile/")
DEFINITION = "crates/kiseki-common/src/rights.rs"
CONSTRUCTORS = {"unidentified", "identified", "tenant_admin", "cluster"}
# The server itself (I-NG7), whom no list judges. It keeps the audit log's segments.
CLUSTER = "crates/kiseki-server/src/operation_records/segments.rs"
# A path to one of them, or a second name for the type that would hide it.
MAKES = re.compile(r"\bRequester::(?!tenant\b|identity\b)\w+|\bRequester as \w+|\btype \w+ = Requester\b")
# A native handler takes the caller. These calls make out who that is, or hand it on.
HANDLER = re.compile(r"\n    pub async fn (\w+)(?:<[^>]*>)?\(\s*&self,\s*principal: &dyn[^{]*\{(.*?)\n    \}\n", re.S)
ASKS = re.compile(r"\bself\s*\.(?:requester|asks|asks_posix|admit|holder|\w+_as)\(\s*principal\b")
# It counts the streams of the certificate's tenant. The write in it asks.
ASKS_NOBODY = {"admit_stream_audited"}
# It asks for a credential of the tenant and drops it: it names no namespace (D6).
DROPS = {"get_topology"}
# These are about no data of a tenant: keys, passes and the cluster.
NOT_OF_DATA = DROPS | ASKS_NOBODY | {"get_nfs_pass", "get_tenant_key_state", "get_cache_policy"}
# They answer that they are not served any more, whoever asks.
RETIRED = {"renew_lease", "release_lease"}
DROPPED = re.compile(r"\blet _\w* = self\s*\.(?:requester|asks|asks_posix|admit|holder)\(")
# What a handler does for a request about data, and that it leaves a record of it (I-NG7).
RECORDED = re.compile(r"\bself\s*\.(?:recorded\(\s*&|\w+_as\()")
# What it does for the request, which `recorded` carries out. Before that it only finds out
# who asks: what it did there would have no record.
ACT = re.compile(r"\n        let act = Box::pin\(async \{\n.*?\n        \}\);\n", re.S)
TURNS_TO = re.compile(r"\bself\s*\.ops\b|\bself\s*\.(?:files|files_of|ops|admit|open_upload_id)\(")
# The data server's operations about a file. A PUTFH that is refused is a READ that was.
OF_THE_DATA_SERVER = {"PUTFH", "GETATTR", "READ"}
OF_SESSIONS = {"SEQUENCE", "EXCHANGE_ID", "CREATE_SESSION", "DESTROY_SESSION", "BIND_CONN_TO_SESSION", "DESTROY_CLIENTID", "RECLAIM_COMPLETE"}
# Those that take or give a stream. They end in `put_object`, `get_object` and
# `put_part_buffered`.
STREAMS = {"put_object_stream", "get_object_stream", "put_part"}
DISPATCHED = re.compile(r"\bop::(\w+)(?=(?:\s*\|\s*op::\w+)*\s*=>| \{)")
VERBS = r"get|put|post|delete|head|patch|options|trace|any|connect"


def tables(adr: str) -> tuple[set[str], dict[str, dict[str, set[str]]]]:
    """The first column of D6's first table, and the second table by row."""
    d6 = adr.split("### D6.", 1)[1].split("\n### ", 1)[0]
    parts = d6.split("| Row |", 1)
    first = {
        line.split("|")[1].strip()
        for line in parts[0].splitlines()
        if line.startswith("| ") and not line.startswith("| Operation")
    }
    second = {}
    for line in (parts[1] if len(parts) == 2 else "").splitlines()[2:]:
        if not line.startswith("|"):
            break
        cells = [c.strip() for c in line.strip().strip("|").split("|")]
        second[cells[0]] = {
            c: set(re.findall(r"`(\w+)`", cell)) for c, cell in zip(COLUMNS, cells[1:])
        }
    return first, second


def methods(ops: str) -> dict[str, str]:
    """The trait's methods with their parameters."""
    body = ops.split("pub trait GatewayOps", 1)[1].split("\n}\n", 1)[0]
    found = re.findall(r"^    (?:async )?fn (\w+)(?:<[^>]*>)?\((.*?)\)\s*(?:->|\{|;)", body, re.M | re.S)
    return dict(found)


def operations(src: dict[str, str]) -> dict[str, set[str]]:
    # The function that makes the router, as far as that.
    head, routes = src[S3].split("Router::new()", 1)
    routes = head[head.rindex("\npub fn ") :] + routes.split(".with_state", 1)[0]
    handlers = re.findall(rf"\b(?:{VERBS})\(\s*(\w+)|\bon\([^,]+,\s*(\w+)", routes)
    return {
        "GatewayOps": set(methods(src[OPS])),
        "S3": {a or b for a, b in handlers},
        "native": set(re.findall(r"^\s*rpc (\w+)\(", src[PROTO], re.M)),
        "NFSv4": set(DISPATCHED.findall(src[NFS4] + src[DS])),
        "NFSv3": set(re.findall(r"\bproc::(\w+) =>", src[NFS3])),
    }


def problems(src: dict[str, str], makers: list[tuple[str, int, str]]) -> list[str]:
    out = []
    first, second = tables(src[ADR])
    if not first or not second:
        return ["D6 has no two tables that this gate can read"]
    for row in sorted(second.keys() - first - {NOBODYS}):
        out.append(f"D6: `{row}` is in the second table and not in the first")
    code = operations(src)
    for column in COLUMNS:
        known = set().union(*(cells[column] for cells in second.values()))
        if not code[column]:
            out.append(f"{column}: no operations found; update this gate")
        for name in sorted(code[column] - known):
            out.append(f"{column}: `{name}` has no row in D6")
        for name in sorted(known - code[column]):
            out.append(f"{column}: `{name}` is in D6 and not in the code")
    exempt = second.get(NOBODYS, {}).get("GatewayOps", set())
    holding = {
        name
        for name, fields in re.findall(r"^pub struct (\w+) \{(.*?)^\}", src[OPS], re.M | re.S)
        if re.search(r"^    pub who: Requester,", fields, re.M)
    }
    for name, params in methods(src[OPS]).items():
        types = set(re.findall(r"\b[A-Z]\w+", params))
        if name not in exempt and "who: &Requester" not in params and not types & holding:
            out.append(f"GatewayOps: `{name}` does not take who asks")
    rights = src[DEFINITION]
    made = re.findall(r"pub (?:const )?fn (\w+)\([^)]*\) -> (?:Self|Requester|Option<Self>)\b", rights.split("impl Requester {", 1)[1].split("\n}\n", 1)[0])
    derived = re.search(r"#\[derive\(([^)]*)\)\]\n(?:#\[[^\n]*\n)*pub struct Requester\b", rights)
    if set(made) != CONSTRUCTORS or rights.count("impl Requester {") != 1:
        out.append(f"{DEFINITION}: the ways to make a requester are {sorted(made)}")
    if not derived or set(derived[1].split(", ")) != {"Clone", "Debug", "PartialEq", "Eq", "Hash"}:
        out.append(f"{DEFINITION}: `Requester` derives more than was looked at")
    if re.search(r"\bfor Requester\b", rights):
        out.append(f"{DEFINITION}: a trait for `Requester` can be a way to make one")
    handlers = [(path, *found) for path in (NATIVE, POSIX, LEASES, PINS, SEALED) for found in HANDLER.findall(src[path])]
    for path, name, body in handlers:
        body = "\n".join(kc.strip_comments(line) for line in body.splitlines())
        if name not in DROPS and DROPPED.search(body):
            out.append(f"{path}: `{name}` finds out who asks and drops it")
        if name not in ASKS_NOBODY and not ASKS.search(body):
            out.append(f"{path}: `{name}` does not say who asks")
        if path != LEASES and name not in NOT_OF_DATA and not RECORDED.search(body):
            out.append(f"{path}: `{name}` leaves no record")
        if path != LEASES and name not in NOT_OF_DATA and TURNS_TO.search(ACT.sub("\n", body)):
            out.append(f"{path}: `{name}` turns to the gateway outside of its record")
    calls = {re.sub(r"(?<!^)(?=[A-Z])", "_", call).lower() for call in re.findall(r"^  rpc (\w+)\(", src[PROTO], re.M)}
    unread = calls - {name for _, name, _ in handlers} - STREAMS - RETIRED
    if unread:
        out.append(f"native: no handler was found for {sorted(unread)}")
    of_ds = set(DISPATCHED.findall(src[DS]))
    if of_ds != OF_THE_DATA_SERVER | OF_SESSIONS:
        out.append(f"the data server has {sorted(of_ds)}: say which of them are recorded")
    for path, n, text in makers:
        if path == CLUSTER or "Requester::cluster" in text:
            if path != CLUSTER or "Requester::cluster" not in text:
                out.append(f"{path}:{n} acts as the cluster, or as somebody else: {text}")
            continue
        if path not in LISTENERS:
            out.append(f"{path}:{n} makes a requester and is no listener: {text}")
    for path, count in LISTENERS.items():
        lines = [n for at, n, _ in makers if at == path]
        if len(lines) != count:
            out.append(f"{path} makes a requester at lines {lines}, and {count} is what was looked at")
    return out


def makers() -> list[tuple[str, int, str]]:
    index, _ = kc.build_index(kc.src_files())
    found = []
    for path, rows in index.items():
        path = Path(path).relative_to(REPO).as_posix()
        if path == DEFINITION or path.startswith(ELSEWHERE) or path.endswith(("/tests.rs", "/test_keys.rs")):
            continue
        found += [(path, n, t.strip()) for n, t, _f, test in rows if not test and MAKES.search(t)]
    return found


def sources() -> dict[str, str]:
    return {p: (REPO / p).read_text() for p in (ADR, OPS, S3, PROTO, NFS4, NFS3, DS, NATIVE, POSIX, LEASES, PINS, SEALED, DEFINITION)}


def self_test() -> int:
    src, made = sources(), makers()
    failed = 0
    cases = [
        ("a new method", OPS, "    fn outcome(", "    async fn planted(&self);\n    fn outcome(", "`planted` has no row"),
        ("a method without a requester", OPS, "        who: &Requester,\n        namespace_id: NamespaceId,\n        composition_id: CompositionId,\n    ) -> Result<(), GatewayError> {", "        tenant_id: OrgId,\n        composition_id: CompositionId,\n    ) -> Result<(), GatewayError> {", "`delete` does not take"),
        ("a request without a requester", OPS, "    pub who: Requester,", "    pub tenant_id: OrgId,", "`read` does not take"),
        ("a new handler", S3, "put(create_bucket::<G>)", "put(create_bucket::<G>).post(planted::<G>)", "S3: `planted`"),
        ("a handler for every method", S3, ".with_state", ".route(\"/x\", any(planted)).with_state", "S3: `planted`"),
        ("a handler for some methods", S3, ".with_state", ".route(\"/x\", on(MethodFilter::GET, planted::<G>)).with_state", "S3: `planted`"),
        ("a requester that may be missing", OPS, "        who: &Requester,\n        namespace_id: NamespaceId,\n        composition_id: CompositionId,\n    ) -> Result<(), GatewayError> {", "        who: Option<&Requester>,\n        composition_id: CompositionId,\n    ) -> Result<(), GatewayError> {", "`delete` does not take"),
        ("a fourth way to make one", DEFINITION, "impl Requester {", "impl Requester {\n    pub fn internal(tenant: OrgId) -> Self {\n        todo!()\n    }\n", "the ways to make"),
        ("a way by a trait", DEFINITION, "impl Requester {", "impl From<OrgId> for Requester {}\nimpl Requester {", "a trait for"),
        ("a way by a derive", DEFINITION, "#[derive(Clone, Debug, PartialEq, Eq, Hash)]\n#[must_use", "#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]\n#[must_use", "derives more"),
        ("a handler that does not ask", NATIVE, "let _who = self.requester(principal, tenant).await?;", "", "`get_topology` does not say who asks"),
        ("a file handler that does not ask", POSIX, ".asks_posix(principal, req.control.as_ref(), Operation::Look)", "", "`getattr` does not say who asks"),
        ("a handler that leaves no record", NATIVE, "self.recorded(&by, act).await", "act.await", "`delete_object` leaves no record"),
        ("a file handler that leaves no record", POSIX, "self.recorded(&asking, act).await", "act.await", "`getattr` leaves no record"),
        ("a handler that acts before its record", NATIVE, "let by = self.asks(principal, cf, Operation::Delete).await?;", "let by = self.asks(principal, cf, Operation::Delete).await?;\n        self.ops.delete().await?;", "`delete_object` turns to the gateway outside"),
        ("a file handler that acts before its record", POSIX, "            .asks_posix(principal, req.control.as_ref(), Operation::Look)\n            .await?;\n", "            .asks_posix(principal, req.control.as_ref(), Operation::Look)\n            .await?;\n        let by = self.admit(&asking, ns, false).await?;\n", "`getattr` turns to the gateway outside"),
        ("an operation of the data server that is not recorded", DS, "op::READ =>", "op::COMMIT => x,\n            op::READ =>", "say which of them are recorded"),
        ("a handler of pins that leaves no record", PINS, "self.recorded(&by, act).await", "act.await", "`make_read_pin` leaves no record"),
        ("a handler of sealed reads that leaves no record", SEALED, "self.recorded(&by, act).await", "act.await", "`read_sealed` leaves no record"),
        ("a lease handler that does not ask", LEASES, "let who = self.holder(principal, req.control.as_ref()).await?;", "", "`renew_file_lease` does not say who asks"),
        ("a handler that drops who asks", LEASES, "let who = self.holder(principal, req.control.as_ref()).await?;", "let _who = self.holder(principal, req.control.as_ref()).await?;", "`renew_file_lease` finds out who asks and drops it"),
        ("a handler that asks in a comment", LEASES, "let who = self.holder(principal, req.control.as_ref()).await?;", "// self.holder(principal, req.control)", "`renew_file_lease` does not say who asks"),
        ("a handler that is not read", LEASES, "pub async fn renew_file_lease(", "pub(crate) async fn renew_file_lease(", "no handler was found for ['renew_file_lease']"),
        ("an operation of the data server", DS, "op::READ =>", "op::PLANTED => x,\n            op::READ =>", "NFSv4: `PLANTED`"),
        ("a new call", PROTO, "  rpc Read(", "  rpc Planted(ReadRequest) returns (ReadResponse);\n  rpc Read(", "native: `Planted`"),
        ("an NFSv4 operation that is asked for by itself", NFS4, "if op_code == op::SEQUENCE {", "if op_code == op::PLANTED {}\n        if op_code == op::SEQUENCE {", "NFSv4: `PLANTED`"),
        ("a new NFSv4 operation", NFS4, "        op::SEEK =>", "        op::PLANTED | op::SEEK =>", "NFSv4: `PLANTED`"),
        ("a new NFSv3 procedure", NFS3, "        proc::LINK =>", "        proc::PLANTED => x,\n        proc::LINK =>", "NFSv3: `PLANTED`"),
        ("a name that is gone", ADR, "`GetNfsPass`", "`GetNfsPass` `Gone`", "`Gone` is in D6"),
        ("a row of its own", ADR, "| lock | | | | `LOCK` `LOCKT`", "| locks | | | | `LOCK` `LOCKT`", "`locks` is in the second"),
    ]
    for what, path, old, new, said in cases:
        if old not in src[path]:
            failed += 1
            print(f"self-test FAIL: nothing to plant {what} at")
        elif not any(said in p for p in problems({**src, path: src[path].replace(old, new)}, made)):
            failed += 1
            print(f"self-test FAIL: {what} was not reported")
    planted = "crates/kiseki-gateway/src/mem_gateway.rs"
    if not any(planted in p for p in problems(src, made + [(planted, 1, "Requester::unidentified(t)")])):
        failed += 1
        print("self-test FAIL: a requester made elsewhere was not reported")
    listener = "crates/kiseki-gateway/src/native/server.rs"
    if not any(listener in p for p in problems(src, made + [(listener, 1, "Requester::unidentified(t)")])):
        failed += 1
        print("self-test FAIL: a second requester in a listener was not reported")
    if not any(listener in p for p in problems(src, [m for m in made if m[0] != listener])):
        failed += 1
        print("self-test FAIL: a listener that makes none was not reported")
    for where, how in [(listener, "cluster()"), (CLUSTER, "unidentified(t)")]:
        if not any("as the cluster" in p for p in problems(src, made + [(where, 1, f"Requester::{how}")])):
            failed += 1
            print(f"self-test FAIL: Requester::{how} in {where} was not reported")
    print(f"self-test: {len(cases) + 5 - failed} of {len(cases) + 5} rules fire")
    return 1 if failed else 0


def main() -> int:
    if "--self-test" in sys.argv:
        return self_test()
    found = problems(sources(), makers())
    for p in found:
        print(p)
    n = sum(len(v) for v in operations(sources()).values())
    print(f"requester-table: {n} operations, {len(found)} problems")
    return 1 if found else 0


if __name__ == "__main__":
    sys.exit(main())
