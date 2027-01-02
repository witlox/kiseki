"""E2E: organizations, over gRPC ControlService. Three nodes keep them; one alone keeps none."""

from __future__ import annotations

import sys
import time
from pathlib import Path
from typing import Generator

import grpc
import pytest

sys.path.insert(0, str(Path(__file__).parent / "proto"))

from helpers.cluster import ClusterInfo, ServerInfo, start_cluster, stop_cluster
from kiseki.v1 import common_pb2, control_pb2, control_pb2_grpc

HIPAA, GDPR = 1, 2


@pytest.fixture(scope="module")
def cluster() -> Generator[ClusterInfo, None, None]:
    info = start_cluster()
    yield info
    stop_cluster(info)


def _create(
    cluster: ClusterInfo, ask: control_pb2.CreateOrganizationRequest
) -> control_pb2.CreateOrganizationResponse:
    """Ask the node that leads the control plane. The others refuse."""
    deadline = time.monotonic() + 60
    while True:
        for node in cluster.nodes:
            with grpc.insecure_channel(node.data_addr) as channel:
                stub = control_pb2_grpc.ControlServiceStub(channel)
                try:
                    return stub.CreateOrganization(ask, timeout=30)
                except grpc.RpcError as refused:
                    last = refused
                    if refused.code() not in (
                        grpc.StatusCode.FAILED_PRECONDITION,
                        grpc.StatusCode.UNAVAILABLE,
                    ):
                        raise
        assert time.monotonic() < deadline, f"no node made it: {last}"
        time.sleep(1)


# First: `cluster` takes the ports of the one node, and gives them back at the end.
@pytest.mark.e2e
def test_one_node_alone_keeps_none(kiseki_server: ServerInfo) -> None:
    with grpc.insecure_channel(kiseki_server.data_addr) as channel:
        stub = control_pb2_grpc.ControlServiceStub(channel)
        with pytest.raises(grpc.RpcError) as refused:
            stub.CreateOrganization(
                control_pb2.CreateOrganizationRequest(name="org-alone")
            )
    assert refused.value.code() == grpc.StatusCode.FAILED_PRECONDITION
    assert "keeps no organizations" in refused.value.details()


@pytest.mark.e2e
def test_an_organization_is_on_every_node(cluster: ClusterInfo) -> None:
    ask = control_pb2.CreateOrganizationRequest(
        name="org-e2e-test", compliance_tags=[HIPAA, GDPR]
    )
    tenant = _create(cluster, ask).org_id.value
    for node in cluster.nodes:
        with grpc.insecure_channel(node.data_addr) as channel:
            stub = control_pb2_grpc.ControlServiceStub(channel)
            listed = stub.ListOrganizations(control_pb2.ListOrganizationsRequest())
            named = [o for o in listed.organizations if o.name == "org-e2e-test"]
            assert [o.org_id.value for o in named] == [tenant], node.data_addr
            one = stub.GetOrganization(
                control_pb2.GetOrganizationRequest(
                    org_id=common_pb2.OrgId(value=tenant)
                )
            )
            assert one.name == "org-e2e-test"
            assert sorted(one.compliance_tags) == [HIPAA, GDPR]

    with pytest.raises(grpc.RpcError) as refused:
        _create(cluster, ask)
    assert refused.value.code() == grpc.StatusCode.ALREADY_EXISTS


@pytest.mark.e2e
@pytest.mark.parametrize(
    "what", [{"quota": common_pb2.Quota(iops=1)}, {"dedup_policy": 1}]
)
def test_what_nothing_would_follow_is_refused(
    cluster: ClusterInfo, what: dict[str, object]
) -> None:
    """A tenant's quota is set with SetQuota. It has no dedup policy to choose."""
    ask = control_pb2.CreateOrganizationRequest(name="org-more", **what)
    with pytest.raises(grpc.RpcError) as refused:
        _create(cluster, ask)
    assert refused.value.code() == grpc.StatusCode.UNIMPLEMENTED
