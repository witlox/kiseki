# Transport: no revocation check; Raft is plaintext; S3/NFS fall back to plaintext

**Status** (2027-01-02): **closed.** GH #339 is closed.

**Earlier status** (2026-12-26): **built when TLS is configured** (`I-Auth1`, WIRED):
every listener applies the revocation list, Raft runs over TLS with the
storage node's role, and no listener falls back to plaintext. GH #339 is still
open. What follows is of 2026-12-15.

**Update 2026-12-16: partly fixed.** One helper, `runtime.rs::listener_tls`,
now builds the TLS config for the S3, NFS, pNFS DS and fabric TCP-framed
listeners. It reads `KISEKI_CRL_PATH` and returns an error instead of
`None`, so these listeners check revocation and none falls back to
plaintext; a node whose TLS material or CRL cannot be read does not start.
Evidence: two `@lemma:I-Auth1` scenarios in `authentication.feature`, and
a mutant that drops the CRL was killed. The same day the data-path and
advisory gRPC listeners moved off tonic's `ServerTlsConfig` (which takes
no CRL) to a rustls acceptor built by the same helper
(`kiseki-server/src/grpc_tls.rs`). Still open: TLS on the Raft listener
and the advisory TCP stream, TLS on the native TCP-framed binding, and
the CRL on the keyserver's gRPC listener.

**Update 2026-12-16 (later): Raft is mTLS.** With TLS configured, every
Raft group and aux channel on a storage node uses mTLS that requires the
storage-node role and applies the CRL (`kiseki-raft::install_cluster_tls`,
installed by `runtime.rs::install_raft_tls`). Scenario "The Raft port
speaks only mTLS with storage-node certificates" was red before (the
plaintext port could not complete a handshake); a mutant that drops the
role check was killed by its tenant-certificate step. Still open, and
marked UNBUILT by owner decision: advisory-stream TLS, native TCP-framed
TLS, the keyserver's gRPC CRL.

**Date**: 2026-12-15
**From**: implementer (enforcement-parity Phase 24, steps 3–4)
**To**: architect (transport security, ADR-038)
**Severity**: **High** — authenticated transport is not enforced between nodes.

---

## What is wrong

`KISEKI_CRL_PATH` is parsed and never read; the Raft listener is built with `RaftRpcListener::new(addr, None)` and `set_tls_acceptor` has no caller; S3 and NFS accept plaintext under the documented downgrade knobs.

**Added 2026-12-15 (read, Phase 24 step 0):** the fabric TCP-framed
listener fails open. When `build_fabric_tls_server_config` fails, the
runtime logs a warning and binds the listener in **plaintext**
(`crates/kiseki-server/src/runtime.rs:3482`, HEAD, "TLS build failed,
falling back to plaintext"), on a cluster configured for mTLS. It must
refuse to start the listener instead. Not run.

## Obligation rows

From `specs/architecture/enforcement-map.md` (rows naming #339):

- `I-Auth1` — clause (N), verdict UNBUILT

## Which layer is wrong

Code. `I-Auth1` is Confirmed.

## Failing test owed

A scenario that presents a revoked certificate and requires refusal; one that requires Raft traffic to be TLS. Both fail today.

## Decision owed

Whether the plaintext fallbacks stay as documented downgrades or are removed, and the CRL source of record.

## Vault tenant-KMS provider speaks plaintext HTTP only (found 2026-12-16)

`crates/kiseki-keymanager/src/vault_provider.rs` (ADR-028, feature
`kms-vault`, off by default) accepts only `http://` endpoints
(`parse_endpoint`: "Only HTTP is supported for the raw TCP path") and
sends wrap/unwrap requests, tenant key material included, over a raw
`TcpStream`. Its `tls_ca_pem` field is declared and never read. Not live
today: no production code calls `TenantKmsProvider`. It must not be
enabled before it speaks TLS. Found while checking that external KMS
providers do not touch #109: ADR-028 externalizes only the tenant KEK
layer and leaves the system key manager (ADR-007) unchanged. GH #345;
the providers having no production caller is GH #346.

**Closed 2027-01-01.** That client is gone. The one that the server has now asks over TLS 1.3
only, and only who the authority vouches for that the tenant gave (ADR-028, P5).
