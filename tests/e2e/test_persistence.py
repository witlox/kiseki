"""E2E: what was written is there after a restart of the server's container."""

from __future__ import annotations

import subprocess
from pathlib import Path

import pytest
import requests

from helpers import log
from helpers.budgets import S3_TIMEOUT
from helpers.cluster import ServerInfo, _wait_for_ready, _wait_for_s3

WORKSPACE = Path(__file__).resolve().parents[2]
S3 = "http://127.0.0.1:9000"


@pytest.mark.e2e
def test_an_object_survives_a_restart(kiseki_server: ServerInfo) -> None:
    addr = kiseki_server.data_addr
    data = b"here before and after the restart"
    written = log.put_and_find(addr, S3, "persistent", data)
    seq = written.header.sequence

    subprocess.run(
        ["docker", "compose", "restart", "kiseki-server"],
        cwd=WORKSPACE,
        check=True,
        capture_output=True,
    )
    _wait_for_ready(addr)
    _wait_for_s3("127.0.0.1")

    [delta] = log.read(addr, seq, seq)
    assert delta.payload.ciphertext == written.payload.ciphertext
    answer = requests.get(f"{S3}/default/persistent", timeout=S3_TIMEOUT)
    assert (answer.status_code, answer.content) == (200, data)
