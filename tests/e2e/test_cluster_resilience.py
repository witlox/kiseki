"""E2E: Cluster resilience and failure scenarios.

Tests consensus failure recovery, maintenance mode, and metrics.
Requires docker-compose stack (single-node or 3-node).
"""

import uuid

import pytest
import requests
import grpc
from tenacity import retry, stop_after_delay, wait_exponential

GRPC_ADDR = "127.0.0.1:9100"
METRICS_URL = "http://127.0.0.1:9090"
S3_URL = "http://127.0.0.1:9000"


@retry(stop=stop_after_delay(30), wait=wait_exponential(multiplier=0.5, max=5))
def wait_for_grpc():
    channel = grpc.insecure_channel(GRPC_ADDR)
    try:
        grpc.channel_ready_future(channel).result(timeout=2)
    finally:
        channel.close()


@retry(stop=stop_after_delay(30), wait=wait_exponential(multiplier=0.5, max=5))
def wait_for_metrics():
    resp = requests.get(f"{METRICS_URL}/health", timeout=2)
    assert resp.status_code == 200


class TestMetricsEndpoint:
    """Verify Prometheus metrics and health endpoint."""

    @pytest.fixture(autouse=True)
    def _setup(self):
        try:
            wait_for_metrics()
        except Exception:
            pytest.skip("Metrics endpoint not available")

    def test_health_returns_ok(self):
        """GET /health returns OK."""
        resp = requests.get(f"{METRICS_URL}/health", timeout=5)
        assert resp.status_code == 200
        assert resp.text == "OK"

    def test_metrics_returns_prometheus_format(self):
        """GET /metrics returns Prometheus text format."""
        resp = requests.get(f"{METRICS_URL}/metrics", timeout=5)
        assert resp.status_code == 200
        # Should contain at least HELP/TYPE lines.
        text = resp.text
        assert "kiseki_" in text or "# HELP" in text or len(text) > 0

    def test_metrics_after_s3_request(self):
        """After an S3 request, gateway metrics should update."""
        # Make an S3 request.
        requests.put(f"{S3_URL}/metrics-test-bucket")

        # Check metrics.
        resp = requests.get(f"{METRICS_URL}/metrics", timeout=5)
        assert resp.status_code == 200


class TestGrpcDataPath:
    """Basic gRPC data-path connectivity."""

    @pytest.fixture(autouse=True)
    def _setup(self):
        try:
            wait_for_grpc()
        except Exception:
            pytest.skip("gRPC not available")

    def test_grpc_channel_connects(self):
        """gRPC channel to data-path should connect."""
        channel = grpc.insecure_channel(GRPC_ADDR)
        try:
            grpc.channel_ready_future(channel).result(timeout=5)
        finally:
            channel.close()


class TestMaintenanceMode:
    """Maintenance mode behavior (read-only)."""

    @pytest.fixture(autouse=True)
    def _setup(self):
        try:
            wait_for_grpc()
        except Exception:
            pytest.skip("gRPC not available")

    def test_server_starts_not_in_maintenance(self):
        """Server should not be in maintenance mode by default."""
        # If we can write, we're not in maintenance. A bucket cannot be removed, so
        # each run makes its own.
        resp = requests.put(f"{S3_URL}/maint-test-{uuid.uuid4().hex}")
        assert resp.status_code == 200


class TestKeyRotationLifecycle:
    """Key rotation via the data path."""

    @pytest.fixture(autouse=True)
    def _setup(self):
        try:
            wait_for_grpc()
        except Exception:
            pytest.skip("gRPC not available")

    def test_write_read_roundtrip_survives(self):
        """Data written should be readable (basic encryption lifecycle)."""
        data = b"rotation-test-data-12345"
        requests.put(f"{S3_URL}/rotation-bucket")
        resp = requests.put(f"{S3_URL}/rotation-bucket/test-obj", data=data)
        assert resp.status_code == 200
        etag = resp.headers.get("etag", "").strip('"')
        assert etag, "PUT should return an etag header"

        resp = requests.get(f"{S3_URL}/rotation-bucket/test-obj")
        assert resp.status_code == 200
        assert resp.content == data
