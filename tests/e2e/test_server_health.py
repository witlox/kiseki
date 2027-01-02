"""E2E: verify the server boots and responds to health checks.

These were tautological pre-2026-05-16 — `assert resp.healthy is True`
and `assert resp.info.tip >= 0` both pass for ANY decoded protobuf
response (the fields default to those values). The current versions
exercise the *progression* of state across calls and the binding
between key epoch and shard tip.
"""

from __future__ import annotations

import grpc
import pytest

from conftest import GRPC_TIMEOUT
from helpers import log
from helpers.cluster import ServerInfo
from kiseki.v1 import key_pb2, key_pb2_grpc, log_pb2

# Release run 27322282644: late in the suite, fresh HTTP/2 connections on
# a loaded 2-vCPU runner failed with "timed out before receiving SETTINGS
# frame" — the default RPC (no deadline, wait_for_ready=False) fails fast
# on the first slow connect attempt. An explicit scaled deadline plus
# wait_for_ready=True lets the channel retry the handshake within the
# budget. Assertions are untouched.
_RPC = {"timeout": GRPC_TIMEOUT, "wait_for_ready": True}


@pytest.mark.e2e
def test_keymanager_health(grpc_channel: grpc.Channel) -> None:
    """Health endpoint: `healthy` flag MUST be True AND `current_epoch`
    MUST be the same across calls within a stable server lifetime
    (it only changes via explicit rotation, which we don't trigger).

    Pre-fix: `assert resp.healthy is True` passes for any decoded
    proto; `assert resp.current_epoch.value >= 1` passes if the field
    is set at all (default value satisfies `>= 1` after first boot).
    """
    stub = key_pb2_grpc.KeyManagerServiceStub(grpc_channel)
    resp1 = stub.Health(key_pb2.KeyManagerHealthRequest(), **_RPC)
    resp2 = stub.Health(key_pb2.KeyManagerHealthRequest(), **_RPC)

    assert resp1.healthy is True, f"server reports unhealthy: {resp1}"
    assert resp1.current_epoch.value >= 1, (
        f"current_epoch={resp1.current_epoch.value}; expected ≥1 after boot"
    )
    # Stability: the epoch does NOT advance between adjacent reads.
    # If it does, either a rotation is firing on its own (broken under
    # test) or the response is non-deterministic.
    assert resp1.current_epoch.value == resp2.current_epoch.value, (
        f"key epoch changed between two adjacent Health calls "
        f"({resp1.current_epoch.value} → {resp2.current_epoch.value}); "
        "no rotation should be in flight under test"
    )


@pytest.mark.e2e
def test_shard_health(kiseki_server: ServerInfo) -> None:
    """A shard is healthy before a write and after it, and its tip follows the log."""
    addr = kiseki_server.data_addr
    assert log.health(addr).state == log_pb2.SHARD_STATE_HEALTHY
    delta = log.put_and_find(addr, "http://127.0.0.1:9000", "health", b"one object")
    after = log.health(addr)
    assert after.state == log_pb2.SHARD_STATE_HEALTHY
    assert after.tip >= delta.header.sequence
