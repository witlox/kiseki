//! Who asks, where a test does not care.

use kiseki_common::{ids::OrgId, rights::Requester};

/// Somebody of `tenant` who shows no identity. Lives as long as the test, so that
/// a future or a closure can hold it.
pub fn unidentified(tenant: OrgId) -> &'static Requester {
    Box::leak(Box::new(Requester::unidentified(tenant)))
}
