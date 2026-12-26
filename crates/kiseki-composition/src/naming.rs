//! Object names at rest (`I-L7`, D26e).
//!
//! The composition store never holds a name or a key. It finds a row by a
//! [`NameToken`] and carries the name as a [`SealedName`]. Whoever calls
//! the store brings the tenant's [`NameKey`] for that one operation, so a
//! path that forgets the key does not compile.
//!
//! Like [`crate::sealing`], this module is crypto-free: the keys are behind
//! traits that `kiseki-gateway` implements over the tenant key cache.

use std::sync::Arc;

use kiseki_common::ids::{CompositionId, NamespaceId, OrgId};
use serde::{Deserialize, Serialize};

use crate::sealing::DeltaCodecError;

/// The keyed hash a name is looked up by, within its namespace.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct NameToken(pub [u8; 32]);

/// A name as the store keeps it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SealedName {
    /// What the row is found by.
    pub token: NameToken,
    /// The name, sealed under the tenant's key and bound to `token`.
    pub sealed: Vec<u8>,
}

/// An attribute of one composition (its Content-Type) as the store keeps
/// it: sealed under the tenant's key and bound to that composition.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SealedAttribute(pub Vec<u8>);

/// One tenant's keys for names and attributes, held for one operation.
/// Never store one: it is tenant key material under the `I-K15` bound.
pub trait NameKey: Send + Sync {
    /// The token of `name` in `ns`.
    fn token(&self, ns: NamespaceId, name: &str) -> NameToken;
    /// `name` in `ns`, sealed with its token.
    ///
    /// # Errors
    /// Sealing failed.
    fn seal(&self, ns: NamespaceId, name: &str) -> Result<SealedName, DeltaCodecError>;
    /// The name inside `sealed`.
    ///
    /// # Errors
    /// `Undecryptable` if it was not sealed under this key.
    fn open(&self, sealed: &SealedName) -> Result<String, DeltaCodecError>;
    /// An attribute of `id`, sealed.
    ///
    /// # Errors
    /// Sealing failed.
    fn seal_attribute(
        &self,
        id: CompositionId,
        value: &str,
    ) -> Result<SealedAttribute, DeltaCodecError>;
    /// An attribute sealed for `id`.
    ///
    /// # Errors
    /// `Undecryptable` if it was not sealed under this key for `id`.
    fn open_attribute(
        &self,
        id: CompositionId,
        sealed: &SealedAttribute,
    ) -> Result<String, DeltaCodecError>;
    /// A rights list, sealed for the entry of the log that set it.
    ///
    /// # Errors
    /// Sealing failed.
    fn seal_rights(&self, set_by: uuid::Uuid, list: &[u8]) -> Result<Vec<u8>, DeltaCodecError>;
    /// A rights list sealed for `set_by`.
    ///
    /// # Errors
    /// `Undecryptable` if it was not sealed under this key for that.
    fn open_rights(&self, set_by: uuid::Uuid, sealed: &[u8]) -> Result<Vec<u8>, DeltaCodecError>;
    /// Tells one tenant root from another; not secret. The store refuses a
    /// key whose check differs from the one its rows were written under.
    fn check(&self) -> [u8; 32];
}

/// Where a [`NameKey`] comes from.
#[async_trait::async_trait]
pub trait NameKeySource: Send + Sync {
    /// `tenant`'s key, for one operation.
    ///
    /// # Errors
    /// `KeyUnavailable` may clear; `TenantShredded` will not.
    async fn name_key(&self, tenant: OrgId) -> Result<Arc<dyn NameKey>, DeltaCodecError>;
}

#[cfg(test)]
#[path = "../tests/common/name_key.rs"]
pub(crate) mod testing;
