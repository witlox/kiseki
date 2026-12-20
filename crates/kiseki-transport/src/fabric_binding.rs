//! Binding a fabric certificate's node identity to one Raft voter (D38b S3a;
//! D32a, D38c-d).
//!
//! A node is named by its host name, which `roles::is_node_name` has already
//! checked (lower case, no trailing dot). The leader decides which voter an
//! authenticated caller is by matching that name against the hosts in
//! `KISEKI_RAFT_PEERS`. The match is pure: DNS is never consulted, so the
//! answer cannot depend on a resolver.
//!
//! - An identity is IPv4 only when it parses as an `Ipv4Addr` *and* prints
//!   back as the same text. A name whose last label is all digits, or starts
//!   `0x`, is refused in every profile: resolvers read `127.1`, `010.0.0.1`
//!   or `2130706433` as addresses (S2 review, F3).
//! - Peer hosts are lower-cased and lose one trailing root dot (S2 review,
//!   F5: certificates refuse those spellings, so normalising happens here).
//!   A bracketed host is IPv6, which no SPIFFE segment can name; it never
//!   binds.
//! - A name never equals an address.
//! - The admission decision is the verified kernel
//!   `spiffe_san_kernel::fabric_binding_admitted`: exactly one matching
//!   voter, and no IP identity in production (D32a).

use std::net::Ipv4Addr;

use kiseki_common::spiffe_san_kernel::fabric_binding_admitted;

use crate::roles::is_node_name;

/// A node identity after classification.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NodeIdentity {
    /// A host name.
    Name(String),
    /// A canonical IPv4 literal (allowed in dev and test only, D32a).
    Ipv4(Ipv4Addr),
}

/// Why a fabric identity did not bind to a voter.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BindError {
    /// The certificate's id is not a node name, or reads as an address
    /// without being a canonical IPv4 literal.
    BadIdentity(String),
    /// A `KISEKI_RAFT_PEERS` host is not a node name or canonical IPv4
    /// literal: a configuration error, refused rather than skipped.
    BadPeerHost(String),
    /// No voter carries this identity.
    NoMatch(String),
    /// More than one voter carries this identity.
    Ambiguous(String),
    /// An IP identity in a production cluster (D32a).
    IpInProduction(String),
}

impl std::fmt::Display for BindError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::BadIdentity(s) => write!(f, "fabric id {s:?} is not a node name"),
            Self::BadPeerHost(s) => write!(f, "raft peer host {s:?} is not a node name"),
            Self::NoMatch(s) => write!(f, "fabric id {s:?} names no raft voter"),
            Self::Ambiguous(s) => write!(f, "fabric id {s:?} names more than one raft voter"),
            Self::IpInProduction(s) => {
                write!(f, "fabric id {s:?} is an IP address, refused in production")
            }
        }
    }
}

/// Classify a certificate's fabric id.
///
/// # Errors
/// `BadIdentity` when it is not a node name, or reads as an address without
/// being a canonical IPv4 literal.
pub fn classify_identity(text: &str) -> Result<NodeIdentity, BindError> {
    classify(text).ok_or_else(|| BindError::BadIdentity(text.to_owned()))
}

/// `None` when `text` is neither a node name nor a canonical IPv4 literal.
fn classify(text: &str) -> Option<NodeIdentity> {
    if !is_node_name(text) {
        return None;
    }
    if let Ok(ip) = text.parse::<Ipv4Addr>() {
        if ip.to_string() == text {
            return Some(NodeIdentity::Ipv4(ip));
        }
    }
    // `is_node_name` guarantees at least one non-empty label.
    let last = text.rsplit('.').next().unwrap_or(text);
    let ip_like = last.bytes().all(|b| b.is_ascii_digit()) || last.starts_with("0x");
    (!ip_like).then(|| NodeIdentity::Name(text.to_owned()))
}

/// Classify the host of a `host:port` peer entry. `Ok(None)` for a
/// bracketed IPv6 host, which never binds.
///
/// # Errors
/// `BadPeerHost` when the host, normalised, is neither a node name nor a
/// canonical IPv4 literal.
pub fn classify_peer_host(addr: &str) -> Result<Option<NodeIdentity>, BindError> {
    let bad = || BindError::BadPeerHost(addr.to_owned());
    let (host, port) = addr.rsplit_once(':').ok_or_else(bad)?;
    // A numeric port (review F2): `n1:`, `n1:abc` or a trailing space is a
    // configuration error, not a host.
    if port.parse::<u16>().is_err() {
        return Err(bad());
    }
    // A bracketed host must be an IPv6 literal, which never binds; anything
    // else in brackets is refused, not skipped (review F2).
    if let Some(inner) = host.strip_prefix('[') {
        let v6 = inner
            .strip_suffix(']')
            .and_then(|h| h.parse::<std::net::Ipv6Addr>().ok());
        return v6.map(|_| None).ok_or_else(bad);
    }
    let lower = host.to_ascii_lowercase();
    let host = lower.strip_suffix('.').unwrap_or(&lower);
    classify(host).map(Some).ok_or_else(bad)
}

/// The one voter a fabric id names.
///
/// `voters` are `(raft_id, "host:port")` entries for the current voters.
///
/// # Errors
/// See [`BindError`]. Any malformed peer host refuses the whole binding.
pub fn bind_fabric_identity(
    fabric_id: &str,
    voters: &[(u64, String)],
    production: bool,
) -> Result<u64, BindError> {
    let identity = classify_identity(fabric_id)?;
    let mut matches = Vec::new();
    for (raft_id, addr) in voters {
        if classify_peer_host(addr)?.as_ref() == Some(&identity) {
            matches.push(*raft_id);
        }
    }
    let is_ip = matches!(identity, NodeIdentity::Ipv4(_));
    let count = u32::try_from(matches.len()).unwrap_or(u32::MAX);
    if fabric_binding_admitted(count, is_ip, production) {
        return Ok(matches[0]);
    }
    let id = fabric_id.to_owned();
    Err(match count {
        0 => BindError::NoMatch(id),
        1 => BindError::IpInProduction(id),
        _ => BindError::Ambiguous(id),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn peers(list: &[(u64, &str)]) -> Vec<(u64, String)> {
        list.iter().map(|(id, a)| (*id, (*a).to_owned())).collect()
    }

    #[test]
    fn identities_are_names_or_canonical_ipv4() {
        assert_eq!(
            classify_identity("n1.rack4.example.org"),
            Ok(NodeIdentity::Name("n1.rack4.example.org".into()))
        );
        assert_eq!(
            classify_identity("node-1"),
            Ok(NodeIdentity::Name("node-1".into()))
        );
        assert_eq!(
            classify_identity("10.0.0.7"),
            Ok(NodeIdentity::Ipv4(Ipv4Addr::new(10, 0, 0, 7)))
        );
        // S2 review F3: every one of these is an address to a resolver.
        for ip_like in [
            "127.1",
            "0x7f.0.0.1",
            "010.0.0.1",
            "2130706433",
            "10.0.0.07",
            "9",
            "n1.0x1f",
        ] {
            assert!(
                matches!(classify_identity(ip_like), Err(BindError::BadIdentity(_))),
                "{ip_like} classified as a name"
            );
        }
        for bad in ["Node-1", "n1.example.org.", ""] {
            assert!(
                matches!(classify_identity(bad), Err(BindError::BadIdentity(_))),
                "{bad}"
            );
        }
    }

    #[test]
    fn peer_hosts_are_normalised_then_classified() {
        assert_eq!(
            classify_peer_host("N1.Example.ORG.:9100"),
            Ok(Some(NodeIdentity::Name("n1.example.org".into())))
        );
        assert_eq!(
            classify_peer_host("10.0.0.7:9100"),
            Ok(Some(NodeIdentity::Ipv4(Ipv4Addr::new(10, 0, 0, 7))))
        );
        assert_eq!(classify_peer_host("[::1]:9100"), Ok(None));
        for bad in [
            "127.1:9100",
            "n_1:9100",
            "no-port",
            "n1..x:9100",
            ":9100",
            // Review F2: a doubled trailing dot, an extra colon, a bracketed
            // name, and ports that are not numbers.
            "n1.example.org..:9100",
            "n1:9100:extra",
            "[n1.example.org]:9100",
            "x[::1]:9100",
            "n1:",
            "n1:abc",
            "n1:9100 ",
        ] {
            assert!(
                matches!(classify_peer_host(bad), Err(BindError::BadPeerHost(_))),
                "{bad}"
            );
        }
    }

    #[test]
    fn a_fabric_id_binds_to_exactly_one_voter() {
        let v = peers(&[
            (1, "n1.example.org:9100"),
            (2, "N2.example.org.:9100"),
            (3, "n3.example.org:9100"),
        ]);
        assert_eq!(bind_fabric_identity("n1.example.org", &v, true), Ok(1));
        assert_eq!(
            bind_fabric_identity("n2.example.org", &v, true),
            Ok(2),
            "the peer host is normalised"
        );
        assert!(matches!(
            bind_fabric_identity("n4.example.org", &v, false),
            Err(BindError::NoMatch(_))
        ));
        let dup = peers(&[(1, "n1.example.org:9100"), (2, "n1.example.org:9200")]);
        assert!(matches!(
            bind_fabric_identity("n1.example.org", &dup, false),
            Err(BindError::Ambiguous(_))
        ));
        // A bad peer entry refuses the whole binding rather than being skipped.
        let bad = peers(&[(1, "n1.example.org:9100"), (2, "127.1:9100")]);
        assert!(matches!(
            bind_fabric_identity("n1.example.org", &bad, false),
            Err(BindError::BadPeerHost(_))
        ));
        assert!(matches!(
            bind_fabric_identity("Node-1", &v, false),
            Err(BindError::BadIdentity(_))
        ));
    }

    #[test]
    fn an_ip_identity_binds_only_outside_production() {
        let v = peers(&[
            (1, "10.0.0.1:9100"),
            (2, "10.0.0.2:9100"),
            (3, "[::1]:9100"),
        ]);
        assert_eq!(bind_fabric_identity("10.0.0.2", &v, false), Ok(2));
        assert!(matches!(
            bind_fabric_identity("10.0.0.2", &v, true),
            Err(BindError::IpInProduction(_))
        ));
        // A name never equals an address, in either direction.
        let named = peers(&[(1, "localhost:9100")]);
        assert!(matches!(
            bind_fabric_identity("127.0.0.1", &named, false),
            Err(BindError::NoMatch(_))
        ));
        let addressed = peers(&[(1, "127.0.0.1:9100")]);
        assert!(matches!(
            bind_fabric_identity("localhost", &addressed, false),
            Err(BindError::NoMatch(_))
        ));
    }
}
