//! What a short-lived S3 key stands for (ADR-059 D4). It is sealed in the session token
//! that goes with the key, and stored nowhere.

use kiseki_common::rights::Identity;
use serde::{Deserialize, Serialize};

use super::providers::{Providers, Under};
use super::Vouched;

/// How long a key lives if nobody asks for another time, in seconds.
pub const DEFAULT_LIFE_S: u64 = 60 * 60;
/// What may be asked for.
pub const LIFE_S: std::ops::RangeInclusive<u64> = 15 * 60..=12 * 60 * 60;

/// Who a short-lived key was given to, and what that rests on.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Session {
    /// The id of the key.
    pub key: String,
    /// Whom the tenant's provider vouched for.
    pub who: Identity,
    /// It holds before this second (Unix time).
    pub expires: u64,
    /// Under what they were vouched for.
    pub under: Under,
}

/// Why a session does not count.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Over {
    /// Its time is over.
    Expired,
    /// The tenant's admin ended it, or took away what it rests on.
    Ended,
}

impl Session {
    /// A session for the key `key`, made at `now` for so long as `asked`, a time in
    /// [`LIFE_S`]. It does not outlive the token that it is made from (`I-Acc1`).
    #[must_use]
    pub fn new(key: String, (who, under): (Vouched, Under), now: u64, asked: Option<u64>) -> Self {
        let life = asked.unwrap_or(DEFAULT_LIFE_S).min(*LIFE_S.end());
        Self {
            key,
            expires: who.expires.min(now.saturating_add(life)),
            who: who.identity,
            under,
        }
    }

    /// Whether it counts at `now` with these providers.
    ///
    /// # Errors
    /// See [`Over`].
    pub fn counts(&self, providers: &Providers, now: u64) -> Result<(), Over> {
        if now >= self.expires {
            return Err(Over::Expired);
        }
        let vouched = self.under.issuer == self.who.issuer && providers.still_counts(&self.under);
        vouched.then_some(()).ok_or(Over::Ended)
    }
}

/// What the pass in a client's own certificate stands for, by which it says over NFS who it
/// is (ADR-059 D3).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Pass {
    /// SHA-256 of the public key, as a certificate has it (`SubjectPublicKeyInfo`). It is of
    /// no use without the private one.
    pub of: [u8; 32],
    /// Who it was given to, by the same rules as an S3 key.
    pub session: Session,
}
