# ADR-041 keys the per-peer connection cap on the peer certificate; the code keys it on IP

**Status:** Resolved (2026-12-20) by fix (b), the code brought to the ADR
under "the earlier ADR wins". Found by the adversary review of D38b S3f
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

## Resolution (2026-12-20)

Fix (b) is taken, because the ADR is the earlier decision. ADR-041 places
the cap after the handshake and says untrusted peers "fail at handshake
regardless". It does not weigh the cost of a handshake flood, and with no
handshake timeout that premise was false: a stalled peer hung rather than
failed. Removing the per-IP cap made that reachable from one host. Idle
sockets held an fd each until `accept` hit EMFILE, and `run` then exited
for good (#474 review F1, corrected from an earlier draft that called the
cost "accepted on purpose"). It is fixed in the same PR:
- a 10 s handshake timeout (`RAFT_HANDSHAKE_TIMEOUT`, the gRPC listeners'
  figure), with test `a_stalled_handshake_is_closed` and mutant
  `ADR041-handshake-timeout`;
- an `accept` error backs off and continues instead of ending `run`. That
  path is untested.

A global bound on in-flight handshakes is not added. With the timeout, one
host holds at most the sockets it can open in 10 s.
- Under mTLS, `handle_one_connection` charges the cap after the handshake,
  keyed on the SHA-256 fingerprint of the verified leaf (`peer_cap_key`).
  An RAII `PeerSlot` releases the slot.
- Plaintext (dev/test only) keeps the address key.
- The loopback exemption is kept unchanged. ADR-041 is silent on it.
- Test `the_per_peer_cap_counts_certificates_not_addresses` failed under
  address keying. Mutants `ADR041-cap-keyed-on-cert`,
  `-cap-limit-inclusive` and `-cap-slot-released` are killed.
- New finding, not fixed: the outbound pool defaults to the same 256 as
  the inbound cap (`raft_pool_size_per_peer` reads
  `RAFT_TRANSPORT_PER_PEER_MAX_DEFAULT`), and the aux mux adds 4
  connections per peer. Each openraft `TcpNetwork` (per group, per
  target) also holds its own connection, outside both pools. One node can
  therefore open 256 + 4 + (groups replicating to that peer) connections
  to a peer whose cap is 256. The pool fills lazily, so in practice it
  rarely gets near that. This held under address keying too. ADR-041's
  F-M5 row uses a cap of 16. The figures need an architect decision
  (owed).
