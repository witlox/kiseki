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

/// The startup verdict on `KISEKI_RAFT_PEERS` (D38b S3b).
///
/// Refused in every profile: a repeated Raft id, or a host that is neither
/// a node name nor a canonical IPv4 literal (S3a review F3: one bad peer
/// would otherwise refuse every later binding).
///
/// With more than one voter, refused in production and returned as a
/// warning in dev and test:
/// - an IP host, IPv4 or bracketed IPv6 (D32a; landed with the GCP move to
///   FQDNs, D39c);
/// - one host listed under two ids, after folding case and one trailing
///   dot. No certificate could bind to either id. The loopback test
///   harness lists every voter this way.
///
/// A single voter is never refused for its address (S3 design).
///
/// # Errors
/// The first refusal, as an operator-facing message.
pub fn raft_peer_verdict(peers: &[(u64, String)], production: bool) -> Result<Vec<String>, String> {
    let mut ids = std::collections::BTreeSet::new();
    let mut hosts: Vec<(u64, Option<NodeIdentity>)> = Vec::new();
    for (id, addr) in peers {
        if !ids.insert(*id) {
            return Err(format!("KISEKI_RAFT_PEERS lists raft id {id} twice"));
        }
        let host = classify_peer_host(addr).map_err(|e| format!("KISEKI_RAFT_PEERS: {e}"))?;
        hosts.push((*id, host));
    }
    if peers.len() < 2 {
        return Ok(Vec::new());
    }
    let mut warnings = Vec::new();
    let mut flag = |msg: String| -> Result<(), String> {
        if production {
            Err(format!("{msg}: refused under the production profile"))
        } else {
            warnings.push(msg);
            Ok(())
        }
    };
    for (id, host) in &hosts {
        if !matches!(host, Some(NodeIdentity::Name(_))) {
            flag(format!(
                "raft voter {id} is listed by IP address; a node's identity is its FQDN (D32a)"
            ))?;
        }
    }
    for (i, (id, host)) in hosts.iter().enumerate() {
        let Some(host) = host else { continue };
        if let Some((other, _)) = hosts[..i].iter().find(|(_, h)| h.as_ref() == Some(host)) {
            flag(format!(
                "raft voters {other} and {id} share a host, so more than one voter \
                 carries that identity and neither can bind"
            ))?;
        }
    }
    Ok(warnings)
}

/// The startup verdict on this node's own fabric certificate (D38b S3b):
/// with more than one voter, its fabric id must bind to `self_id`.
/// `fabric_id` is `None` when the certificate carries no unique fabric id.
///
/// `Ok(None)` when it binds, or with a single voter. `Ok(Some(warning))`
/// when it does not, in dev and test.
///
/// # Errors
/// Production, when the certificate does not bind to `self_id`: the
/// leader would refuse every audit record this node forwards, and the
/// certificate may belong to another voter.
pub fn own_binding_verdict(
    fabric_id: Option<&str>,
    self_id: u64,
    voters: &[(u64, String)],
    production: bool,
) -> Result<Option<String>, String> {
    if voters.len() < 2 {
        return Ok(None);
    }
    let msg = match fabric_id {
        None => "this node's certificate carries no unique fabric id".to_owned(),
        Some(fid) => match bind_fabric_identity(fid, voters, production) {
            Ok(id) if id == self_id => return Ok(None),
            Ok(id) => format!(
                "this node's certificate ({fid}) binds to raft voter {id}, not to this node ({self_id})"
            ),
            Err(e) => format!("this node's certificate does not bind to raft voter {self_id}: {e}"),
        },
    };
    if production {
        Err(format!("{msg}: refused under the production profile"))
    } else {
        Ok(Some(msg))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn peers(list: &[(u64, &str)]) -> Vec<(u64, String)> {
        list.iter().map(|(id, a)| (*id, (*a).to_owned())).collect()
    }

    /// S3b: refused in every profile — a repeated id, or a host that is
    /// neither a node name nor a canonical IPv4 literal (S3a review F3:
    /// one bad peer would later refuse every binding).
    #[test]
    fn a_repeated_id_or_bad_host_is_refused_in_every_profile() {
        for production in [true, false] {
            let dup = peers(&[(1, "n1.example:9300"), (1, "n2.example:9300")]);
            assert!(raft_peer_verdict(&dup, production).is_err(), "{production}");
            let bad = peers(&[(1, "n1.example:9300"), (2, "N_2:9300")]);
            assert!(raft_peer_verdict(&bad, production).is_err(), "{production}");
            let no_port = peers(&[(1, "n1.example:9300"), (2, "n2.example")]);
            assert!(
                raft_peer_verdict(&no_port, production).is_err(),
                "{production}"
            );
        }
    }

    /// S3b, D32a, D39c: with more than one voter, an IP host or one host
    /// listed under two ids is refused in production and a warning in dev
    /// and test. A single voter is never refused for its address.
    #[test]
    fn production_refuses_ip_and_shared_hosts_and_dev_warns() {
        let ip = peers(&[(1, "10.0.0.10:9300"), (2, "n2.example:9300")]);
        assert!(raft_peer_verdict(&ip, true).is_err());
        assert_eq!(raft_peer_verdict(&ip, false).map(|w| w.len()), Ok(1));
        let v6 = peers(&[(1, "[fd00::1]:9300"), (2, "n2.example:9300")]);
        assert!(raft_peer_verdict(&v6, true).is_err());
        assert_eq!(raft_peer_verdict(&v6, false).map(|w| w.len()), Ok(1));
        // The BDD harness: every voter on loopback, distinct ports.
        let shared = peers(&[(1, "127.0.0.1:9301"), (2, "127.0.0.1:9302")]);
        assert!(raft_peer_verdict(&shared, true).is_err());
        let warned = raft_peer_verdict(&shared, false).expect("dev runs");
        assert!(
            warned.iter().any(|w| w.contains("more than one")),
            "{warned:?}"
        );
        let named_twice = peers(&[(1, "n1.example:9301"), (2, "N1.example.:9302")]);
        assert!(
            raft_peer_verdict(&named_twice, true).is_err(),
            "folded spellings"
        );
        let single = peers(&[(1, "10.0.0.10:9300")]);
        assert_eq!(raft_peer_verdict(&single, true), Ok(vec![]));
        let good = peers(&[(1, "n1.example:9300"), (2, "n2.example:9300")]);
        assert_eq!(raft_peer_verdict(&good, true), Ok(vec![]));
    }

    /// S3b: the node's own fabric certificate binds to its own Raft id.
    /// Production refuses otherwise; dev and test warn.
    #[test]
    fn the_node_certificate_must_bind_to_its_own_id() {
        let v = peers(&[(1, "n1.example:9300"), (2, "n2.example:9300")]);
        assert_eq!(
            own_binding_verdict(Some("n1.example"), 1, &v, true),
            Ok(None)
        );
        assert!(own_binding_verdict(Some("n2.example"), 1, &v, true).is_err());
        assert!(own_binding_verdict(Some("n9.example"), 1, &v, true).is_err());
        assert!(
            own_binding_verdict(None, 1, &v, true).is_err(),
            "no fabric id"
        );
        assert!(matches!(
            own_binding_verdict(Some("n2.example"), 1, &v, false),
            Ok(Some(_))
        ));
        // A single voter, or no TLS identity to check against: nothing to bind.
        let one = peers(&[(1, "n1.example:9300")]);
        assert_eq!(
            own_binding_verdict(Some("other.example"), 1, &one, true),
            Ok(None)
        );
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
