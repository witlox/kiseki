"""E2E: 3-node Raft cluster — the log of each node + Docker container restart.

The BDD `ClusterHarness` (crates/kiseki-acceptance) covers the
S3-client view of cluster behavior using process-kill failover. This
file's remaining tests cover what BDD genuinely can't:

  * What is in the log of each node (gRPC `LogService.ReadDeltas`) — BDD
    asks the S3 / NFS gateways, not the log.
  * Docker-container failover — `docker compose stop` re-associates
    the virtual NIC and re-resolves DNS hostnames; a process kill
    inside one host does not.
  * The no-follower-forwarding invariant (kiseki-log/src/raft/openraft_store.rs:344
    collapses ForwardToLeader → LeaderUnavailable). Test_follower_rejects_writes
    is the canonical witness that this is intentional.

Trivial health / leader-discovery tests removed — see ClusterHarness's
`given_3_node_cluster` step for the equivalent assertion.

Requires docker compose. Run with:
    pytest tests/e2e/test_multi_node.py -v
"""

from __future__ import annotations

import subprocess
import sys
import time
from pathlib import Path
from typing import Generator

import grpc
import pytest

sys.path.insert(0, str(Path(__file__).parent / "proto"))

from conftest import BOOTSTRAP_SHARD_UUID
from helpers import log
from helpers.budgets import scaled
from helpers.cluster import (
    ClusterInfo,
    _wait_for_ready,
    start_cluster,
    stop_cluster,
    stop_node,
    start_node,
)
from kiseki.v1 import common_pb2, log_pb2, log_pb2_grpc


COMPOSE_FILE = "docker-compose.3node.yml"

# NodeId → host:port mapping (matches docker-compose.3node.yml port
# forwards: node1=9100, node2=9110, node3=9120).
NODE_ADDRS = {
    1: "127.0.0.1:9100",
    2: "127.0.0.1:9110",
    3: "127.0.0.1:9120",
}

# The S3 listener of each node.
NODE_S3 = {
    1: "http://127.0.0.1:9000",
    2: "http://127.0.0.1:9010",
    3: "http://127.0.0.1:9020",
}

# NodeId → docker compose service name.
NODE_SERVICES = {
    1: "kiseki-node1",
    2: "kiseki-node2",
    3: "kiseki-node3",
}


@pytest.fixture(scope="module")
def cluster() -> Generator[ClusterInfo, None, None]:
    """Boot the 3-node cluster and yield connection info."""
    info = start_cluster(COMPOSE_FILE)
    # Give Raft time to elect a leader (election timeout is 1.5-3s).
    time.sleep(5)
    yield info
    stop_cluster(info)


def _find_leader(nodes: list) -> tuple[int, str]:
    """Discover the current Raft leader for the bootstrap shard.

    Returns (node_id, addr) of the leader. Retries for up to 15 seconds
    to handle ongoing elections.
    """
    for attempt in range(30):
        for node in nodes:
            try:
                channel = grpc.insecure_channel(node.data_addr)
                stub = log_pb2_grpc.LogServiceStub(channel)
                resp = stub.ShardHealth(
                    log_pb2.ShardHealthRequest(
                        shard_id=common_pb2.ShardId(value=BOOTSTRAP_SHARD_UUID),
                    )
                )
                channel.close()
                if resp.info and resp.info.leader and resp.info.leader.value > 0:
                    leader_id = resp.info.leader.value
                    leader_addr = NODE_ADDRS.get(leader_id, node.data_addr)
                    return (leader_id, leader_addr)
            except grpc.RpcError:
                continue
        time.sleep(0.5)
    pytest.fail("no leader elected within 15 seconds")


def _find_leader_with_retry(nodes: list, exclude_id: int | None = None) -> tuple[int, str]:
    """Find leader, optionally excluding a known-dead node ID."""
    for attempt in range(30):
        for node in nodes:
            try:
                channel = grpc.insecure_channel(node.data_addr)
                stub = log_pb2_grpc.LogServiceStub(channel)
                resp = stub.ShardHealth(
                    log_pb2.ShardHealthRequest(
                        shard_id=common_pb2.ShardId(value=BOOTSTRAP_SHARD_UUID),
                    )
                )
                channel.close()
                if resp.info and resp.info.leader and resp.info.leader.value > 0:
                    leader_id = resp.info.leader.value
                    if exclude_id and leader_id == exclude_id:
                        continue
                    leader_addr = NODE_ADDRS.get(leader_id)
                    if leader_addr:
                        return (leader_id, leader_addr)
            except grpc.RpcError:
                continue
        time.sleep(0.5)
    pytest.fail("no leader elected within 15 seconds")


# --- Tests ---
#
# Removed (BDD covers via `Given a 3-node kiseki cluster` + readiness probe):
#   * test_all_nodes_healthy
#   * test_leader_elected


def _wait_for_delta(node_id: int, leader_id: int, seq: int, sealed: bytes) -> None:
    """Until the log of a node has come to the delta, and has it with the same bytes.

    A delta leaves the log of every node once all of them have worked it off
    (`I-L4`), and that may be before this looks. Then the leader no longer has it
    either; a node that lacks what the leader has is at fault."""
    deadline = time.monotonic() + scaled(10)
    tip, found = 0, []
    while time.monotonic() < deadline:
        try:
            tip = log.health(NODE_ADDRS[node_id]).tip
            found = [d.payload.ciphertext for d in log.read(NODE_ADDRS[node_id], seq, seq)]
            if found or (tip >= seq and not log.read(NODE_ADDRS[leader_id], seq, seq)):
                break
        except grpc.RpcError:
            pass
        time.sleep(0.2)
    else:
        pytest.fail(f"node {node_id} is at {tip} and has no delta {seq}, which its leader has")
    assert found in ([sealed], []), f"delta {seq} at node {node_id}"


def _wait_for_object(node_id: int, key: str, data: bytes) -> None:
    """Until a node answers a GET with what was stored."""
    deadline = time.monotonic() + scaled(10)
    answer = log.get(NODE_S3[node_id], key)
    while answer.status_code != 200 and time.monotonic() < deadline:
        time.sleep(0.2)
        answer = log.get(NODE_S3[node_id], key)
    assert (answer.status_code, answer.content) == (200, data), f"{key} at node {node_id}"


@pytest.mark.e2e
def test_cross_node_replication(cluster: ClusterInfo) -> None:
    """Each node has in its log what was written at the leader, byte for byte."""
    leader_id, leader_addr = _find_leader(cluster.nodes)
    delta = log.put_and_find(leader_addr, NODE_S3[leader_id], "replicated", b"to all")
    for node_id in NODE_ADDRS:
        _wait_for_delta(node_id, leader_id, delta.header.sequence, delta.payload.ciphertext)


@pytest.mark.e2e
def test_follower_rejects_writes(cluster: ClusterInfo) -> None:
    """A node that does not lead the shard appends nothing that another node sends it."""
    leader_id, leader_addr = _find_leader(cluster.nodes)
    # It is sealed, so that what refuses it is not the check of that.
    stored = log.put_and_find(leader_addr, NODE_S3[leader_id], "to-append-again", b"once")
    payload = stored.payload.ciphertext
    for node_id in NODE_ADDRS.keys() - {leader_id}:
        with pytest.raises(grpc.RpcError) as refused:
            log.append(NODE_ADDRS[node_id], payload)
        assert refused.value.code() == grpc.StatusCode.UNAVAILABLE, refused.value
    deltas = log.read(leader_addr, stored.header.sequence, log.health(leader_addr).tip)
    assert [d.payload.ciphertext for d in deltas].count(payload) == 1


@pytest.mark.e2e
def test_leader_failover(cluster: ClusterInfo) -> None:
    """The leader's container stops: another node leads, has what was written
    before, and takes writes. The old leader comes back and catches up."""
    leader_id, leader_addr = _find_leader(cluster.nodes)
    before = log.put_and_find(leader_addr, NODE_S3[leader_id], "before", b"before")

    # Stop the leader.
    leader_service = NODE_SERVICES[leader_id]
    stop_node(COMPOSE_FILE, leader_service)

    # Wait for new leader election (timeout is 1.5-3s + some margin).
    time.sleep(5)

    # Find the new leader among surviving nodes.
    surviving_nodes = [n for n in cluster.nodes if n.data_addr != leader_addr]
    new_leader_id, new_leader_addr = _find_leader_with_retry(surviving_nodes, exclude_id=leader_id)
    assert new_leader_id != leader_id, "old leader should not be the new leader"

    after = log.put_and_find(
        new_leader_addr, NODE_S3[new_leader_id], "after", b"after"
    )
    _wait_for_object(new_leader_id, "before", b"before")

    # Restart the old leader.
    start_node(COMPOSE_FILE, leader_service)
    _wait_for_ready(leader_addr)

    for delta in (before, after):
        _wait_for_delta(
            leader_id, new_leader_id, delta.header.sequence, delta.payload.ciphertext
        )
    _wait_for_object(leader_id, "before", b"before")
    _wait_for_object(leader_id, "after", b"after")
