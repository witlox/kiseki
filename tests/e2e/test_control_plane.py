"""E2E: control plane — create organization via gRPC ControlService."""

from __future__ import annotations

import sys
from pathlib import Path

import grpc
import pytest

sys.path.insert(0, str(Path(__file__).parent / "proto"))

from helpers.cluster import ServerInfo
from kiseki.v1 import common_pb2, control_pb2, control_pb2_grpc


@pytest.mark.e2e
def test_create_and_list_organization(kiseki_server: ServerInfo) -> None:
    """Create an organization via ControlService, then list it."""
    channel = grpc.insecure_channel(kiseki_server.data_addr)
    stub = control_pb2_grpc.ControlServiceStub(channel)
    resp = stub.CreateOrganization(
        control_pb2.CreateOrganizationRequest(name="org-e2e-test")
    )
    assert resp.org_id.value != ""
    list_resp = stub.ListOrganizations(control_pb2.ListOrganizationsRequest())
    assert "org-e2e-test" in [o.name for o in list_resp.organizations]
    channel.close()


@pytest.mark.e2e
def test_one_node_keeps_no_compliance_tags(kiseki_server: ServerInfo) -> None:
    """A node by itself has no control plane, so it says so and creates nothing."""
    channel = grpc.insecure_channel(kiseki_server.data_addr)
    stub = control_pb2_grpc.ControlServiceStub(channel)
    with pytest.raises(grpc.RpcError) as refused:
        stub.CreateOrganization(
            control_pb2.CreateOrganizationRequest(
                name="org-with-tags", compliance_tags=[1, 2]
            )
        )
    assert refused.value.code() == grpc.StatusCode.FAILED_PRECONDITION
    list_resp = stub.ListOrganizations(control_pb2.ListOrganizationsRequest())
    assert "org-with-tags" not in [o.name for o in list_resp.organizations]
    channel.close()


@pytest.mark.e2e
def test_quota_at_creation_is_refused(kiseki_server: ServerInfo) -> None:
    """A tenant's quota is set with SetQuota."""
    channel = grpc.insecure_channel(kiseki_server.data_addr)
    stub = control_pb2_grpc.ControlServiceStub(channel)
    with pytest.raises(grpc.RpcError) as refused:
        stub.CreateOrganization(
            control_pb2.CreateOrganizationRequest(
                name="org-quota-test", quota=common_pb2.Quota(iops=1)
            )
        )
    assert refused.value.code() == grpc.StatusCode.UNIMPLEMENTED
    channel.close()


@pytest.mark.e2e
def test_get_organization(kiseki_server: ServerInfo) -> None:
    """Create and retrieve an organization by ID."""
    channel = grpc.insecure_channel(kiseki_server.data_addr)
    stub = control_pb2_grpc.ControlServiceStub(channel)

    # Create.
    create_resp = stub.CreateOrganization(
        control_pb2.CreateOrganizationRequest(
            name="org-get-test",
        )
    )
    org_id = create_resp.org_id.value

    # Get.
    org = stub.GetOrganization(
        control_pb2.GetOrganizationRequest(
            org_id=common_pb2.OrgId(value=org_id),
        )
    )
    assert org.name == "org-get-test"
    assert org.org_id.value == org_id

    channel.close()


@pytest.mark.e2e
@pytest.mark.skip(
    reason="ListProjects RPC + ListProjectsRequest/Response messages "
    "are not yet defined in control.proto. The test exercises a "
    "verification path that depends on that RPC; un-skip once it ships "
    "(see control.proto §Project RPCs)."
)
def test_create_project_within_org(kiseki_server: ServerInfo) -> None:
    """Create a project within an organization, verify persistence
    via ListProjects (org-scoped). Pre-fix the test asserted only that
    `project_id is not None` — a tautological check on any decoded
    proto; the project could have failed to bind to the org and the
    test still passed.
    """
    channel = grpc.insecure_channel(kiseki_server.data_addr)
    stub = control_pb2_grpc.ControlServiceStub(channel)

    org_resp = stub.CreateOrganization(
        control_pb2.CreateOrganizationRequest(
            name="org-project-test",
        )
    )
    org_id = org_resp.org_id.value

    proj_resp = stub.CreateProject(
        control_pb2.CreateProjectRequest(
            org_id=common_pb2.OrgId(value=org_id),
            name="proj-clinical",
        )
    )
    proj_id = proj_resp.project_id.value
    assert proj_id, "CreateProject returned an empty project_id"

    # Post-condition: the project must be visible inside the org's
    # project list. Without this, a regression that returned a stale
    # project_id without persisting the binding would slip through.
    list_resp = stub.ListProjects(
        control_pb2.ListProjectsRequest(org_id=common_pb2.OrgId(value=org_id))
    )
    project_names = [p.name for p in list_resp.projects]
    assert "proj-clinical" in project_names, (
        f"created project not visible in ListProjects(org={org_id}); "
        f"got names={project_names}"
    )
    matched = next(p for p in list_resp.projects if p.name == "proj-clinical")
    assert matched.project_id.value == proj_id, (
        "ListProjects returned a different project_id than CreateProject: "
        f"create={proj_id}, list={matched.project_id.value}"
    )

    channel.close()
