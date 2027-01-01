//! What a client shows beside the tenant in its certificate (ADR-059 D3).

use std::fmt;
use std::sync::Arc;

/// Longer tokens are not kept. The check of a token has the same limit.
const MAX_TOKEN_BYTES: usize = 8 * 1024;

/// What says who in the tenant asks. Its `Debug` leaves the token out.
#[derive(Clone, Default)]
pub struct Shown {
    token: Option<Arc<str>>,
    admin: Option<Arc<str>>,
    /// The certificate's.
    valid_until_ms: Option<u64>,
    /// The digest of the certificate.
    certificate: Option<[u8; 32]>,
}

impl fmt::Debug for Shown {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Shown")
            .field("token", &self.token.is_some())
            .field("admin", &self.admin)
            .field("valid_until_ms", &self.valid_until_ms)
            .finish_non_exhaustive()
    }
}

impl Shown {
    /// By a certificate alone.
    #[must_use]
    pub fn by(certificate: &[u8]) -> Self {
        use kiseki_transport::roles::{tenant_admin_name, valid_until_ms};
        Self {
            token: None,
            admin: tenant_admin_name(certificate).map(Arc::from),
            // One that does not say it is over.
            valid_until_ms: Some(valid_until_ms(certificate).unwrap_or(0)),
            certificate: Some(kiseki_crypto::chunk_id::digest_of(certificate)),
        }
    }

    /// The client shows this as its token, in place of the one before. What cannot be a
    /// token is kept as an empty one, which never holds: whoever shows something wrong is
    /// not served as if they had shown nothing.
    pub fn show(&mut self, token: &[u8]) {
        let token = Some(token).filter(|t| t.len() <= MAX_TOKEN_BYTES);
        let token = token.and_then(|t| std::str::from_utf8(t).ok());
        self.token = Some(Arc::from(token.unwrap_or_default()));
    }

    /// The token.
    #[must_use]
    pub fn token(&self) -> Option<&str> {
        self.token.as_deref()
    }

    /// Until when the certificate is valid, if there is one.
    #[must_use]
    pub fn valid_until_ms(&self) -> Option<u64> {
        self.valid_until_ms
    }

    /// What tells the certificate from any other.
    #[must_use]
    pub fn certificate(&self) -> Option<[u8; 32]> {
        self.certificate
    }

    /// The name of the tenant's admin.
    #[must_use]
    pub fn tenant_admin(&self) -> Option<&str> {
        self.admin.as_deref()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_cannot_be_a_token_is_not_taken_for_none() {
        let mut shown = Shown::default();
        assert_eq!(shown.token(), None);
        shown.show(b"a.b.c");
        assert_eq!(shown.token(), Some("a.b.c"));
        for wrong in [&b""[..], &[0xff], &[b'a'; MAX_TOKEN_BYTES + 1]] {
            shown.show(wrong);
            assert_eq!(shown.token(), Some(""));
        }
        shown.show(&[b'a'; MAX_TOKEN_BYTES]);
        assert_eq!(shown.token().map(str::len), Some(MAX_TOKEN_BYTES));
    }

    #[test]
    fn a_token_is_not_printed() {
        let mut shown = Shown::default();
        shown.show(b"secret");
        assert!(!format!("{shown:?}").contains("secret"));
    }
}
