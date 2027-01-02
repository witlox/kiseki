#![allow(clippy::unwrap_used, clippy::expect_used)]
//! Control-plane state (ADR-027).

use kiseki_control::federation::FederationRegistry;
use kiseki_control::iam::AccessRequest;
use kiseki_control::namespace::NamespaceStore;
use kiseki_control::storage_admin::StorageAdminService;
use kiseki_control::tenant::TenantStore;

pub struct ControlState {
    pub tenant_store: TenantStore,
    pub namespace_store: NamespaceStore,
    pub last_error: Option<String>,
    pub last_access_req: Option<AccessRequest>,
    pub plane_up: bool,
    pub org_capacity_used: u64,
    pub org_capacity_total: u64,
    pub federation_reg: FederationRegistry,
    pub active_workflows: u32,
    pub admin: StorageAdminService,
}

impl ControlState {
    pub fn new() -> Self {
        Self {
            tenant_store: TenantStore::new(),
            namespace_store: NamespaceStore::new(),
            last_error: None,
            last_access_req: None,
            plane_up: true,
            org_capacity_used: 0,
            org_capacity_total: 0,
            federation_reg: FederationRegistry::new(),
            active_workflows: 0,
            admin: StorageAdminService::new(),
        }
    }
}
