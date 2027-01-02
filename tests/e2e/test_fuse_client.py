"""E2E: `kiseki-client mount` in a container, through the kernel's /dev/fuse.

Most tests mount a cluster (`--endpoint kiseki://...`); those of the adapter
alone use `--in-memory`, which has no cluster behind it. The container is
privileged, because a mount needs /dev/fuse and SYS_ADMIN.
"""

from __future__ import annotations

import subprocess
from pathlib import Path

import pytest


def _workspace_root() -> Path:
    return Path(__file__).resolve().parents[2]


def _docker_available() -> bool:
    return (
        subprocess.run(
            ["docker", "version", "--format", "{{.Server.Version}}"],
            check=False,
            capture_output=True,
            timeout=5,
        ).returncode
        == 0
    )


FUSE_CLIENT_IMAGE = "kiseki-fuse-client:test"


@pytest.fixture(scope="module")
def fuse_client_image() -> str:
    """Build kiseki-client (release, --features fuse), then build the
    docker image that wraps it. The image is rebuilt every module run
    because the binary mtime changes; docker layer cache makes this
    fast after the first build."""
    root = _workspace_root()
    # 1. Build the binary on the host (matches glibc with Ubuntu 24.04).
    # Three network features compiled in:
    #   `fuse`        — kernel FUSE adapter
    #   `native`      — ADR-042 TCP-framed (kiseki://host:9103, the
    #                   preferred path for FUSE — streaming, pool of
    #                   connections, no HTTP framing tax)
    #   `remote-http` — S3 listener fallback (http://host:9000)
    # The in-memory sandbox path doesn't need either networked feature.
    subprocess.run(
        [
            "cargo",
            "build",
            "--release",
            "-p",
            "kiseki-client",
            "--bin",
            "kiseki-client",
            "--features",
            "fuse remote-http native",
        ],
        cwd=root,
        check=True,
        capture_output=True,
    )
    binary = root / "target" / "release" / "kiseki-client"
    assert binary.exists(), f"kiseki-client not built at {binary}"

    # 2. Build the wrapper image.
    dockerfile = Path(__file__).parent / "Dockerfile.fuse-client"
    subprocess.run(
        [
            "docker",
            "build",
            "-t",
            FUSE_CLIENT_IMAGE,
            "-f",
            str(dockerfile),
            str(root),
        ],
        cwd=root,
        check=True,
        capture_output=True,
    )
    return FUSE_CLIENT_IMAGE


def _run_fuse_script(
    image: str,
    script: str,
    *,
    timeout: int = 60,
    network: str | None = None,
) -> subprocess.CompletedProcess[str]:
    """Run a shell script inside the FUSE-client container with
    /dev/fuse passed through and SYS_ADMIN granted (both required
    for `mount` from inside the container).

    `network` joins the container to a docker network (e.g. the
    cluster's `kiseki_default`) so it can resolve cluster hostnames
    for the remote-http path. None = host-only, fine for the
    in-memory sandbox test.
    """
    cmd = [
        "docker",
        "run",
        "--rm",
        "--privileged",
        "--device",
        "/dev/fuse",
        "--cap-add",
        "SYS_ADMIN",
        "--security-opt",
        "apparmor:unconfined",
    ]
    if network:
        cmd.extend(["--network", network])
    cmd.extend([image, script])
    return subprocess.run(
        cmd,
        check=False,
        capture_output=True,
        text=True,
        timeout=timeout,
    )


@pytest.mark.e2e
def test_fuse_write_read_roundtrip(fuse_client_image: str) -> None:
    """Plain POSIX write+read through the FUSE mount inside docker.

    Validates: kernel→/dev/fuse→KisekiFuse op dispatch (CREATE +
    WRITE + RELEASE + LOOKUP + OPEN + READ + RELEASE), in-memory
    gateway round-trip, attribute consistency. Does NOT validate
    network attachment — see module docstring."""
    if not _docker_available():
        pytest.skip("docker daemon not reachable")

    script = r"""
set -uo pipefail
MNT=/mnt/kiseki
mkdir -p "$MNT"
# Spawn the FUSE daemon against the in-process sandbox. The roundtrip
# only exercises kernel ↔ FUSE plumbing — no real gateway needed.
kiseki-client mount --in-memory --mountpoint "$MNT" --cache-mode bypass --read-write &
DAEMON_PID=$!
trap 'fusermount3 -u "$MNT" 2>/dev/null || true; kill $DAEMON_PID 2>/dev/null || true' EXIT

# Wait until the kernel has wired the FUSE socket. mountpoint(1)
# reports rc=0 only after the mount is live.
for i in $(seq 1 50); do
    if mountpoint -q "$MNT"; then break; fi
    sleep 0.1
done
if ! mountpoint -q "$MNT"; then
    echo 'FUSE mount did not come up'
    exit 1
fi

# Write+read+verify a fixture file.
PAYLOAD='kiseki FUSE e2e payload bytes 0123456789ABCDEF'
echo -n "$PAYLOAD" > "$MNT/fixture.bin"
ACTUAL=$(cat "$MNT/fixture.bin")

if [ "$ACTUAL" != "$PAYLOAD" ]; then
    echo 'MISMATCH'
    echo "expected: $PAYLOAD"
    echo "actual:   $ACTUAL"
    exit 2
fi
echo 'FUSE-ROUNDTRIP-OK'

# Verify readdir surfaces the file.
ls -la "$MNT/"

fusermount3 -u "$MNT"
wait $DAEMON_PID 2>/dev/null || true
"""
    result = _run_fuse_script(fuse_client_image, script, timeout=60)

    if result.returncode != 0:
        pytest.fail(
            f"FUSE roundtrip failed (rc={result.returncode}):\n"
            f"stdout: {result.stdout[-2000:]}\n"
            f"stderr: {result.stderr[-2000:]}"
        )

    assert "FUSE-ROUNDTRIP-OK" in result.stdout, (
        f"FUSE write/read mismatch: stdout={result.stdout[-1000:]}"
    )
    assert "fixture.bin" in result.stdout, (
        f"FUSE readdir missing file: stdout={result.stdout[-1000:]}"
    )


@pytest.mark.e2e
def test_a_file_of_a_mount_is_an_object_in_s3(fuse_client_image: str) -> None:
    """A file written in a mount of the cluster is read at each node over S3, under
    its name, and the mount reads an object that came over S3."""
    if not _docker_available():
        pytest.skip("docker daemon not reachable")

    # Spin up the cluster ourselves (the FUSE test module is
    # standalone — no shared cluster fixture with test_pnfs).
    from helpers.cluster import start_cluster, stop_cluster

    import time

    import requests

    cluster = start_cluster()
    try:
        from_s3 = b"written over S3"
        put = requests.put(
            "http://127.0.0.1:9000/default/from-s3.bin", data=from_s3, timeout=10
        )
        put.raise_for_status()
        script = r"""
set -uo pipefail
MNT=/mnt/kiseki
mkdir -p "$MNT"
kiseki-client mount --endpoint kiseki://kiseki-node1:9103 \
    --mountpoint "$MNT" &
DAEMON_PID=$!
trap 'fusermount3 -u "$MNT" 2>/dev/null || true; kill $DAEMON_PID 2>/dev/null || true' EXIT

for i in $(seq 1 50); do
    if mountpoint -q "$MNT"; then break; fi
    sleep 0.1
done
if ! mountpoint -q "$MNT"; then
    echo 'FUSE mount did not come up'
    exit 1
fi

PAYLOAD='kiseki FUSE-cluster cross-protocol payload bytes!'
echo -n "$PAYLOAD" > "$MNT/cross-test.bin"
ACTUAL=$(cat "$MNT/cross-test.bin")

if [ "$ACTUAL" != "$PAYLOAD" ]; then
    echo 'FUSE-LOCAL-MISMATCH'
    exit 2
fi
if [ "$(cat "$MNT/from-s3.bin")" != 'written over S3' ]; then
    echo 'FUSE-S3-MISMATCH'
    exit 3
fi
echo 'FUSE-LOCAL-OK'

fusermount3 -u "$MNT"
wait $DAEMON_PID 2>/dev/null || true
"""
        result = _run_fuse_script(
            fuse_client_image, script, timeout=60, network="kiseki_default"
        )
        if result.returncode != 0:
            pytest.fail(
                f"FUSE cluster mount failed (rc={result.returncode}):\n"
                f"stdout: {result.stdout[-2000:]}\n"
                f"stderr: {result.stderr[-2000:]}"
            )
        assert "FUSE-LOCAL-OK" in result.stdout, (
            f"FUSE-cluster write/read mismatch: stdout={result.stdout[-1500:]}"
        )

        payload = b"kiseki FUSE-cluster cross-protocol payload bytes!"
        for port in (9000, 9010, 9020):
            url = f"http://127.0.0.1:{port}/default/cross-test.bin"
            for _ in range(20):  # another node may be some seconds behind
                get = requests.get(url, timeout=3)
                if get.status_code == 200:
                    break
                time.sleep(0.5)
            assert (get.status_code, get.content) == (200, payload), port
    finally:
        stop_cluster(cluster)


# ---------------------------------------------------------------------------
# F-2 / F-3 regression pins (2026-05-15 GCP perf-run findings).
#
# F-2: `kiseki-client mount` defaults to read-only, so an operator who
# just runs `kiseki-client mount --endpoint … --mountpoint …` and tries
# to write gets EROFS with no log warning. A filesystem mount that
# defaults RO surprises every other tool in the stack; the RO posture
# should be opt-in via an explicit `--read-only` flag.
#
# F-3: `mountpoint -q` (canonical "is this a mount?" probe) returns exit
# 32 on a kiseki RO FUSE mount even though the mount IS live. Test
# harness scripts and operator scripts both depend on this returning 0
# whenever the mount is up; the RO case must not differ from the RW
# case in how `mountpoint(1)` sees it.
# ---------------------------------------------------------------------------


@pytest.mark.e2e
def test_fuse_default_mount_is_writable(fuse_client_image: str) -> None:
    """F-2 RED: `kiseki-client mount` **without** `--read-write` should
    still allow writes. Today the flag defaults to RO, so the very
    first POSIX write returns EROFS — this test pins the corrected
    default behaviour."""
    if not _docker_available():
        pytest.skip("docker daemon not reachable")

    # No --read-write flag here — that's the whole point of the test.
    script = r"""
set -uo pipefail
MNT=/mnt/kiseki
mkdir -p "$MNT"
kiseki-client mount --in-memory --mountpoint "$MNT" --cache-mode bypass &
DAEMON_PID=$!
trap 'fusermount3 -u "$MNT" 2>/dev/null || true; kill $DAEMON_PID 2>/dev/null || true' EXIT

for i in $(seq 1 50); do
    if mountpoint -q "$MNT"; then break; fi
    sleep 0.1
done
if ! mountpoint -q "$MNT"; then
    echo 'FUSE mount did not come up'
    exit 1
fi

# Without --read-write, today the kernel rejects this with EROFS. The
# corrected default makes the write succeed.
if ! echo -n hello > "$MNT/probe.bin" 2>/tmp/werr; then
    echo "WRITE-FAILED-AS-EROFS"
    cat /tmp/werr
    exit 2
fi
ACTUAL=$(cat "$MNT/probe.bin")
[ "$ACTUAL" = "hello" ] || { echo "BODY-MISMATCH actual=$ACTUAL"; exit 3; }
echo "DEFAULT-MOUNT-IS-RW"

fusermount3 -u "$MNT"
wait $DAEMON_PID 2>/dev/null || true
"""
    result = _run_fuse_script(fuse_client_image, script, timeout=60)

    assert "WRITE-FAILED-AS-EROFS" not in result.stdout, (
        "F-2: default mount is RO; write returned EROFS. The default "
        "must be RW so operators don't have to opt in to writeable "
        f"filesystems. stdout={result.stdout[-1500:]} stderr={result.stderr[-500:]}"
    )
    assert result.returncode == 0, (
        f"F-2: default mount RW probe exited rc={result.returncode}\n"
        f"stdout: {result.stdout[-1500:]}\nstderr: {result.stderr[-500:]}"
    )
    assert "DEFAULT-MOUNT-IS-RW" in result.stdout, (
        f"F-2: did not reach the RW-confirmed marker. stdout={result.stdout[-1500:]}"
    )


@pytest.mark.e2e
def test_mountpoint_q_succeeds_on_ro_fuse_mount(fuse_client_image: str) -> None:
    """F-3 RED: when explicitly mounted read-only via `--read-only`,
    `mountpoint -q /path` must still return 0. Today it returns 32 on
    a kiseki RO FUSE mount (EACCES on the stat() pair), even though
    `/proc/mounts` shows the mount is live. Test/operator scripts that
    gate on `mountpoint -q` see "not mounted" and bail.

    NOTE: until F-2 lands, the equivalent flag is the **absence** of
    `--read-write`. The script below uses that legacy path so this
    test pins F-3 independently of the F-2 fix. Once F-2 lands and a
    `--read-only` flag exists, swap the script.
    """
    if not _docker_available():
        pytest.skip("docker daemon not reachable")

    script = r"""
set -uo pipefail
MNT=/mnt/kiseki-ro
mkdir -p "$MNT"
# No --read-write — under the current default this gives us an RO mount.
kiseki-client mount --in-memory --mountpoint "$MNT" --cache-mode bypass &
DAEMON_PID=$!
trap 'fusermount3 -u "$MNT" 2>/dev/null || true; kill $DAEMON_PID 2>/dev/null || true' EXIT

# Give the FUSE session time to wire up via /proc/mounts.
for i in $(seq 1 50); do
    if grep -q " $MNT " /proc/mounts; then break; fi
    sleep 0.1
done
if ! grep -q " $MNT " /proc/mounts; then
    echo 'FUSE mount never appeared in /proc/mounts'
    cat /proc/mounts
    exit 1
fi

# THIS is the F-3 assertion: mountpoint(1) must agree with /proc/mounts.
if mountpoint -q "$MNT"; then
    echo "MOUNTPOINT-Q-OK"
else
    RC=$?
    echo "MOUNTPOINT-Q-RC=$RC"
    ls -la "$MNT" 2>&1 || true
    cat /proc/mounts | grep "$MNT" || true
    exit 2
fi

fusermount3 -u "$MNT"
wait $DAEMON_PID 2>/dev/null || true
"""
    result = _run_fuse_script(fuse_client_image, script, timeout=60)

    assert "MOUNTPOINT-Q-RC=" not in result.stdout, (
        "F-3: `mountpoint -q` returns non-zero on a kiseki RO FUSE "
        "mount that /proc/mounts confirms is live. The RO mount must "
        "expose the same metadata to `mountpoint(1)` as the RW mount, "
        f"or operator/test scripts that gate on it bail incorrectly. stdout={result.stdout[-1500:]}"
    )
    assert result.returncode == 0, (
        f"F-3: mountpoint-q probe exited rc={result.returncode}\n"
        f"stdout: {result.stdout[-1500:]}\nstderr: {result.stderr[-500:]}"
    )
    assert "MOUNTPOINT-Q-OK" in result.stdout
