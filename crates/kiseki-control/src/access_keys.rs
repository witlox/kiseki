//! S3 access keys (ADR-058 D1, D2): what `ControlService` needs to issue and
//! revoke them. The server implements it over the control-plane Raft and the
//! tenant's root.

use kiseki_common::ids::OrgId;
use tonic::Status;

/// How a node that does not lead the control plane answers. It has recorded
/// and attempted nothing, so `kiseki-admin` asks the next one.
pub const NOT_LEADER: &str = "this node does not lead the control plane; ask another one";

/// How many access keys a tenant may have.
pub const MAX_ACCESS_KEYS: usize = 100;

const PREFIX: &str = "KS";
/// Of a key that comes with a session token (ADR-059 D4).
const SESSION_PREFIX: &str = "KT";
/// Of a pass for NFS, which has a name in the audit log only (ADR-059 D3).
const PASS_PREFIX: &str = "KN";
const ID_LENGTH: usize = 20;
const LETTERS: &[u8; 32] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";

/// The id that 18 `random` bytes make: 5 bits of each.
#[must_use]
pub fn access_key_id(random: [u8; ID_LENGTH - PREFIX.len()]) -> String {
    id_of(PREFIX, random)
}

/// The same for a short-lived key.
#[must_use]
pub fn session_key_id(random: [u8; ID_LENGTH - PREFIX.len()]) -> String {
    id_of(SESSION_PREFIX, random)
}

/// The same for a pass.
#[must_use]
pub fn pass_id(random: [u8; ID_LENGTH - PREFIX.len()]) -> String {
    id_of(PASS_PREFIX, random)
}

fn id_of(prefix: &str, random: [u8; ID_LENGTH - PREFIX.len()]) -> String {
    let letters = random.map(|b| char::from(LETTERS[usize::from(b % 32)]));
    prefix.chars().chain(letters).collect()
}

/// Whether `text` has the form of an access key's id.
#[must_use]
pub fn is_access_key_id(text: &str) -> bool {
    has_form(PREFIX, text)
}

/// The same for a short-lived key.
#[must_use]
pub fn is_session_key_id(text: &str) -> bool {
    has_form(SESSION_PREFIX, text)
}

fn has_form(prefix: &str, text: &str) -> bool {
    let letters = text.strip_prefix(prefix);
    text.len() == ID_LENGTH
        && letters.is_some_and(|rest| rest.bytes().all(|b| LETTERS.contains(&b)))
}

/// An access key as the control plane keeps it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AccessKey {
    /// What a client signs with, beside the secret.
    pub id: String,
    /// When it was recorded, in milliseconds since 1970.
    pub issued_ms: u64,
}

/// A key that is not recorded yet. It has no `Debug`: the secret is in it.
pub struct NewAccessKey {
    /// Its id.
    pub id: String,
    /// Its secret, which is stored nowhere.
    pub secret: zeroize::Zeroizing<String>,
}

/// Where access keys are recorded.
#[tonic::async_trait]
pub trait AccessKeyRegistry: Send + Sync {
    /// Whether this node can record a key now. Asked before anything is
    /// written to the audit log.
    ///
    /// # Errors
    /// [`NOT_LEADER`]; `UNAVAILABLE` if nobody leads.
    async fn ready(&self) -> Result<(), Status>;

    /// A new id, and its secret from the tenant's root.
    ///
    /// # Errors
    /// The tenant's root cannot be had, or was destroyed.
    async fn prepare(&self, tenant: OrgId) -> Result<NewAccessKey, Status>;

    /// Record the key `id` as `tenant`'s, and answer when that was.
    ///
    /// # Errors
    /// Refused, or not confirmed.
    async fn record(&self, tenant: OrgId, id: &str) -> Result<u64, Status>;

    /// `tenant`'s keys, by id.
    ///
    /// # Errors
    /// This node cannot tell whether its list is current.
    async fn list(&self, tenant: OrgId) -> Result<Vec<AccessKey>, Status>;

    /// Revoke `tenant`'s key `id`.
    ///
    /// # Errors
    /// The tenant has no such key, or it is not confirmed.
    async fn revoke(&self, tenant: OrgId, id: &str) -> Result<(), Status>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_id_has_one_form() {
        let mut random = [0; 18];
        for (i, b) in (0..).zip(&mut random) {
            *b = i * 15;
        }
        let id = access_key_id(random);
        assert_eq!(id, "KSAP6N4L2JYHWFUDSBQ7");
        assert_eq!(session_key_id(random), "KTAP6N4L2JYHWFUDSBQ7");
        assert_eq!(pass_id(random), "KNAP6N4L2JYHWFUDSBQ7");
        let short_lived = session_key_id(random);
        assert!(!is_access_key_id(&short_lived) && is_session_key_id(&short_lived));
        assert!(!is_session_key_id(&id));
        assert!(is_access_key_id(&id));
        for other in [
            "",
            "KS",
            "KSAAAAAAAAAAAAAAAAA",
            "KSAAAAAAAAAAAAAAAAAAA",
            "KSAAAAAAAAAAAAAAAAA1",
            "KSaAAAAAAAAAAAAAAAAA",
            "AKAAAAAAAAAAAAAAAAAA",
            "KSAAAAAAAAAAAAAAAAé",
        ] {
            assert!(!is_access_key_id(other), "{other}");
        }
    }
}
