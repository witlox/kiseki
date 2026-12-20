# ADR-041 keys the per-peer connection cap on the peer certificate; the code keys it on IP

**Status:** Open (2026-12-20). Found by the adversary review of D38b S3f
(PR #468), as a pre-existing finding that S3f did not cause.

**Layer:** ADR-041 and the code disagree. This file does not decide which
one is wrong. It records the disagreement and what each side says.

## What each side says

- **ADR-041**, §"Per-peer connection cap (gate-1 F-M5)":
  - The accept loop "tracks active connection count per peer cert
    fingerprint in a small `DashMap<CertFingerprint, AtomicU32>`".
  - Connections over the cap "are closed immediately after TLS
    handshake (so the cert is verified before the cap kicks in)".
  - The F-M5 test row says "17 connections from same peer cert".
- **The code**, `crates/kiseki-raft/src/tcp_transport.rs`, in
  `RaftRpcListener::run`:
  - It keys the cap on `peer_addr.ip().to_string()` (the `peer_key`
    binding) in `active_per_peer: DashMap<String, AtomicU32>`.
  - It skips the cap for loopback.
  - No certificate fingerprint is involved. The connection's leaf
    certificate was captured only for the authenticated aux dispatch,
    which S3f removed, and it never fed the cap.

## Consequence

- Two nodes behind one NAT address share one cap.
- One node that reconnects from several addresses gets several caps.
- Whether the cap check runs before or after the TLS handshake was **not
  checked** for this file.

## Owed

An architect decision on one of two fixes:
- (a) amend ADR-041 to describe the IP-keyed cap and its loopback
  exemption; or
- (b) key the cap on the authenticated fabric identity after the
  handshake, as the ADR describes.

Under "the earlier ADR wins", (b) is the default unless there is a reason
to prefer IP keying. One such reason: an IP cap also limits unauthenticated
connection floods, before any handshake cost.
