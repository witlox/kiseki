//! A control plane that knows of one thing: how much a tenant may have (`I-T2`).

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use kiseki_common::ids::{NamespaceId, OrgId};
use kiseki_gateway::mem_gateway::{
    CapacityTerms, ControlReadIndex, NamespaceCapacity, StalenessTerms,
};

/// The bytes that the tenant, whose only namespace this is, may have. 0: no limit.
pub struct Limit(NamespaceId, AtomicU64);

impl Limit {
    pub fn on(namespace: NamespaceId) -> Self {
        Self(namespace, AtomicU64::new(0))
    }

    pub fn set(&self, limit: u64) {
        self.1.store(limit, Ordering::SeqCst);
    }
}

#[async_trait::async_trait]
impl ControlReadIndex for Limit {
    async fn read_index(&self) -> Result<u64, String> {
        Ok(0)
    }
    fn applied_index(&self) -> u64 {
        0
    }
    async fn staleness_terms(&self, _: NamespaceId, _: OrgId) -> StalenessTerms {
        StalenessTerms::default()
    }
    async fn capacity_of(&self, _: OrgId) -> Result<Option<Arc<CapacityTerms>>, String> {
        let limit = self.1.load(Ordering::SeqCst);
        let namespaces = vec![NamespaceCapacity {
            namespace: self.0,
            limit: 0,
            held: false,
        }];
        let terms = CapacityTerms { limit, namespaces };
        Ok((limit > 0).then(|| Arc::new(terms)))
    }
}
