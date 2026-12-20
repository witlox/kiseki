//! SPIFFE SVID identity extraction (I-Auth1).
//!
//! Parses SPIFFE URIs from X.509 certificates presented during mTLS.
//! Format: `spiffe://<trust-domain>/<workload-path>`

pub use kiseki_common::spiffe_san_kernel;

/// A parsed SPIFFE SVID URI.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpiffeId {
    /// Trust domain (e.g., "kiseki.prod").
    pub trust_domain: String,
    /// Workload path segments (e.g., `["ns", "default", "sa", "data-gateway"]`).
    pub path: Vec<String>,
}

impl SpiffeId {
    /// Parse a SPIFFE URI. Returns `None` if the format is invalid.
    #[must_use]
    ///
    /// The SPIFFE ID standard's grammar is applied (2026-12-20, D38c-d):
    /// - the scheme is exactly `spiffe://`;
    /// - the trust domain uses only `a-z 0-9 . - _`, so no port,
    ///   userinfo or upper case;
    /// - each path segment is non-empty, uses only `A-Z a-z 0-9 . - _`,
    ///   and is not `.` or `..`; a trailing slash is an empty segment;
    /// - no percent-encoding, query or fragment;
    /// - at most 2048 bytes.
    ///
    /// Before, no character was checked and empty segments were dropped, so
    /// `spiffe://cluster/fabric//node-1` read as `fabric/node-1`.
    pub fn parse(uri: &str) -> Option<Self> {
        if uri.len() > 2048 {
            return None;
        }
        let rest = uri.strip_prefix("spiffe://")?;
        let (domain, path_str) = rest.split_once('/')?;
        let domain_ok = domain.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'-' | b'_')
        });
        if !domain_ok {
            return None;
        }

        let path: Vec<String> = path_str.split('/').map(String::from).collect();
        let segments_ok = path.iter().all(|seg| {
            !seg.is_empty()
                && seg != "."
                && seg != ".."
                && seg
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
        });
        if !segments_ok {
            return None;
        }

        // SPIFFE spec requires non-empty trust domain and at least one non-empty path segment.
        if !spiffe_san_kernel::spiffe_domain_and_path_nonempty(
            domain.len() as u64,
            path.len() as u64,
        ) {
            return None;
        }

        Some(Self {
            trust_domain: domain.to_owned(),
            path,
        })
    }

    /// Full URI representation.
    #[must_use]
    pub fn uri(&self) -> String {
        format!("spiffe://{}/{}", self.trust_domain, self.path.join("/"))
    }

    /// Check if this ID belongs to a given trust domain.
    #[must_use]
    pub fn in_domain(&self, domain: &str) -> bool {
        self.trust_domain == domain
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_valid_spiffe() {
        let id = SpiffeId::parse("spiffe://kiseki.prod/ns/default/sa/gateway").unwrap();
        assert_eq!(id.trust_domain, "kiseki.prod");
        assert_eq!(id.path, vec!["ns", "default", "sa", "gateway"]);
    }

    #[test]
    fn parse_minimal_path() {
        let id = SpiffeId::parse("spiffe://example.com/workload").unwrap();
        assert_eq!(id.trust_domain, "example.com");
        assert_eq!(id.path, vec!["workload"]);
    }

    #[test]
    fn roundtrip() {
        let uri = "spiffe://kiseki.prod/ns/default/sa/gateway";
        let id = SpiffeId::parse(uri).unwrap();
        assert_eq!(id.uri(), uri);
    }

    #[test]
    fn invalid_no_scheme() {
        assert!(SpiffeId::parse("https://example.com/path").is_none());
    }

    #[test]
    fn invalid_empty_path() {
        // SPIFFE spec requires at least one path segment.
        assert!(SpiffeId::parse("spiffe://domain.com/").is_none());
    }

    #[test]
    fn invalid_empty_domain() {
        assert!(SpiffeId::parse("spiffe:///path").is_none());
    }

    /// The SPIFFE ID standard's grammar (D38c-d check, 2026-12-20). Before,
    /// the parser checked no characters and dropped empty segments, so
    /// `spiffe://cluster/fabric//node-1` read as `fabric/node-1`.
    #[test]
    fn malformed_ids_are_refused() {
        for bad in [
            "spiffe://cluster/fabric//node-1", // empty segment
            "spiffe://cluster/fabric/node-1/", // trailing slash
            "spiffe://cluster/./node-1",       // dot segment
            "spiffe://cluster/fabric/..",      // dot-dot segment
            "spiffe://Cluster/fabric/node-1",  // upper-case trust domain
            "spiffe://cluster:8443/fabric/n1", // port in the trust domain
            "spiffe://u@cluster/fabric/n1",    // userinfo
            "spiffe://cluster/fabric/n%2F1",   // percent-encoding
            "spiffe://cluster/fabric/n1?x=1",  // query
            "spiffe://cluster/fabric/n1#f",    // fragment
            "spiffe://cluster/fabric/n 1",     // space
            "SPIFFE://cluster/fabric/n1",      // scheme case
        ] {
            assert_eq!(SpiffeId::parse(bad), None, "{bad} parsed");
        }
        // The 2048-byte limit at its boundary (review F2).
        let prefix = "spiffe://cluster/";
        let at_limit = format!("{prefix}{}", "a".repeat(2048 - prefix.len()));
        assert_eq!(at_limit.len(), 2048);
        assert!(
            SpiffeId::parse(&at_limit).is_some(),
            "a 2048-byte ID was refused"
        );
        let over = format!("{prefix}{}", "a".repeat(2049 - prefix.len()));
        assert_eq!(SpiffeId::parse(&over), None, "a 2049-byte ID parsed");
        // Upper case, dots, dashes and underscores are legal in a path.
        assert_eq!(
            SpiffeId::parse("spiffe://kiseki.local/Org_1/wl-a.b")
                .unwrap()
                .path,
            vec!["Org_1", "wl-a.b"]
        );
    }

    #[test]
    fn domain_check() {
        let id = SpiffeId::parse("spiffe://kiseki.prod/svc").unwrap();
        assert!(id.in_domain("kiseki.prod"));
        assert!(!id.in_domain("other.domain"));
    }
}
