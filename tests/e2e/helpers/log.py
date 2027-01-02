"""What a write left in the log of the shard of the bucket `default`.

Only a node appends to the log: a delta that is not sealed with the keys of the
cluster is refused (I-L7). So the tests write as a client does, over S3, and
look at the log through the same gRPC API that the nodes use among themselves.
"""

from __future__ import annotations

import time

import grpc
import requests

from helpers.budgets import GRPC_TIMEOUT, S3_TIMEOUT, scaled
from kiseki.v1 import common_pb2, log_pb2, log_pb2_grpc

SHARD = "00000000-0000-0000-0000-000000000001"
TENANT = "00000000-0000-0000-0000-000000000001"
CREATE = 1
# The first bytes of a sealed payload (`kiseki-crypto`, `delta_payload.rs`).
SEALED = b"KSD\x02"

# On a small machine a new connection can be slow: wait for it within the budget.
_RPC = {"timeout": GRPC_TIMEOUT, "wait_for_ready": True}


def _shard() -> common_pb2.ShardId:
    return common_pb2.ShardId(value=SHARD)


def health(addr: str) -> log_pb2.ShardInfo:
    with grpc.insecure_channel(addr) as channel:
        stub = log_pb2_grpc.LogServiceStub(channel)
        return stub.ShardHealth(log_pb2.ShardHealthRequest(shard_id=_shard()), **_RPC).info


def set_maintenance(addr: str, enabled: bool) -> None:
    with grpc.insecure_channel(addr) as channel:
        stub = log_pb2_grpc.LogServiceStub(channel)
        request = log_pb2.SetMaintenanceRequest(shard_id=_shard(), enabled=enabled)
        stub.SetMaintenance(request, **_RPC)


def read(addr: str, first: int, last: int) -> list[log_pb2.Delta]:
    with grpc.insecure_channel(addr) as channel:
        stub = log_pb2_grpc.LogServiceStub(channel)
        request = log_pb2.ReadDeltasRequest(
            shard_id=_shard(), **{"from": first, "to": last}
        )
        return list(stub.ReadDeltas(request, **_RPC).deltas)


def append(addr: str, payload: bytes) -> int:
    """As another node would. Raises `grpc.RpcError` if the node refuses it."""
    now = common_pb2.DeltaTimestamp(
        hlc=common_pb2.HybridLogicalClock(physical_ms=1000, logical=0, node_id=1),
        wall=common_pb2.WallTime(millis_since_epoch=1000, timezone="UTC"),
        quality=1,
    )
    with grpc.insecure_channel(addr) as channel:
        stub = log_pb2_grpc.LogServiceStub(channel)
        request = log_pb2.AppendDeltaRequest(
            shard_id=_shard(),
            tenant_id=common_pb2.OrgId(value=TENANT),
            operation=CREATE,
            timestamp=now,
            hashed_key=bytes([0xAA] * 32),
            payload=payload,
            has_inline_data=True,
        )
        return stub.AppendDelta(request, timeout=GRPC_TIMEOUT).sequence


def put(s3: str, key: str, data: bytes) -> requests.Response:
    return requests.put(f"{s3}/default/{key}", data=data, timeout=S3_TIMEOUT)


def get(s3: str, key: str) -> requests.Response:
    return requests.get(f"{s3}/default/{key}", timeout=S3_TIMEOUT)


def put_and_find(addr: str, s3: str, key: str, data: bytes) -> log_pb2.Delta:
    """Stores an object at the node `s3`, and gives the delta that the shard's
    leader at `addr` has of it since. A cluster answers a PUT once enough nodes have
    it on disk, which is a moment before it is in the log (ADR-047).

    The delta can be gone again before this looks, if every node has worked it off
    by then (`I-L4`): then the object is stored once more."""
    before = health(addr).tip
    answer = put(s3, key, data)
    assert answer.status_code == 200, f"PUT {key}: {answer.status_code} {answer.text}"
    new: list[log_pb2.Delta] = []
    deadline = time.monotonic() + scaled(10)
    while not new and time.monotonic() < deadline:
        after = health(addr).tip
        found = read(addr, before + 1, after) if after > before else []
        new = [d for d in found if d.header.operation == CREATE]
        if after > before and not found:
            before = after
            assert put(s3, key, data).status_code == 200, f"PUT {key} once more"
        time.sleep(0 if new else 0.1)
    assert len(new) == 1, f"one object, {len(new)} Create deltas"
    return new[0]
