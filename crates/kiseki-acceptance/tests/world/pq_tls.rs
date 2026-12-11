#![allow(clippy::unwrap_used, clippy::expect_used)]
//! Post-quantum key-exchange state for the fabric mTLS handshake
//! scenarios (assumption A-R2, RFC 8446 §4.2.8).
//!
//! Holds the outcome of a real TLS 1.3 handshake driven through the
//! production `kiseki_transport::config::TlsConfig` builders, so the
//! Then steps can assert on the negotiated key-exchange group rather
//! than on a configuration value.

/// Outcome of one completed fabric mTLS handshake.
pub struct PqTlsState {
    /// Key-exchange group the *client* negotiated, as reported by
    /// rustls after the handshake completed. `None` until a When step
    /// has run a handshake.
    pub client_group: Option<rustls::NamedGroup>,
    /// The same, as reported independently by the server end.
    pub server_group: Option<rustls::NamedGroup>,
    /// Groups offered by the production client config, in preference
    /// order (first = most preferred).
    pub offered_groups: Vec<rustls::NamedGroup>,
    /// Application bytes echoed back over the established session —
    /// proves the negotiated group produced a working data channel,
    /// not just a handshake that reported a name.
    pub echoed: Option<Vec<u8>>,
}

impl PqTlsState {
    pub fn new() -> Self {
        Self {
            client_group: None,
            server_group: None,
            offered_groups: Vec::new(),
            echoed: None,
        }
    }
}

impl Default for PqTlsState {
    fn default() -> Self {
        Self::new()
    }
}
