//! pNFS (parallel NFS) layout support.
//!
//! Implements file-level layout delegation per RFC 5661/5663.
//! Clients can perform direct I/O to storage devices after
//! obtaining a layout from the metadata server.
//!
//! ADR-038 introduces a Flexible Files Layout (RFC 8435) replacement
//! for the legacy in-memory `LayoutManager` below. The new types
//! ([`PnfsFileHandle`] and friends) live in this module from Phase 15a
//! onwards. The legacy types are retained until Phase 15b replaces
//! `op_layoutget` with the new flow.

use aws_lc_rs::{constant_time, hmac};
use kiseki_common::ids::{CompositionId, NamespaceId, OrgId};
use kiseki_common::locks::LockOrDie;

// =============================================================================
// pNFS File Handle (ADR-038 §D4.3)
// =============================================================================

/// Domain-separation tag prepended to the MAC input.
/// Spec: ADR-038 §D4.3.
pub const PNFS_FH_MAC_DOMAIN: &[u8] = b"kiseki/pnfs-fh/v1\x00";

/// Wire size of an encoded `PnfsFileHandle`: 60-byte payload + 16-byte MAC.
/// RFC 5661 §5 `NFS4_FHSIZE` max is 128 — well under the cap.
pub const PNFS_FH_BYTES: usize = 76;

/// RFC 8435 §5.1 — `ff_ioflags4` flag bits.
///
/// Kiseki's FFL is *tightly coupled* per ADR-038 §D3 (the MDS owns the
/// stateid; DS access piggybacks on the same session/identity), which
/// means clients SHOULD NOT issue `LAYOUTCOMMIT` on close. We advertise
/// this by setting `FF_FLAGS_NO_LAYOUTCOMMIT` (bit 0) in `ffl_flags`.
pub const FF_FLAGS_NO_LAYOUTCOMMIT: u32 = 0x0000_0001;
/// RFC 8435 §5.1 — clients SHOULD NOT fall back to MDS-mediated I/O
/// on DS errors. Not currently emitted; sentinel for future use.
pub const FF_FLAGS_NO_IO_THRU_MDS: u32 = 0x0000_0002;
/// RFC 8435 §5.1 — DS cannot serve READ I/O. Not currently emitted.
pub const FF_FLAGS_NO_READ_IO: u32 = 0x0000_0004;

/// Size of the unsigned payload (everything except the MAC).
pub const PNFS_FH_PAYLOAD_BYTES: usize = 60;

/// MAC truncation length per ADR-038 §D4.3 (NIST SP 800-107 §5.1).
pub const PNFS_FH_MAC_BYTES: usize = 16;

/// pNFS-DS file handle. Self-authenticating: the MDS constructs it
/// at LAYOUTGET time with a MAC over its fields; each DS validates
/// the MAC on every op. Stateless on the DS side (I-PN2).
///
/// Spec: ADR-038 §D4 (auth, including §D4.3 wire encoding),
/// §D5 (encryption boundary).
/// Invariants: I-PN1, I-PN2, I-PN3.
///
/// Wire layout (76 bytes total, big-endian for integers, raw UUID
/// bytes for IDs):
///
/// ```text
///   offset  size  field
///        0    16  tenant_id        (uuid::Uuid bytes)
///       16    16  namespace_id     (uuid::Uuid bytes)
///       32    16  composition_id   (uuid::Uuid bytes)
///       48     4  stripe_index     (u32 BE)
///       52     8  expiry_ms        (u64 BE, ms since Unix epoch)
///       60    16  mac              (HMAC-SHA256(K_layout, ...) truncated to 16)
/// ```
///
/// MAC input is `b"kiseki/pnfs-fh/v1\0" || bytes[0..60]`. The
/// domain-separation tag prevents cross-purpose use of `K_layout`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PnfsFileHandle {
    /// Owning tenant — bound into the MAC so cross-tenant fh4
    /// substitution fails MAC verification.
    pub tenant_id: OrgId,
    /// Namespace the layout was issued for.
    pub namespace_id: NamespaceId,
    /// Composition this stripe references.
    pub composition_id: CompositionId,
    /// 0-based stripe index within the composition.
    pub stripe_index: u32,
    /// Wall-clock expiry as ms since Unix epoch. DS rejects after this.
    pub expiry_ms: u64,
    /// Truncated HMAC-SHA256 over the domain-separated payload.
    pub mac: [u8; PNFS_FH_MAC_BYTES],
}

/// `K_layout`: per-cluster MAC key for fh4 authentication.
///
/// Spec: ADR-038 §D4.1 — `K_layout = HKDF-SHA256(master_key,
/// salt=cluster_id_bytes, info=b"kiseki/pnfs-fh/v1")`.
///
/// Wrapped to make accidental copies surface in code review.
#[derive(Clone)]
pub struct PnfsFhMacKey(zeroize::Zeroizing<[u8; 32]>);

impl PnfsFhMacKey {
    /// Construct from raw bytes (test seam; production uses
    /// [`derive_pnfs_fh_mac_key`]).
    #[must_use]
    pub fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(zeroize::Zeroizing::new(bytes))
    }

    fn material(&self) -> &[u8; 32] {
        &self.0
    }
}

/// Derive `K_layout` from the cluster master key + cluster id.
///
/// Spec: ADR-038 §D4.1.
#[must_use]
pub fn derive_pnfs_fh_mac_key(master_key: &[u8; 32], cluster_id: &[u8; 16]) -> PnfsFhMacKey {
    use aws_lc_rs::hkdf::{Salt, HKDF_SHA256};

    let salt = Salt::new(HKDF_SHA256, cluster_id);
    let prk = salt.extract(master_key);

    let mut out = zeroize::Zeroizing::new([0u8; 32]);
    let okm = prk
        .expand(&[PNFS_FH_MAC_DOMAIN], HkdfLen32)
        .expect("HKDF-SHA256 expand of 32 bytes is always within length bounds");
    okm.fill(&mut *out)
        .expect("HKDF fill into a 32-byte buffer cannot fail");
    PnfsFhMacKey(out)
}

struct HkdfLen32;
impl aws_lc_rs::hkdf::KeyType for HkdfLen32 {
    fn len(&self) -> usize {
        32
    }
}

impl PnfsFileHandle {
    /// Build a `PnfsFileHandle` and compute its MAC.
    /// Used by the MDS at LAYOUTGET time.
    #[must_use]
    pub fn issue(
        key: &PnfsFhMacKey,
        tenant_id: OrgId,
        namespace_id: NamespaceId,
        composition_id: CompositionId,
        stripe_index: u32,
        expiry_ms: u64,
    ) -> Self {
        let payload = encode_payload(
            tenant_id,
            namespace_id,
            composition_id,
            stripe_index,
            expiry_ms,
        );
        let mac = compute_mac(key, &payload);
        Self {
            tenant_id,
            namespace_id,
            composition_id,
            stripe_index,
            expiry_ms,
            mac,
        }
    }

    /// Encode this handle into its on-the-wire 76-byte representation.
    #[must_use]
    pub fn encode(&self) -> [u8; PNFS_FH_BYTES] {
        let payload = encode_payload(
            self.tenant_id,
            self.namespace_id,
            self.composition_id,
            self.stripe_index,
            self.expiry_ms,
        );
        let mut out = [0u8; PNFS_FH_BYTES];
        out[..PNFS_FH_PAYLOAD_BYTES].copy_from_slice(&payload);
        out[PNFS_FH_PAYLOAD_BYTES..].copy_from_slice(&self.mac);
        out
    }

    /// Decode from on-the-wire bytes. Length-checked only. The MAC
    /// is parsed but **not** validated — callers must call
    /// [`PnfsFileHandle::validate`] before honoring the handle.
    pub fn decode(bytes: &[u8]) -> Result<Self, FhDecodeError> {
        if bytes.len() != PNFS_FH_BYTES {
            return Err(FhDecodeError::WrongLength {
                expected: PNFS_FH_BYTES,
                got: bytes.len(),
            });
        }
        let tenant_id = OrgId(uuid_from_slice(&bytes[0..16]));
        let namespace_id = NamespaceId(uuid_from_slice(&bytes[16..32]));
        let composition_id = CompositionId(uuid_from_slice(&bytes[32..48]));
        let stripe_index = u32::from_be_bytes(bytes[48..52].try_into().expect("4 bytes"));
        let expiry_ms = u64::from_be_bytes(bytes[52..60].try_into().expect("8 bytes"));
        let mut mac = [0u8; PNFS_FH_MAC_BYTES];
        mac.copy_from_slice(&bytes[PNFS_FH_PAYLOAD_BYTES..]);
        Ok(Self {
            tenant_id,
            namespace_id,
            composition_id,
            stripe_index,
            expiry_ms,
            mac,
        })
    }

    /// Validate that:
    /// 1. the MAC matches `key`, AND
    /// 2. `expiry_ms > now_ms`.
    ///
    /// Constant-time MAC compare per I-PN1.
    pub fn validate(&self, key: &PnfsFhMacKey, now_ms: u64) -> Result<(), FhValidateError> {
        let payload = encode_payload(
            self.tenant_id,
            self.namespace_id,
            self.composition_id,
            self.stripe_index,
            self.expiry_ms,
        );
        let expected = compute_mac(key, &payload);
        if constant_time::verify_slices_are_equal(&self.mac, &expected).is_err() {
            return Err(FhValidateError::MacMismatch);
        }
        if self.expiry_ms <= now_ms {
            return Err(FhValidateError::Expired {
                expiry_ms: self.expiry_ms,
                now_ms,
            });
        }
        Ok(())
    }
}

fn encode_payload(
    tenant_id: OrgId,
    namespace_id: NamespaceId,
    composition_id: CompositionId,
    stripe_index: u32,
    expiry_ms: u64,
) -> [u8; PNFS_FH_PAYLOAD_BYTES] {
    let mut out = [0u8; PNFS_FH_PAYLOAD_BYTES];
    out[0..16].copy_from_slice(tenant_id.0.as_bytes());
    out[16..32].copy_from_slice(namespace_id.0.as_bytes());
    out[32..48].copy_from_slice(composition_id.0.as_bytes());
    out[48..52].copy_from_slice(&stripe_index.to_be_bytes());
    out[52..60].copy_from_slice(&expiry_ms.to_be_bytes());
    out
}

fn compute_mac(
    key: &PnfsFhMacKey,
    payload: &[u8; PNFS_FH_PAYLOAD_BYTES],
) -> [u8; PNFS_FH_MAC_BYTES] {
    let hmac_key = hmac::Key::new(hmac::HMAC_SHA256, key.material());
    let mut ctx = hmac::Context::with_key(&hmac_key);
    ctx.update(PNFS_FH_MAC_DOMAIN);
    ctx.update(payload);
    let tag = ctx.sign();
    let mut out = [0u8; PNFS_FH_MAC_BYTES];
    out.copy_from_slice(&tag.as_ref()[..PNFS_FH_MAC_BYTES]);
    out
}

fn uuid_from_slice(b: &[u8]) -> uuid::Uuid {
    let mut arr = [0u8; 16];
    arr.copy_from_slice(b);
    uuid::Uuid::from_bytes(arr)
}

/// Failure modes from [`PnfsFileHandle::decode`].
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum FhDecodeError {
    /// Wire-format length did not match `PNFS_FH_BYTES`.
    #[error("expected {expected}-byte fh4, got {got}")]
    WrongLength {
        /// Required size (`PNFS_FH_BYTES` = 76).
        expected: usize,
        /// Length actually received from the wire.
        got: usize,
    },
}

/// Failure modes from [`PnfsFileHandle::validate`]. Callers translate
/// either variant into `NFS4ERR_BADHANDLE` on the wire (I-PN1).
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum FhValidateError {
    /// HMAC over the payload did not match the per-cluster MAC key.
    /// Indicates forgery or a key-rotation gap.
    #[error("MAC mismatch — fh4 forged or computed under a different key")]
    MacMismatch,
    /// Wall-clock expiry has passed (or exactly matches `now_ms`).
    #[error("fh4 expired (expiry_ms={expiry_ms}, now_ms={now_ms})")]
    Expired {
        /// Expiry stamp encoded in the fh4.
        expiry_ms: u64,
        /// Current wall-clock used by the validator.
        now_ms: u64,
    },
}

// =============================================================================
// MDS Layout Manager (Phase 15b — ADR-038 §D6)
// =============================================================================

/// I/O mode for a layout. RFC 5661 §18.43 LAYOUTIOMODE4.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LayoutIoMode {
    /// `LAYOUTIOMODE4_READ` = 1
    Read,
    /// `LAYOUTIOMODE4_RW` = 2
    ReadWrite,
}

/// One stripe in a Flexible Files layout. RFC 8435 §5.1.
#[derive(Clone, Debug)]
pub struct FlexFileStripe {
    /// Byte offset in the composition.
    pub offset: u64,
    /// Stripe length in bytes.
    pub length: u64,
    /// I/O mode this stripe was issued for.
    pub iomode: LayoutIoMode,
    /// Per-stripe file handle the DS will receive.
    pub fh: PnfsFileHandle,
    /// Network address of the DS for this stripe (e.g. "10.0.0.11:2052").
    pub ds_addr: String,
    /// `deviceid4` for this stripe — opaque key into `GETDEVICEINFO`.
    pub device_id: [u8; 16],
}

/// Server-side layout cache entry. Spec: I-PN4, I-PN8.
#[derive(Clone, Debug)]
pub struct ServerLayout {
    /// Composition this layout is bound to.
    pub composition_id: CompositionId,
    /// Stripes covering the requested byte range.
    pub stripes: Vec<FlexFileStripe>,
    /// Layout state id (RFC 5661 §3.3.12).
    pub stateid: [u8; 16],
    /// Wall-clock issuance time in ms since Unix epoch.
    pub issued_at_ms: u64,
    /// TTL in ms — eviction at `issued_at_ms + ttl_ms`.
    pub ttl_ms: u64,
    /// Filename the MDS bound to this composition at OPEN, carried so a
    /// pNFS DS COMMIT can name the composition it mints (`name: None`
    /// otherwise leaves the file unresolvable by name — #127 pNFS half).
    /// Set by `op_layoutget` via [`MdsLayoutManager::set_composition_name`];
    /// read by the DS COMMIT via [`MdsLayoutManager::composition_name`].
    pub name: Option<String>,
}

/// Reasons the MDS may invalidate a layout. Used by Phase 15c LAYOUTRECALL.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecallReason {
    /// ADR-035 drain hook.
    NodeDraining,
    /// ADR-033 split.
    ShardSplit,
    /// ADR-034 merge.
    ShardMerge,
    /// fh4 MAC key rotation.
    KeyRotation,
    /// Composition deletion.
    CompositionDeleted,
}

/// Network address per RFC 5665 §5 (`netaddr4`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NetAddress {
    /// Network ID — `tcp` or `tcp6`.
    pub netid: String,
    /// Universal address `h1.h2.h3.h4.p1.p2` (IPv4) per RFC 5665 §5.2.3.4.
    pub uaddr: String,
}

/// pNFS device info — resolves a `deviceid4` to one or more reachable
/// addresses. Used for GETDEVICEINFO (op 47). RFC 8435 §5.2.
#[derive(Clone, Debug)]
pub struct DeviceInfo {
    /// 16-byte device id.
    pub device_id: [u8; 16],
    /// One entry per network path to the DS (typically 1).
    pub addresses: Vec<NetAddress>,
}

/// Resolved network address — what gets sent in GETDEVICEINFO.
/// `netid` is `tcp` (IPv4) or `tcp6` (IPv6); `uaddr` is the RFC 5665
/// §5.2.5 universal-address form `h1.h2.h3.h4.p1.p2` (IPv4) or
/// `h:h:h:h:h:h:h:h.p1.p2` (IPv6). Phase 15c.5 step 3.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedNetAddress {
    /// `tcp` for IPv4 endpoints, `tcp6` for IPv6 — the RFC 5665
    /// netid the kernel matches against its supported transports.
    pub netid: &'static str,
    /// Universal address with the host as an IP literal (not a
    /// hostname): `h1.h2.h3.h4.p1.p2` (IPv4) or `h:h:...:h.p1.p2`
    /// (IPv6). The kernel `inet_pton`s this directly.
    pub uaddr: String,
}

/// Resolve a `host:port` string to a fully-formed `(netid, uaddr)`
/// tuple. Returns `None` if no DNS resolution succeeded.
///
/// Phase 15c.5 step 3: pre-fix `host_port_to_uaddr` blindly emitted
/// the host portion verbatim, so `kiseki-node1:2052` became
/// `kiseki-node1.8.4` — a string Linux's RPC universal-address
/// parser rejects (it requires a 6-token IPv4 form `h1.h2.h3.h4.p1.p2`
/// or the IPv6 colon form). The kernel then had no usable DS
/// endpoint, returned the layout via LAYOUTRETURN, and fell back
/// to MDS-direct READs. Resolving the hostname here gives the
/// kernel a concrete IP literal it can `inet_pton` cleanly.
///
/// DNS lookup happens once per call. Callers should cache (e.g.
/// per-device-info entry, lifetime = layout TTL).
#[must_use]
pub fn host_port_to_resolved_uaddr(host_port: &str) -> Option<ResolvedNetAddress> {
    use std::net::{IpAddr, ToSocketAddrs};

    let (host, port) = parse_host_port(host_port)?;

    // Fast path: host is already an IP literal — no DNS needed.
    if let Ok(ip) = host.parse::<IpAddr>() {
        return Some(format_resolved(ip, port));
    }

    // DNS path: ask the resolver, take the first answer. Prefer
    // IPv4 since the typical kiseki deployment is IPv4-only and
    // the kernel's `tcp` netid is the broadly-supported default.
    let addrs = (host, port).to_socket_addrs().ok()?;
    let mut v4 = None;
    let mut v6 = None;
    for sa in addrs {
        match sa.ip() {
            IpAddr::V4(_) if v4.is_none() => v4 = Some(sa.ip()),
            IpAddr::V6(_) if v6.is_none() => v6 = Some(sa.ip()),
            _ => {}
        }
    }
    let ip = v4.or(v6)?;
    Some(format_resolved(ip, port))
}

fn parse_host_port(host_port: &str) -> Option<(&str, u16)> {
    if let Some(rest) = host_port.strip_prefix('[') {
        let close = rest.find(']')?;
        let host = &rest[..close];
        let after = &rest[close + 1..];
        let port_str = after.strip_prefix(':')?;
        let port = port_str.parse::<u16>().ok()?;
        return Some((host, port));
    }
    let (host, port_str) = host_port.rsplit_once(':')?;
    let port = port_str.parse::<u16>().ok()?;
    Some((host, port))
}

fn format_resolved(ip: std::net::IpAddr, port: u16) -> ResolvedNetAddress {
    let p1 = port >> 8;
    let p2 = port & 0xFF;
    match ip {
        std::net::IpAddr::V4(v4) => ResolvedNetAddress {
            netid: "tcp",
            uaddr: format!("{v4}.{p1}.{p2}"),
        },
        std::net::IpAddr::V6(v6) => ResolvedNetAddress {
            netid: "tcp6",
            uaddr: format!("{v6}.{p1}.{p2}"),
        },
    }
}

/// Convert a `host:port` string to RFC 5665 universal address form
/// without DNS resolution. Kept for backward compatibility +
/// hand-built test fixtures; production paths should call
/// `host_port_to_resolved_uaddr` instead.
#[must_use]
pub fn host_port_to_uaddr(host_port: &str) -> String {
    if let Some(rest) = host_port.strip_prefix('[') {
        if let Some(close) = rest.find(']') {
            let host = &rest[..close];
            let after = &rest[close + 1..];
            if let Some(port_str) = after.strip_prefix(':') {
                if let Ok(port) = port_str.parse::<u16>() {
                    let p1 = port >> 8;
                    let p2 = port & 0xFF;
                    return format!("{host}.{p1}.{p2}");
                }
            }
        }
        return host_port.to_string();
    }
    let Some((host, port_str)) = host_port.rsplit_once(':') else {
        return host_port.to_string();
    };
    let Ok(port) = port_str.parse::<u16>() else {
        return host_port.to_string();
    };
    let p1 = port >> 8;
    let p2 = port & 0xFF;
    format!("{host}.{p1}.{p2}")
}

/// MDS layout manager — the production replacement for the legacy
/// `LayoutManager`. Issues fh4-stamped Flexible Files layouts and
/// caches them with a capacity cap (LRU on `issued_at_ms`) and TTL
/// sweeper per ADR-038 §D6 / §D11.
///
/// Spec: I-PN4 (TTL ≤ 5 min), I-PN6 (active node set), I-PN8 (cache
/// bounded), I-PN9 (recall integration deferred to Phase 15c).
pub struct MdsLayoutManager {
    inner: std::sync::Mutex<MdsLayoutInner>,
    config: MdsLayoutConfig,
    mac_key: std::sync::RwLock<PnfsFhMacKey>,
    /// The name locks of the `NfsContext` that hands out these layouts. A DS
    /// COMMIT stores under a name too.
    names: std::sync::Arc<crate::nfs_dir::NameLocks>,
}

struct MdsLayoutInner {
    cache: std::collections::HashMap<CompositionId, ServerLayout>,
    /// Recently-revoked fh4 MAC fingerprints (Phase 15c). DS PUTFH
    /// consults this set before MAC validation — entries here cause
    /// `NFS4ERR_BADHANDLE` even if the fh4's MAC and expiry are still
    /// valid against the current `K_layout`.
    ///
    /// Entries are added on LAYOUTRECALL and pruned by `sweep_revoked()`
    /// when their expiry passes (the underlying fh4 is dead anyway).
    revoked: std::collections::HashMap<[u8; 16], u64>,
    /// Append-only log of recall events fired by the bus subscriber.
    /// Each entry records the reason, composition (when relevant), and
    /// HLC ms-since-epoch. The Phase 15c BDD scenarios assert SLA
    /// against this log.
    recall_log: Vec<RecallRecord>,
    /// DS addresses of nodes whose drain recall has fired (ADR-038,
    /// I-PN6). New layouts leave them out; a cancelled drain removes the
    /// entry.
    draining_ds: std::collections::BTreeSet<String>,
}

/// One entry in the recall log.
#[derive(Clone, Debug)]
pub struct RecallRecord {
    /// Why the recall fired.
    pub reason: RecallReason,
    /// Affected composition (None for cluster-wide events like key rotation).
    pub composition: Option<CompositionId>,
    /// HLC ms at which the underlying topology event committed.
    pub event_hlc_ms: u64,
    /// HLC ms at which the recall was sent — `recall_hlc_ms - event_hlc_ms`
    /// gauges I-PN5's 1-sec SLA.
    pub recall_hlc_ms: u64,
}

/// Tunables for [`MdsLayoutManager`]. Defaults match ADR-038 §D9.
#[derive(Clone, Debug)]
pub struct MdsLayoutConfig {
    /// Stripe size in bytes (1 MiB default).
    pub stripe_size_bytes: u64,
    /// Wall-clock TTL for cached layouts.
    pub layout_ttl_ms: u64,
    /// Soft cap on live entries — LRU eviction on overflow.
    pub max_entries: usize,
    /// Storage node DS addresses (`host:port` strings).
    pub storage_ds_addrs: Vec<String>,
    /// Phase 15c.5 step 1: hard cap on the number of stripes
    /// emitted from a single LAYOUTGET. Linux kernel sends
    /// `loga_length = u64::MAX` to mean "rest of the file" (RFC
    /// 5661 §18.43.1); without a cap that produces `u64::MAX` /
    /// `stripe_size` ≈ 281e12 stripes and OOM-kills the server. The
    /// kernel re-issues LAYOUTGET if it reads past the covered
    /// range, so a finite cap is correct — it just bounds per-call
    /// work and total memory.
    ///
    /// Default derivation: Linux NFS readahead is typically
    /// 16-128 MiB (rsize × `max_readahead`). At the 1 MiB
    /// `stripe_size_bytes` default that's 16-128 stripes per
    /// readahead window. We pick **64 stripes (= 64 MiB extent)**:
    /// roughly 4× the small-rsize readahead, which means a
    /// sequential reader's LAYOUTGETs amortize to ~1 per 64 MiB
    /// — small overhead — while keeping per-call cost predictable.
    /// Memory bound at the I-PN8 100k-entry cache cap:
    /// `100_000 × 64 × ~200 bytes/stripe ≈ 1.3 GiB` worst case.
    pub max_stripes_per_layout: usize,
}

impl Default for MdsLayoutConfig {
    fn default() -> Self {
        Self {
            stripe_size_bytes: 1_048_576,
            layout_ttl_ms: 300_000,
            max_entries: 100_000,
            storage_ds_addrs: Vec::new(),
            max_stripes_per_layout: 64,
        }
    }
}

/// Does `layout` cover the byte range `[offset, offset + length)`?
///
/// "Covers" means: the union of the layout's stripes is a contiguous
/// range that starts at or before `offset` and ends at or after
/// `offset + length`. Caller-side cache-hit guard for
/// `MdsLayoutManager::layout_get` — without it the cache returns
/// stale layouts that don't match the kernel's requested range and
/// the kernel hammers LAYOUTGET in a tight retry loop.
///
/// Treats `length == 0` as "any single byte at `offset`" (the
/// kernel sometimes probes with length=0 / length=1) and `length ==
/// u64::MAX` as "to end of file" — the contract from RFC 5661
/// §18.43.1: a cached layout that starts at `offset` and reaches
/// the file end (effectively, has stripes through the cache cap)
/// satisfies the request.
fn layout_covers(layout: &ServerLayout, offset: u64, length: u64) -> bool {
    let Some(first) = layout.stripes.first() else {
        return false;
    };
    let Some(last) = layout.stripes.last() else {
        return false;
    };
    crate::pnfs_security_kernel::layout_segment_covers_request(
        first.offset,
        last.offset,
        last.length,
        offset,
        length,
    )
}

impl MdsLayoutManager {
    /// Create a manager with the given key + config.
    #[must_use]
    pub fn new(mac_key: PnfsFhMacKey, config: MdsLayoutConfig) -> Self {
        Self {
            inner: std::sync::Mutex::new(MdsLayoutInner {
                cache: std::collections::HashMap::new(),
                revoked: std::collections::HashMap::new(),
                recall_log: Vec::new(),
                draining_ds: std::collections::BTreeSet::new(),
            }),
            config,
            mac_key: std::sync::RwLock::new(mac_key),
            names: std::sync::Arc::default(),
        }
    }

    /// Read access to the live MAC key. Used by the DS to validate
    /// fh4s and by tests that mint synthetic handles.
    #[must_use]
    pub fn current_mac_key(&self) -> PnfsFhMacKey {
        self.mac_key.read().lock_or_die("pnfs.mac_key").clone()
    }

    /// Configured `stripe_size_bytes` — used by the LAYOUTGET
    /// encoder as `ffl_stripe_unit` to drive the kernel's
    /// mirror-index load-balancing (RFC 8435 §13.2).
    #[must_use]
    pub fn stripe_size_bytes(&self) -> u64 {
        self.config.stripe_size_bytes.max(1)
    }

    /// Rotate `K_layout`. After this returns, every fh4 minted under
    /// the previous key fails MAC validation, so the DS rejects them
    /// with `NFS4ERR_BADHANDLE`. Records a `KeyRotation` recall in the
    /// log and clears the layout cache (subsequent LAYOUTGETs mint
    /// fresh fh4s under the new key).
    pub fn rotate_mac_key(&self, new_key: PnfsFhMacKey, event_hlc_ms: u64, now_ms: u64) {
        // Replace the key first — no need to atomically pair this with
        // cache flush, since fh4s minted under the old key already
        // would not match the new key after this point.
        *self.mac_key.write().lock_or_die("pnfs.mac_key") = new_key;
        let mut inner = self.inner.lock().lock_or_die("pnfs.inner");
        inner.cache.clear();
        // No need to populate `revoked` — old MACs already fail
        // validation against the new key.
        inner.recall_log.push(RecallRecord {
            reason: RecallReason::KeyRotation,
            composition: None,
            event_hlc_ms,
            recall_hlc_ms: now_ms,
        });
    }

    /// LAYOUTGET — RFC 5661 §18.43. Returns a `ServerLayout` covering
    /// at least `[offset, offset+length)`. The cache is keyed by
    /// `composition_id`; repeated calls return a cloned cached entry.
    #[must_use]
    #[allow(clippy::too_many_arguments)] // mirrors RFC 5661 §18.43.1 LAYOUTGET4args
    pub fn layout_get(
        &self,
        tenant_id: OrgId,
        namespace_id: NamespaceId,
        composition_id: CompositionId,
        offset: u64,
        length: u64,
        iomode: LayoutIoMode,
        now_ms: u64,
    ) -> ServerLayout {
        // Cache hit (still within TTL AND covers the requested range).
        //
        // Phase 15c.8 fix: pre-fix this returned the cached layout
        // regardless of the (offset, length) the kernel asked for. If
        // the FIRST LAYOUTGET that populated the cache asked for
        // offset=0, the cache held a layout starting at offset=0 even
        // for kernel reads at offset=4 MiB — the response's stripes
        // didn't cover the kernel's requested range, the kernel
        // re-issued LAYOUTGET, and the server hit a tight retry
        // loop (29k LAYOUTGETs in 8 seconds, observed via fio
        // --time_based against an 8 MiB file). The kernel's own
        // dmesg trace via `rpcdebug -m nfs -s pnfs xdr` shows
        // `decode_layoutget roff:3145728` (3 MiB) coming back when
        // the kernel asked for off:4194304 (4 MiB) — proof of the
        // mis-aligned cache hit.
        //
        // Match-criteria: the cached layout's first stripe must
        // start at or before `offset`, and its last stripe must
        // end at or after `offset + length` (clamped to file end
        // by max_extent). If either condition fails, recompute and
        // update the cache.
        {
            let inner = self.inner.lock().lock_or_die("pnfs.inner");
            if let Some(existing) = inner.cache.get(&composition_id) {
                if crate::pnfs_security_kernel::layout_cache_hit_valid(
                    now_ms,
                    existing.issued_at_ms,
                    existing.ttl_ms,
                    layout_covers(existing, offset, length),
                ) {
                    return existing.clone();
                }
            }
        }

        // Build the layout. Storage nodes may be empty — fall back to a
        // single self-DS-bound layout in that case (in-process tests).
        let stripe_size = self.config.stripe_size_bytes.max(1);
        let nodes: Vec<String> = if self.config.storage_ds_addrs.is_empty() {
            vec!["127.0.0.1:2052".into()]
        } else {
            // ADR-038 / I-PN6: a draining node's DS is excluded from new
            // layouts (state code 2), so its drain recall is not undone by
            // the next LAYOUTGET. The configured DS set stands in for the
            // namespace's active node set, which is not modelled here.
            let inner = self.inner.lock().lock_or_die("pnfs.inner");
            self.config
                .storage_ds_addrs
                .iter()
                .filter(|addr| {
                    let state = if inner.draining_ds.contains(*addr) {
                        2
                    } else {
                        0
                    };
                    crate::pnfs_security_kernel::node_eligible_for_new_layout(true, state)
                })
                .cloned()
                .collect()
        };
        let num_nodes = nodes.len();

        // Phase 15c.5 step 1: bound the layout extent. Compute end
        // without overflowing into the u64::MAX trap; cap at
        // `offset + max_stripes_per_layout * stripe_size`. The
        // kernel re-issues LAYOUTGET if its read crosses the
        // covered range, so finite coverage is correct — it just
        // bounds per-call work. Pre-fix the loop iterated u64::MAX
        // / stripe_size ≈ 281e12 times for the kernel's "rest of
        // file" sentinel (loga_length = u64::MAX).
        let max_extent = (self.config.max_stripes_per_layout as u64).saturating_mul(stripe_size);
        let bounded_length = length.min(max_extent);
        let raw_end = offset.saturating_add(bounded_length);
        let end = raw_end.max(offset.saturating_add(stripe_size)); // ≥ 1 stripe

        // Phase 15c.9: layout shape = ONE segment with N mirrors
        // (one per cluster node), not N segments × 1 mirror as
        // pre-15c.9. Linux's flex-files driver picks a mirror per
        // byte via `mirror_index = (offset / stripe_unit) % num_mirrors`
        // (RFC 8435 §13.2). With Replication-3 every node holds
        // every byte, so the mirror_index is purely load-balancing
        // — each mirror's DS reads the requested bytes from its
        // local store.
        //
        // The `stripes` field is reused as "mirrors" — one entry
        // per cluster node. All entries share the same segment
        // (offset, length) since they're peers within one ff_layout4.
        // Each carries its own DS address + deviceid; the FH is
        // whole-segment (`stripe_index = 0`), so the DS reads at
        // `abs_offset = 0 + kernel_offset` (i.e., directly the
        // composition byte the kernel asked for).
        let segment_length = end.saturating_sub(offset);
        let expiry_ms = now_ms.saturating_add(self.config.layout_ttl_ms);
        let key = self.current_mac_key();
        let mut stripes = Vec::with_capacity(num_nodes);
        for node_addr in &nodes {
            let fh = PnfsFileHandle::issue(
                &key,
                tenant_id,
                namespace_id,
                composition_id,
                0, // stripe_index = 0 → whole-segment FH
                expiry_ms,
            );
            // device_id derived deterministically from the DS address —
            // stable across calls so GETDEVICEINFO can resolve it.
            let mut device_id = [0u8; 16];
            let bytes = node_addr.as_bytes();
            let copy_len = bytes.len().min(16);
            device_id[..copy_len].copy_from_slice(&bytes[..copy_len]);
            stripes.push(FlexFileStripe {
                offset,
                length: segment_length,
                iomode,
                fh,
                ds_addr: node_addr.clone(),
                device_id,
            });
        }

        // Layout stateid wire shape: seqid(4) || other(12).
        //   seqid = 1   — see `SessionManager::open_file` for the kernel-side
        //                 `nfs_stateid_is_sequential` invariant. Layout
        //                 stateids go through a different client codepath
        //                 (`nfs4_stateid_is_newer`) that doesn't strictly
        //                 require seqid==1, but emitting 1 matches the OPEN
        //                 path and keeps wire dumps unambiguous.
        //   other = composition_id_low11 (11 bytes) || issued_at_ms_low1 (1 byte)
        //           — kept as the historical layout fingerprint; only the
        //           leading 4 bytes of the slot changed.
        let mut stateid = [0u8; 16];
        stateid[..4].copy_from_slice(&1u32.to_be_bytes());
        let comp_bytes = composition_id.0.as_bytes();
        stateid[4..12].copy_from_slice(&comp_bytes[..8]);
        let now_ms_bytes = now_ms.to_be_bytes();
        stateid[12..16].copy_from_slice(&now_ms_bytes[4..8]);

        let mut layout = ServerLayout {
            composition_id,
            stripes,
            stateid,
            issued_at_ms: now_ms,
            ttl_ms: self.config.layout_ttl_ms,
            // `set_composition_name` stamps it.
            name: None,
        };

        // Insert + LRU-evict on capacity (I-PN8).
        let mut inner = self.inner.lock().lock_or_die("pnfs.inner");
        // A DS COMMIT may come before the caller stamps the new layout: until
        // then it has the name of the one it replaces.
        let replaced = inner.cache.get(&composition_id);
        layout.name = replaced.and_then(|l| l.name.clone());
        inner.cache.insert(composition_id, layout.clone());
        if inner.cache.len() > self.config.max_entries {
            // Evict the entry with the smallest issued_at_ms.
            if let Some((victim_id, _)) = inner
                .cache
                .iter()
                .min_by_key(|(_, l)| l.issued_at_ms)
                .map(|(k, v)| (*k, v.issued_at_ms))
            {
                inner.cache.remove(&victim_id);
            }
        }
        layout
    }

    /// Stamp the filename the MDS resolved at OPEN onto the cached
    /// layout for `composition_id`. The pNFS DS COMMIT reads it back via
    /// [`Self::composition_name`] so the composition it mints carries a
    /// name (replicated via the Create delta) — without this the kernel
    /// pNFS write path leaves the file unresolvable by name (#127 pNFS
    /// half). No-op if the layout isn't cached (evicted before COMMIT).
    pub fn set_composition_name(&self, composition_id: CompositionId, name: String) {
        let mut inner = self.inner.lock().lock_or_die("pnfs.inner");
        if let Some(layout) = inner.cache.get_mut(&composition_id) {
            layout.name = Some(name);
        }
    }

    pub(crate) fn names(&self) -> &std::sync::Arc<crate::nfs_dir::NameLocks> {
        &self.names
    }

    /// Change the name a layout was stamped with, or take it away. A layout
    /// that has none is of an unnamed file and stays so.
    pub fn rename_layout(&self, composition_id: CompositionId, name: Option<&str>) {
        let mut inner = self.inner.lock().lock_or_die("pnfs.inner");
        if let Some(layout) = inner.cache.get_mut(&composition_id) {
            if layout.name.is_some() {
                layout.name = name.map(str::to_owned);
            }
        }
    }

    /// Filename previously stamped via [`Self::set_composition_name`] for
    /// `composition_id`, if the layout is still cached. Read by the pNFS
    /// DS COMMIT to name the composition it mints.
    #[must_use]
    pub fn composition_name(&self, composition_id: CompositionId) -> Option<String> {
        let inner = self.inner.lock().lock_or_die("pnfs.inner");
        inner
            .cache
            .get(&composition_id)
            .and_then(|l| l.name.clone())
    }

    /// LAYOUTRETURN. Returns true if state was present.
    pub fn layout_return(&self, composition_id: CompositionId) -> bool {
        let mut inner = self.inner.lock().lock_or_die("pnfs.inner");
        inner.cache.remove(&composition_id).is_some()
    }

    /// LAYOUTRETURN by stateid — the kernel-facing variant. The
    /// kernel sends back the stateid we issued at LAYOUTGET time,
    /// not the full `composition_id`; this helper scans the live
    /// cache for the entry that owns the matching stateid and
    /// removes it. Returns true on a match.
    ///
    /// Phase 15c.8: pre-fix the LAYOUTRETURN op handler routed to
    /// the legacy `LayoutManager`, leaving the production
    /// `MdsLayoutManager` cache populated forever. Linux's pNFS
    /// state machine then saw the kernel's local state cleared but
    /// the server's still serving the (now stale) layout — every
    /// subsequent LAYOUTGET returned the cached layout, the kernel
    /// returned it again, and dd hung in `close()`.
    pub fn layout_return_by_stateid(&self, stateid: &[u8; 16]) -> bool {
        let mut inner = self.inner.lock().lock_or_die("pnfs.inner");
        let victim = inner
            .cache
            .iter()
            .find(|(_, layout)| &layout.stateid == stateid)
            .map(|(comp, _)| *comp);
        if let Some(comp) = victim {
            inner.cache.remove(&comp);
            true
        } else {
            false
        }
    }

    /// GETDEVICEINFO — resolves `device_id` → reachable DS addresses.
    /// Returns `None` if no live layout references the device.
    #[must_use]
    pub fn get_device_info(&self, device_id: &[u8; 16]) -> Option<DeviceInfo> {
        let inner = self.inner.lock().lock_or_die("pnfs.inner");
        for layout in inner.cache.values() {
            for stripe in &layout.stripes {
                if &stripe.device_id == device_id {
                    // Resolve hostname → IP so the kernel's RPC
                    // universal-address parser can `inet_pton` it.
                    // Pre-fix: emitted "kiseki-node1.8.4" verbatim,
                    // kernel rejected, fell back to MDS reads.
                    let resolved = host_port_to_resolved_uaddr(&stripe.ds_addr)?;
                    return Some(DeviceInfo {
                        device_id: *device_id,
                        addresses: vec![NetAddress {
                            netid: resolved.netid.to_string(),
                            uaddr: resolved.uaddr,
                        }],
                    });
                }
            }
        }
        None
    }

    /// I-PN8 sweeper — remove every entry past its TTL. Returns the
    /// number of evicted entries. Called periodically by a background
    /// task (Phase 15c) and directly by tests.
    pub fn sweep_expired(&self, now_ms: u64) -> usize {
        let mut inner = self.inner.lock().lock_or_die("pnfs.inner");
        let before = inner.cache.len();
        inner
            .cache
            .retain(|_, l| now_ms < l.issued_at_ms.saturating_add(l.ttl_ms));
        before - inner.cache.len()
    }

    /// Number of entries currently in the cache.
    #[must_use]
    pub fn active_count(&self) -> usize {
        self.inner.lock().lock_or_die("pnfs.inner").cache.len()
    }

    /// Test hook: put one handle on the recall list. Production recalls
    /// go through cached layouts, which hold only whole-segment handles,
    /// so a legacy per-stripe handle cannot be recalled any other way.
    #[cfg(test)]
    pub(crate) fn revoke_for_test(&self, fh: &PnfsFileHandle) {
        let mut inner = self.inner.lock().lock_or_die("pnfs.inner");
        inner.revoked.insert(fh.mac, fh.expiry_ms);
    }

    /// Has the given fh4's MAC been revoked by a recent recall? The DS
    /// dispatcher consults this before MAC validation (Phase 15c).
    #[must_use]
    pub fn is_revoked(&self, fh: &PnfsFileHandle) -> bool {
        let inner = self.inner.lock().lock_or_die("pnfs.inner");
        inner.revoked.contains_key(&fh.mac)
    }

    /// Recall every layout referencing `node_id` as a DS. Adds each
    /// affected stripe's fh4 MAC to the revoked set, removes the
    /// layout from the cache, and appends a recall log entry per
    /// composition. Returns the number of layouts recalled.
    pub fn recall_for_node(
        &self,
        node_id: kiseki_common::ids::NodeId,
        ds_addr: &str,
        event_hlc_ms: u64,
        now_ms: u64,
    ) -> usize {
        let _ = node_id; // identity is captured in ds_addr for the bus payload
        let mut inner = self.inner.lock().lock_or_die("pnfs.inner");
        // Marked under the same lock as the recall, so a LAYOUTGET racing
        // the recall cannot cache a new layout naming this DS.
        inner.draining_ds.insert(ds_addr.to_owned());
        let to_remove: Vec<CompositionId> = inner
            .cache
            .iter()
            .filter(|(_, l)| l.stripes.iter().any(|s| s.ds_addr == ds_addr))
            .map(|(k, _)| *k)
            .collect();
        let n = to_remove.len();
        for comp in &to_remove {
            if let Some(layout) = inner.cache.remove(comp) {
                for stripe in &layout.stripes {
                    inner.revoked.insert(stripe.fh.mac, stripe.fh.expiry_ms);
                }
                inner.recall_log.push(RecallRecord {
                    reason: RecallReason::NodeDraining,
                    composition: Some(*comp),
                    event_hlc_ms,
                    recall_hlc_ms: now_ms,
                });
            }
        }
        n
    }

    /// A node's drain was cancelled: layouts issued from now on may name
    /// its DS again (ADR-038).
    pub fn ds_drain_cancelled(&self, ds_addr: &str) {
        let mut inner = self.inner.lock().lock_or_die("pnfs.inner");
        inner.draining_ds.remove(ds_addr);
    }

    /// Recall the layout for a specific composition (used on
    /// `CompositionDeleted`).
    pub fn recall_composition(
        &self,
        comp: CompositionId,
        reason: RecallReason,
        event_hlc_ms: u64,
        now_ms: u64,
    ) -> bool {
        let mut inner = self.inner.lock().lock_or_die("pnfs.inner");
        let Some(layout) = inner.cache.remove(&comp) else {
            return false;
        };
        for stripe in &layout.stripes {
            inner.revoked.insert(stripe.fh.mac, stripe.fh.expiry_ms);
        }
        inner.recall_log.push(RecallRecord {
            reason,
            composition: Some(comp),
            event_hlc_ms,
            recall_hlc_ms: now_ms,
        });
        true
    }

    /// Conservative recall covering every cached layout. Used on
    /// `ShardSplit`/`ShardMerged` (no shard-keyed lookup yet) and on
    /// subscriber lag (I-PN9).
    pub fn recall_all(&self, reason: RecallReason, event_hlc_ms: u64, now_ms: u64) -> usize {
        let mut inner = self.inner.lock().lock_or_die("pnfs.inner");
        let comps: Vec<CompositionId> = inner.cache.keys().copied().collect();
        let n = comps.len();
        for comp in &comps {
            if let Some(layout) = inner.cache.remove(comp) {
                for stripe in &layout.stripes {
                    inner.revoked.insert(stripe.fh.mac, stripe.fh.expiry_ms);
                }
                inner.recall_log.push(RecallRecord {
                    reason,
                    composition: Some(*comp),
                    event_hlc_ms,
                    recall_hlc_ms: now_ms,
                });
            }
        }
        n
    }

    /// Snapshot of the recall log (cloned).
    #[must_use]
    pub fn recall_log(&self) -> Vec<RecallRecord> {
        self.inner
            .lock()
            .lock_or_die("pnfs.inner")
            .recall_log
            .clone()
    }

    /// Drop revoked fh4 entries whose underlying expiry has passed —
    /// they would be rejected on the expiry check anyway.
    pub fn sweep_revoked(&self, now_ms: u64) -> usize {
        let mut inner = self.inner.lock().lock_or_die("pnfs.inner");
        let before = inner.revoked.len();
        inner.revoked.retain(|_, expiry_ms| now_ms < *expiry_ms);
        before - inner.revoked.len()
    }
}

#[cfg(test)]
mod mds_layout_tests {
    use super::*;

    fn fixed_key() -> PnfsFhMacKey {
        derive_pnfs_fh_mac_key(&[0xab; 32], &[0xcd; 16])
    }

    fn cfg_with_nodes(nodes: Vec<&str>) -> MdsLayoutConfig {
        MdsLayoutConfig {
            stripe_size_bytes: 1_048_576,
            layout_ttl_ms: 300_000,
            max_entries: 100,
            storage_ds_addrs: nodes.into_iter().map(String::from).collect(),
            max_stripes_per_layout: 64,
        }
    }

    fn comp(idx: u128) -> CompositionId {
        CompositionId(uuid::Uuid::from_u128(idx))
    }

    /// ADR-038 / I-PN6: a draining node's DS is excluded from layouts
    /// issued after its drain recall, so the recall is not undone by the
    /// next LAYOUTGET; a cancelled drain puts it back.
    #[test]
    fn a_draining_ds_is_left_out_of_new_layouts() {
        let addrs = ["n1:2052", "n2:2052", "n3:2052"];
        let mgr = MdsLayoutManager::new(fixed_key(), cfg_with_nodes(addrs.to_vec()));
        let get = |c: u128, now: u64| {
            mgr.layout_get(
                OrgId(uuid::Uuid::nil()),
                NamespaceId(uuid::Uuid::from_u128(1)),
                comp(c),
                0,
                1,
                LayoutIoMode::Read,
                now,
            )
        };
        let mirrors = |l: &ServerLayout| -> Vec<String> {
            l.stripes.iter().map(|s| s.ds_addr.clone()).collect()
        };
        assert_eq!(mirrors(&get(1, 1_000)), addrs.to_vec());

        // Node 2 drains: its layout is recalled, and the next LAYOUTGET for
        // the same composition must not name it again.
        let recalled = mgr.recall_for_node(kiseki_common::ids::NodeId(2), "n2:2052", 2_000, 2_000);
        assert_eq!(recalled, 1);
        assert_eq!(
            mirrors(&get(1, 2_100)),
            vec!["n1:2052", "n3:2052"],
            "a re-issued layout named the draining DS"
        );
        assert_eq!(
            mirrors(&get(2, 2_100)),
            vec!["n1:2052", "n3:2052"],
            "a new layout named the draining DS"
        );

        // The drain is cancelled: new layouts may use the DS again.
        mgr.ds_drain_cancelled("n2:2052");
        assert_eq!(mirrors(&get(3, 2_200)), addrs.to_vec());
    }

    #[test]
    fn composition_name_round_trips_through_cached_layout() {
        // #127 (pNFS half): the filename the MDS resolves at OPEN is
        // stamped onto the cached layout so the DS COMMIT can name the
        // composition it mints. Verify set/get round-trip + the no-op
        // semantics the COMMIT relies on (eviction → nameless → file
        // stays UUID-named rather than panicking).
        let mgr = MdsLayoutManager::new(fixed_key(), cfg_with_nodes(vec!["n1:2052"]));
        let c = comp(42);

        // No layout cached yet: read is None, and a stamp is a no-op
        // (we never resurrect an evicted layout just to hold a name).
        assert_eq!(mgr.composition_name(c), None);
        mgr.set_composition_name(c, "ghost.txt".into());
        assert_eq!(
            mgr.composition_name(c),
            None,
            "stamping an uncached layout must be a no-op"
        );

        // Issue a layout (caches it). A freshly built layout is nameless
        // until op_layoutget stamps it.
        let _ = mgr.layout_get(
            OrgId(uuid::Uuid::nil()),
            NamespaceId(uuid::Uuid::from_u128(1)),
            c,
            0,
            1,
            LayoutIoMode::ReadWrite,
            1000,
        );
        assert_eq!(
            mgr.composition_name(c),
            None,
            "rebuilt layout starts nameless"
        );

        // Stamp + read back — this is exactly the op_layoutget → DS COMMIT
        // handoff.
        mgr.set_composition_name(c, "real.txt".into());
        assert_eq!(mgr.composition_name(c), Some("real.txt".to_owned()));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn layout_covers_full_requested_range() {
        let mgr = MdsLayoutManager::new(
            fixed_key(),
            cfg_with_nodes(vec!["n1:2052", "n2:2052", "n3:2052"]),
        );
        let layout = mgr.layout_get(
            OrgId(uuid::Uuid::nil()),
            NamespaceId(uuid::Uuid::nil()),
            comp(1),
            0,
            4 * 1_048_576,
            LayoutIoMode::Read,
            1000,
        );
        // Phase 15c.9: layout shape is one segment + N mirrors.
        // `stripes` is reused as the mirror array (one entry per
        // cluster node), all peers within ONE ff_layout4 segment.
        // So `len() == num_nodes`, every entry shares the same
        // segment offset, and the segment's length covers the
        // whole requested range.
        assert_eq!(layout.stripes.len(), 3, "one mirror per cluster node");
        assert!(
            layout.stripes.iter().all(|m| m.offset == 0),
            "all mirrors share the segment offset"
        );
        assert!(
            layout.stripes.iter().all(|m| m.length == 4 * 1_048_576),
            "all mirrors share the segment length (covers full request)"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn stripes_round_robin_across_nodes() {
        let mgr = MdsLayoutManager::new(
            fixed_key(),
            cfg_with_nodes(vec!["n1:2052", "n2:2052", "n3:2052"]),
        );
        let layout = mgr.layout_get(
            OrgId(uuid::Uuid::nil()),
            NamespaceId(uuid::Uuid::nil()),
            comp(2),
            0,
            3 * 1_048_576,
            LayoutIoMode::Read,
            1000,
        );
        let addrs: Vec<&str> = layout.stripes.iter().map(|s| s.ds_addr.as_str()).collect();
        assert_eq!(addrs, vec!["n1:2052", "n2:2052", "n3:2052"]);
    }

    /// Phase 15c.9: every mirror in the layout carries the same
    /// whole-segment FH (`stripe_index = 0`) — there's no
    /// per-stripe addressing anymore. The DS reads at the
    /// kernel's absolute composition offset directly. Each FH
    /// MUST still validate against the live MAC key.
    #[tokio::test(flavor = "multi_thread")]
    async fn every_mirror_carries_a_whole_segment_fh4() {
        let mgr = MdsLayoutManager::new(
            fixed_key(),
            cfg_with_nodes(vec!["n1:2052", "n2:2052", "n3:2052"]),
        );
        let layout = mgr.layout_get(
            OrgId(uuid::Uuid::nil()),
            NamespaceId(uuid::Uuid::nil()),
            comp(3),
            0,
            3 * 1_048_576,
            LayoutIoMode::Read,
            1000,
        );
        for mirror in &layout.stripes {
            assert_eq!(
                mirror.fh.stripe_index, 0,
                "Phase 15c.9 mirrors carry whole-segment FHs",
            );
            mirror
                .fh
                .validate(&fixed_key(), 1000)
                .expect("fh validates with same key");
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn layout_cache_returns_clone_on_repeat() {
        let mgr = MdsLayoutManager::new(fixed_key(), cfg_with_nodes(vec!["n1:2052"]));
        let l1 = mgr.layout_get(
            OrgId(uuid::Uuid::nil()),
            NamespaceId(uuid::Uuid::nil()),
            comp(7),
            0,
            1_048_576,
            LayoutIoMode::Read,
            1000,
        );
        let l2 = mgr.layout_get(
            OrgId(uuid::Uuid::nil()),
            NamespaceId(uuid::Uuid::nil()),
            comp(7),
            0,
            1_048_576,
            LayoutIoMode::Read,
            1000,
        );
        assert_eq!(l1.stateid, l2.stateid);
        assert_eq!(mgr.active_count(), 1);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn sweeper_removes_expired_entries() {
        let mgr = MdsLayoutManager::new(
            fixed_key(),
            MdsLayoutConfig {
                layout_ttl_ms: 200,
                ..cfg_with_nodes(vec!["n1:2052"])
            },
        );
        for i in 0u128..5 {
            let _ = mgr.layout_get(
                OrgId(uuid::Uuid::nil()),
                NamespaceId(uuid::Uuid::nil()),
                comp(100 + i),
                0,
                1_048_576,
                LayoutIoMode::Read,
                1000,
            );
        }
        assert_eq!(mgr.active_count(), 5);
        // 250 ms later — TTL passes for all five.
        let evicted = mgr.sweep_expired(1250);
        assert_eq!(evicted, 5);
        assert_eq!(mgr.active_count(), 0);
    }

    /// Phase 15c.5 step 1: when the kernel sends
    /// `loga_length = u64::MAX` (RFC 5661 §18.43.1 "rest of file"
    /// sentinel), the MDS must NOT generate trillions of stripes.
    /// Pre-fix: the `while pos < end` loop iterated `u64::MAX`
    /// over `stripe_size` = ~281e12 times, OOM-killing the server
    /// — that's the documented Phase 15c.5 deferral. Post-fix:
    /// stripe count is bounded by a sane cap.
    #[tokio::test(flavor = "multi_thread")]
    async fn layout_get_with_u64_max_length_does_not_oom() {
        let mgr = MdsLayoutManager::new(
            fixed_key(),
            cfg_with_nodes(vec!["n1:2052", "n2:2052", "n3:2052"]),
        );
        let layout = mgr.layout_get(
            OrgId(uuid::Uuid::nil()),
            NamespaceId(uuid::Uuid::nil()),
            comp(0xEF),
            0,
            u64::MAX, // ← the kernel "to EOF" sentinel
            LayoutIoMode::Read,
            1000,
        );
        // The contract: "much less than u64::MAX / stripe_size".
        // `cfg_with_nodes` sets max_stripes_per_layout = 64 (matches
        // the production default derivation: 4× small-rsize Linux
        // readahead at 1 MiB stripes). Assert against that explicit
        // cap so the test pins the contract, not just "anything
        // bounded".
        assert!(
            layout.stripes.len() <= 64,
            "u64::MAX length must respect max_stripes_per_layout=64; \
             got {}",
            layout.stripes.len()
        );
        assert!(
            !layout.stripes.is_empty(),
            "must produce at least one stripe so the kernel can \
             actually read"
        );
        // First stripe starts at the requested offset.
        assert_eq!(layout.stripes[0].offset, 0);
    }

    /// Phase 15c.5 step 1: with a non-zero offset + `u64::MAX`
    /// length the layout still covers a non-empty range starting
    /// at `offset`. Pre-fix this returned an empty stripe list
    /// (because `end = offset.saturating_add(u64::MAX) = u64::MAX`
    /// AND `pos = offset` already, but the loop generated the
    /// stripes correctly — actually the bug was the opposite: it
    /// looped `u64::MAX` times). Either way, post-fix the layout
    /// is non-empty and starts at the requested offset.
    #[tokio::test(flavor = "multi_thread")]
    async fn layout_get_with_nonzero_offset_and_u64_max_length_starts_at_offset() {
        let mgr = MdsLayoutManager::new(fixed_key(), cfg_with_nodes(vec!["n1:2052"]));
        let layout = mgr.layout_get(
            OrgId(uuid::Uuid::nil()),
            NamespaceId(uuid::Uuid::nil()),
            comp(0xF0),
            8 * 1_048_576, // 8 MiB offset
            u64::MAX,
            LayoutIoMode::Read,
            1000,
        );
        assert!(
            !layout.stripes.is_empty(),
            "non-zero offset + u64::MAX length must produce a usable layout"
        );
        assert_eq!(layout.stripes[0].offset, 8 * 1_048_576);
        assert!(layout.stripes.len() <= 64);
    }

    /// Phase 15c.8: a cache hit must only short-circuit when the
    /// cached layout actually covers the kernel's requested
    /// (offset, length). Pre-fix the cache returned the layout it
    /// happened to hold for `composition_id`, regardless of range.
    /// In the bug scenario the FIRST LAYOUTGET asked for offset=0
    /// (populating the cache with stripes starting at 0); a
    /// subsequent kernel LAYOUTGET at offset=4 MiB got back the
    /// stale offset-0 layout, the response didn't cover the
    /// requested offset, the kernel re-issued LAYOUTGET, infinite
    /// loop. This test pins the cache-coverage check.
    #[tokio::test(flavor = "multi_thread")]
    async fn cache_recomputes_when_offset_is_outside_cached_range() {
        let mgr = MdsLayoutManager::new(fixed_key(), cfg_with_nodes(vec!["n1:2052"]));
        // First call seeds the cache for composition C with a layout
        // starting at offset 0, covering one stripe.
        let l0 = mgr.layout_get(
            OrgId(uuid::Uuid::nil()),
            NamespaceId(uuid::Uuid::nil()),
            comp(0xCACE),
            0,
            1_048_576,
            LayoutIoMode::Read,
            1000,
        );
        assert_eq!(l0.stripes[0].offset, 0);
        // Second call asks for the SAME composition but at offset
        // 8 MiB. Pre-fix this returned `l0` (cache hit ignored
        // offset); post-fix the cache miss recomputes a layout
        // whose first stripe starts at or before 8 MiB.
        let l1 = mgr.layout_get(
            OrgId(uuid::Uuid::nil()),
            NamespaceId(uuid::Uuid::nil()),
            comp(0xCACE),
            8 * 1_048_576,
            1_048_576,
            LayoutIoMode::Read,
            1500, // still within TTL (default 300_000 ms)
        );
        let first = l1.stripes.first().unwrap();
        let last = l1.stripes.last().unwrap();
        assert!(
            first.offset <= 8 * 1_048_576,
            "cache-recomputed layout's first stripe must start at \
             or before the requested offset; got offset={}",
            first.offset,
        );
        assert!(
            last.offset.saturating_add(last.length) >= 9 * 1_048_576,
            "cache-recomputed layout must cover through offset+length; \
             last stripe ends at {}",
            last.offset + last.length,
        );
    }

    /// Phase 15c.8: the LAYOUTRETURN op handler must invalidate
    /// the MDS cache by stateid (the kernel echoes back the
    /// stateid we issued in LAYOUTGET). Without this, the kernel
    /// clears its local state but the server keeps serving the
    /// stale cached layout — pnfs read loop deadlocks.
    #[tokio::test(flavor = "multi_thread")]
    async fn layout_return_by_stateid_removes_matching_entry() {
        let mgr = MdsLayoutManager::new(fixed_key(), cfg_with_nodes(vec!["n1:2052"]));
        let layout = mgr.layout_get(
            OrgId(uuid::Uuid::nil()),
            NamespaceId(uuid::Uuid::nil()),
            comp(0xDEAD),
            0,
            1_048_576,
            LayoutIoMode::Read,
            1000,
        );
        assert_eq!(mgr.active_count(), 1);
        let removed = mgr.layout_return_by_stateid(&layout.stateid);
        assert!(removed, "stateid match should remove the entry");
        assert_eq!(mgr.active_count(), 0);
    }

    /// `layout_return_by_stateid` returns false when the stateid
    /// matches no live entry — defensive idempotency.
    #[tokio::test(flavor = "multi_thread")]
    async fn layout_return_by_stateid_returns_false_when_unknown() {
        let mgr = MdsLayoutManager::new(fixed_key(), cfg_with_nodes(vec!["n1:2052"]));
        let removed = mgr.layout_return_by_stateid(&[0xAA; 16]);
        assert!(!removed);
    }

    /// A cache hit when the requested range IS contained in the
    /// cached layout returns the cached layout — the fast path that
    /// I-PN8 relies on for capacity-bounded layout state.
    #[tokio::test(flavor = "multi_thread")]
    async fn cache_hits_when_offset_is_inside_cached_range() {
        let mgr = MdsLayoutManager::new(fixed_key(), cfg_with_nodes(vec!["n1:2052"]));
        let l0 = mgr.layout_get(
            OrgId(uuid::Uuid::nil()),
            NamespaceId(uuid::Uuid::nil()),
            comp(0xBABE),
            0,
            // u64::MAX → bounded to max_stripes_per_layout * stripe = 64 MiB.
            u64::MAX,
            LayoutIoMode::Read,
            2000,
        );
        // Probe at offset 4 MiB inside the cached 64 MiB extent.
        let l1 = mgr.layout_get(
            OrgId(uuid::Uuid::nil()),
            NamespaceId(uuid::Uuid::nil()),
            comp(0xBABE),
            4 * 1_048_576,
            1_048_576,
            LayoutIoMode::Read,
            2500,
        );
        // Same layout object — we got the cache hit.
        assert_eq!(l0.stripes.len(), l1.stripes.len());
        assert_eq!(l0.stripes[0].offset, l1.stripes[0].offset);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn lru_evicts_smallest_issued_at_ms_on_capacity_hit() {
        let mgr = MdsLayoutManager::new(
            fixed_key(),
            MdsLayoutConfig {
                max_entries: 3,
                ..cfg_with_nodes(vec!["n1:2052"])
            },
        );
        for i in 0u64..5 {
            let _ = mgr.layout_get(
                OrgId(uuid::Uuid::nil()),
                NamespaceId(uuid::Uuid::nil()),
                comp(u128::from(200 + i)),
                0,
                1_048_576,
                LayoutIoMode::Read,
                1000 + i * 100, // monotonically advancing issued_at
            );
        }
        // Cap is 3 — after 5 inserts only the 3 newest survive.
        assert_eq!(mgr.active_count(), 3);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn get_device_info_resolves_active_layout_devices() {
        let mgr = MdsLayoutManager::new(fixed_key(), cfg_with_nodes(vec!["10.0.0.11:2052"]));
        let layout = mgr.layout_get(
            OrgId(uuid::Uuid::nil()),
            NamespaceId(uuid::Uuid::nil()),
            comp(300),
            0,
            1_048_576,
            LayoutIoMode::Read,
            1000,
        );
        let device_id = layout.stripes[0].device_id;
        let info = mgr.get_device_info(&device_id).expect("device known");
        assert_eq!(info.addresses.len(), 1);
        assert_eq!(info.addresses[0].netid, "tcp");
        // 2052 = 8 * 256 + 4 → ".8.4"
        assert_eq!(info.addresses[0].uaddr, "10.0.0.11.8.4");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn get_device_info_returns_none_for_unknown_device() {
        let mgr = MdsLayoutManager::new(fixed_key(), cfg_with_nodes(vec!["n1:2052"]));
        assert!(mgr.get_device_info(&[0xff; 16]).is_none());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn host_port_to_uaddr_handles_ipv4() {
        assert_eq!(host_port_to_uaddr("10.0.0.11:2049"), "10.0.0.11.8.1");
        assert_eq!(host_port_to_uaddr("127.0.0.1:80"), "127.0.0.1.0.80");
    }

    /// Phase 15c.5 step 3: an IP literal must round-trip through
    /// the resolver without DNS — the fast path that production
    /// IPv4 deployments rely on.
    #[tokio::test(flavor = "multi_thread")]
    async fn host_port_to_resolved_uaddr_passes_ipv4_literal_through() {
        let r = host_port_to_resolved_uaddr("10.0.0.11:2052").unwrap();
        assert_eq!(r.netid, "tcp");
        assert_eq!(r.uaddr, "10.0.0.11.8.4");
    }

    /// Phase 15c.5 step 3: an IPv6 literal returns netid=tcp6 and
    /// the colon-form universal address.
    #[tokio::test(flavor = "multi_thread")]
    async fn host_port_to_resolved_uaddr_passes_ipv6_literal_through() {
        let r = host_port_to_resolved_uaddr("[::1]:2052").unwrap();
        assert_eq!(r.netid, "tcp6");
        assert!(r.uaddr.ends_with(".8.4"));
    }

    /// Phase 15c.5 step 3: a hostname with no DNS entry returns
    /// `None` so the GETDEVICEINFO handler can omit the device.
    /// This is the "kiseki-node1.8.4 fallback" regression check.
    #[tokio::test(flavor = "multi_thread")]
    async fn host_port_to_resolved_uaddr_returns_none_for_unresolvable() {
        // ".invalid" is reserved by RFC 6761 — guaranteed to fail DNS.
        assert!(host_port_to_resolved_uaddr("nonexistent.invalid:2052").is_none());
    }
}

// =============================================================================
// Legacy LayoutManager (kept until 15b's op_layoutget rewrite)
// =============================================================================

/// pNFS layout type.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LayoutType {
    /// File-based layout (RFC 5661 §13).
    File,
    /// Block-based layout (RFC 5663).
    Block,
}

/// A single device mapping within a layout.
#[derive(Clone, Debug)]
pub struct LayoutSegment {
    /// Offset in the file.
    pub offset: u64,
    /// Length of this segment.
    pub length: u64,
    /// Storage node address holding this segment's data.
    pub device_addr: String,
    /// Device-specific identifier (chunk ID or extent reference).
    pub device_id: Vec<u8>,
    /// Whether this segment is for read, write, or both.
    pub iomode: IoMode,
}

/// I/O mode for a layout segment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IoMode {
    /// Read-only access.
    Read,
    /// Read-write access.
    ReadWrite,
}

/// pNFS layout for a file.
#[derive(Clone, Debug)]
pub struct Layout {
    /// Layout type.
    pub layout_type: LayoutType,
    /// File identifier.
    pub file_id: u64,
    /// Segments making up the layout.
    pub segments: Vec<LayoutSegment>,
    /// Layout stateid (opaque, for return/recall).
    pub stateid: [u8; 16],
}

/// pNFS layout manager.
pub struct LayoutManager {
    /// Active layouts keyed by `file_id`.
    layouts: std::collections::HashMap<u64, Layout>,
    /// Storage node addresses for device ID resolution.
    storage_nodes: Vec<String>,
}

impl LayoutManager {
    /// Create a new layout manager with the given storage node addresses.
    #[must_use]
    pub fn new(storage_nodes: Vec<String>) -> Self {
        Self {
            layouts: std::collections::HashMap::new(),
            storage_nodes,
        }
    }

    /// LAYOUTGET: compute a layout for a file.
    ///
    /// Returns segments distributed across available storage nodes
    /// using round-robin striping.
    pub fn layout_get(&mut self, file_id: u64, offset: u64, length: u64, iomode: IoMode) -> Layout {
        if let Some(existing) = self.layouts.get(&file_id) {
            return existing.clone();
        }

        let stripe_size: u64 = 1024 * 1024; // 1 MiB stripes
        let num_nodes = self.storage_nodes.len().max(1);
        let mut segments = Vec::new();
        let mut pos = offset;
        let end = offset + length;

        while pos < end {
            let seg_len = stripe_size.min(end - pos);
            #[allow(clippy::cast_possible_truncation)]
            let node_idx = ((pos / stripe_size) as usize) % num_nodes;
            segments.push(LayoutSegment {
                offset: pos,
                length: seg_len,
                device_addr: self
                    .storage_nodes
                    .get(node_idx)
                    .cloned()
                    .unwrap_or_else(|| "localhost:9100".into()),
                device_id: file_id.to_le_bytes().to_vec(),
                iomode,
            });
            pos += seg_len;
        }

        // Generate a stateid.
        let mut stateid = [0u8; 16];
        stateid[..8].copy_from_slice(&file_id.to_le_bytes());
        stateid[8..16].copy_from_slice(&offset.to_le_bytes());

        let layout = Layout {
            layout_type: LayoutType::File,
            file_id,
            segments,
            stateid,
        };
        self.layouts.insert(file_id, layout.clone());
        layout
    }

    /// LAYOUTRETURN: release a layout.
    pub fn layout_return(&mut self, file_id: u64) -> bool {
        self.layouts.remove(&file_id).is_some()
    }

    /// Get number of active layouts.
    #[must_use]
    pub fn active_count(&self) -> usize {
        self.layouts.len()
    }
}

#[cfg(test)]
mod fh_tests {
    use super::*;

    fn fixed_key() -> PnfsFhMacKey {
        PnfsFhMacKey::from_bytes([0xab; 32])
    }

    fn fixed_handle(expiry_ms: u64) -> PnfsFileHandle {
        PnfsFileHandle::issue(
            &fixed_key(),
            OrgId(uuid::Uuid::from_bytes([0x11; 16])),
            NamespaceId(uuid::Uuid::from_bytes([0x22; 16])),
            CompositionId(uuid::Uuid::from_bytes([0x33; 16])),
            42,
            expiry_ms,
        )
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn fh_const_sizes_match_spec() {
        assert_eq!(PNFS_FH_BYTES, 76);
        assert_eq!(PNFS_FH_PAYLOAD_BYTES, 60);
        assert_eq!(PNFS_FH_MAC_BYTES, 16);
        assert_eq!(PNFS_FH_PAYLOAD_BYTES + PNFS_FH_MAC_BYTES, PNFS_FH_BYTES);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn encode_then_decode_roundtrips_all_fields() {
        let h = fixed_handle(1_000_000);
        let bytes = h.encode();
        assert_eq!(bytes.len(), PNFS_FH_BYTES);
        let back = PnfsFileHandle::decode(&bytes).expect("decode");
        assert_eq!(back, h);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn decode_wrong_length_rejected() {
        let err = PnfsFileHandle::decode(&[0u8; 75]).unwrap_err();
        assert_eq!(
            err,
            FhDecodeError::WrongLength {
                expected: 76,
                got: 75,
            }
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn validate_succeeds_with_correct_key_and_future_expiry() {
        let h = fixed_handle(u64::MAX);
        h.validate(&fixed_key(), 0).expect("valid");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn validate_rejects_wrong_key_with_mac_mismatch() {
        let h = fixed_handle(u64::MAX);
        let other_key = PnfsFhMacKey::from_bytes([0xcd; 32]);
        let err = h.validate(&other_key, 0).unwrap_err();
        assert_eq!(err, FhValidateError::MacMismatch);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn validate_rejects_tampered_payload_byte() {
        let h = fixed_handle(u64::MAX);
        let mut bytes = h.encode();
        bytes[10] ^= 0x01; // flip a bit inside tenant_id
        let tampered = PnfsFileHandle::decode(&bytes).expect("decode");
        let err = tampered.validate(&fixed_key(), 0).unwrap_err();
        assert_eq!(err, FhValidateError::MacMismatch);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn validate_rejects_expired_fh() {
        let h = fixed_handle(1_000); // expiry_ms = 1000
        let err = h.validate(&fixed_key(), 5_000).unwrap_err();
        assert_eq!(
            err,
            FhValidateError::Expired {
                expiry_ms: 1_000,
                now_ms: 5_000,
            }
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn validate_rejects_at_exact_expiry_boundary() {
        // ADR-038 §D4.4 wording: `expiry_ms > now_ms` — equality is expired.
        let h = fixed_handle(5_000);
        assert!(matches!(
            h.validate(&fixed_key(), 5_000),
            Err(FhValidateError::Expired { .. })
        ));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn derive_pnfs_fh_mac_key_is_deterministic() {
        let master = [0x42; 32];
        let cluster = [0x77; 16];
        let k1 = derive_pnfs_fh_mac_key(&master, &cluster);
        let k2 = derive_pnfs_fh_mac_key(&master, &cluster);
        assert_eq!(*k1.material(), *k2.material());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn derive_pnfs_fh_mac_key_differs_per_cluster_id() {
        let master = [0x42; 32];
        let k_a = derive_pnfs_fh_mac_key(&master, &[0x01; 16]);
        let k_b = derive_pnfs_fh_mac_key(&master, &[0x02; 16]);
        assert_ne!(*k_a.material(), *k_b.material());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn derive_pnfs_fh_mac_key_differs_per_master_key() {
        let cluster = [0x77; 16];
        let k_a = derive_pnfs_fh_mac_key(&[0x01; 32], &cluster);
        let k_b = derive_pnfs_fh_mac_key(&[0x02; 32], &cluster);
        assert_ne!(*k_a.material(), *k_b.material());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn fh_uses_domain_separation_tag() {
        // If the MAC input were just the payload (no PNFS_FH_MAC_DOMAIN
        // prefix), this round-trip with a manually-computed
        // hmac-without-tag would validate. Asserting that it does NOT
        // pins the domain-separation requirement.
        use aws_lc_rs::hmac;
        let key = fixed_key();
        let h = fixed_handle(u64::MAX);
        let payload = encode_payload(
            h.tenant_id,
            h.namespace_id,
            h.composition_id,
            h.stripe_index,
            h.expiry_ms,
        );

        let hmac_key = hmac::Key::new(hmac::HMAC_SHA256, key.material());
        let raw_mac_no_domain = hmac::sign(&hmac_key, &payload);
        let mut forged_mac = [0u8; PNFS_FH_MAC_BYTES];
        forged_mac.copy_from_slice(&raw_mac_no_domain.as_ref()[..PNFS_FH_MAC_BYTES]);

        let mut forged = h.clone();
        forged.mac = forged_mac;
        assert_eq!(
            forged.validate(&key, 0).unwrap_err(),
            FhValidateError::MacMismatch
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn fh_payload_field_widths_total_60() {
        // Sentinel test: if anyone changes ID widths or removes a field
        // they must update ADR-038 §D4.3 and this test together.
        let h = fixed_handle(0);
        let payload = encode_payload(
            h.tenant_id,
            h.namespace_id,
            h.composition_id,
            h.stripe_index,
            h.expiry_ms,
        );
        assert_eq!(payload.len(), 60);
        // First 16 bytes match raw uuid bytes.
        assert_eq!(&payload[0..16], h.tenant_id.0.as_bytes());
        // stripe_index at offset 48, big-endian.
        let stripe_be = &payload[48..52];
        assert_eq!(
            u32::from_be_bytes(stripe_be.try_into().unwrap()),
            h.stripe_index
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn issue_then_validate_with_same_key_succeeds() {
        let key = fixed_key();
        let h = PnfsFileHandle::issue(
            &key,
            OrgId(uuid::Uuid::from_bytes([0x11; 16])),
            NamespaceId(uuid::Uuid::from_bytes([0x22; 16])),
            CompositionId(uuid::Uuid::from_bytes([0x33; 16])),
            7,
            u64::MAX,
        );
        h.validate(&key, 0).expect("valid");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_nodes() -> Vec<String> {
        vec![
            "node1:9100".into(),
            "node2:9100".into(),
            "node3:9100".into(),
        ]
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn layout_get_covers_full_range() {
        let mut mgr = LayoutManager::new(test_nodes());
        let layout = mgr.layout_get(1, 0, 4 * 1024 * 1024, IoMode::Read);

        let total: u64 = layout.segments.iter().map(|s| s.length).sum();
        assert_eq!(total, 4 * 1024 * 1024);
        assert_eq!(layout.segments.first().unwrap().offset, 0);

        // Verify contiguous coverage.
        for w in layout.segments.windows(2) {
            assert_eq!(w[0].offset + w[0].length, w[1].offset);
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn segments_distributed_across_nodes() {
        let mut mgr = LayoutManager::new(test_nodes());
        let layout = mgr.layout_get(1, 0, 3 * 1024 * 1024, IoMode::ReadWrite);

        let addrs: Vec<&str> = layout
            .segments
            .iter()
            .map(|s| s.device_addr.as_str())
            .collect();
        assert_eq!(addrs, vec!["node1:9100", "node2:9100", "node3:9100"]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn layout_return_removes_layout() {
        let mut mgr = LayoutManager::new(test_nodes());
        mgr.layout_get(42, 0, 1024 * 1024, IoMode::Read);
        assert_eq!(mgr.active_count(), 1);

        assert!(mgr.layout_return(42));
        assert_eq!(mgr.active_count(), 0);

        // Returning again yields false.
        assert!(!mgr.layout_return(42));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn repeat_layout_get_returns_cached() {
        let mut mgr = LayoutManager::new(test_nodes());
        let l1 = mgr.layout_get(7, 0, 2 * 1024 * 1024, IoMode::Read);
        let l2 = mgr.layout_get(7, 0, 2 * 1024 * 1024, IoMode::Read);

        assert_eq!(l1.stateid, l2.stateid);
        assert_eq!(l1.segments.len(), l2.segments.len());
        assert_eq!(mgr.active_count(), 1);
    }
}
