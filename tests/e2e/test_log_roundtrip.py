"""E2E: what a client writes is in the log, and the log takes nothing else."""

from __future__ import annotations

import grpc
import pytest

from helpers import log
from helpers.cluster import ServerInfo

S3 = "http://127.0.0.1:9000"


@pytest.mark.e2e
def test_an_object_is_in_the_log_and_sealed(kiseki_server: ServerInfo) -> None:
    """Neither the name of an object nor its content can be read in the log."""
    name, data = "a-name-nobody-reads", b"content that nobody reads in the log"
    delta = log.put_and_find(kiseki_server.data_addr, S3, name, data)
    sealed = delta.payload.ciphertext
    assert sealed.startswith(log.SEALED)
    assert name.encode() not in sealed
    assert data not in sealed


@pytest.mark.e2e
def test_the_log_refuses_what_is_not_sealed(kiseki_server: ServerInfo) -> None:
    addr = kiseki_server.data_addr
    before = log.health(addr).tip
    with pytest.raises(grpc.RpcError) as refused:
        log.append(addr, b"not sealed")
    assert refused.value.code() == grpc.StatusCode.INVALID_ARGUMENT
    assert "not sealed" in refused.value.details()
    assert log.health(addr).tip == before


@pytest.mark.e2e
def test_a_shard_in_maintenance_takes_no_writes(kiseki_server: ServerInfo) -> None:
    addr = kiseki_server.data_addr
    log.set_maintenance(addr, True)
    try:
        before = log.health(addr).tip
        refused = log.put(S3, "in-maintenance", b"should fail")
        assert refused.status_code == 503, refused.text
        assert "maintenance" in refused.text
        assert log.health(addr).tip == before
    finally:
        # The other tests use this server too.
        log.set_maintenance(addr, False)
    log.put_and_find(addr, S3, "after-maintenance", b"taken again")
