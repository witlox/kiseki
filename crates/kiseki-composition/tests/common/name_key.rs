//! Name keys for this crate's tests, unit and integration: the real
//! derivation (dev-dependency) from one fixed root. The parent module
//! brings the types in.

use super::{
    Arc, CompositionId, DeltaCodecError, NameKey, NameKeySource, NameToken, NamespaceId, OrgId,
    SealedAttribute, SealedName,
};

pub struct TestKey(kiseki_crypto::NameKeys);

/// The key every test uses.
pub fn key() -> TestKey {
    key_from([0x42; 32])
}

/// The key of a tenant whose root is `root`.
pub fn key_from(root: [u8; 32]) -> TestKey {
    TestKey(kiseki_crypto::NameKeys::derive(&root).unwrap())
}

/// `name` as the store keeps it.
pub fn sealed(ns: NamespaceId, name: &str) -> SealedName {
    key().seal(ns, name).unwrap()
}

/// What `name` is found by.
pub fn token(ns: NamespaceId, name: &str) -> NameToken {
    key().token(ns, name)
}

impl NameKey for TestKey {
    fn token(&self, ns: NamespaceId, name: &str) -> NameToken {
        NameToken(self.0.token(ns.0.as_bytes(), name))
    }
    fn seal(&self, ns: NamespaceId, name: &str) -> Result<SealedName, DeltaCodecError> {
        let token = self.token(ns, name);
        let sealed = self.0.seal_name(&token.0, name).unwrap();
        Ok(SealedName { token, sealed })
    }
    fn open(&self, sealed: &SealedName) -> Result<String, DeltaCodecError> {
        self.0
            .open_name(&sealed.token.0, &sealed.sealed)
            .map_err(|_| DeltaCodecError::Undecryptable)
    }
    fn seal_attribute(
        &self,
        id: CompositionId,
        value: &str,
    ) -> Result<SealedAttribute, DeltaCodecError> {
        Ok(SealedAttribute(
            self.0.seal_attribute(id.0.as_bytes(), value).unwrap(),
        ))
    }
    fn open_attribute(
        &self,
        id: CompositionId,
        sealed: &SealedAttribute,
    ) -> Result<String, DeltaCodecError> {
        self.0
            .open_attribute(id.0.as_bytes(), &sealed.0)
            .map_err(|_| DeltaCodecError::Undecryptable)
    }
    fn seal_rights(&self, set_by: uuid::Uuid, list: &[u8]) -> Result<Vec<u8>, DeltaCodecError> {
        Ok(self.0.seal_rights(set_by.as_bytes(), list).unwrap())
    }
    fn open_rights(&self, set_by: uuid::Uuid, sealed: &[u8]) -> Result<Vec<u8>, DeltaCodecError> {
        self.0
            .open_rights(set_by.as_bytes(), sealed)
            .map_err(|_| DeltaCodecError::Undecryptable)
    }
    fn check(&self) -> [u8; 32] {
        self.0.check()
    }
}

/// Answers every tenant with [`key`], or with a refusal.
pub struct TestSource(pub Option<DeltaCodecError>);

#[async_trait::async_trait]
impl NameKeySource for TestSource {
    async fn name_key(&self, _tenant: OrgId) -> Result<Arc<dyn NameKey>, DeltaCodecError> {
        match self.0 {
            Some(e) => Err(e),
            None => Ok(Arc::new(key())),
        }
    }
}

/// A source that always has the key.
pub fn source() -> Arc<dyn NameKeySource> {
    Arc::new(TestSource(None))
}
