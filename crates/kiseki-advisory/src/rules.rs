//! What holds for a tenant now, as the service and the data path ask it (ADR-021 §14 D2, D3).

use std::sync::{Arc, OnceLock};

use kiseki_common::advisory::{HintBudget, InForce};
use kiseki_common::ids::OrgId;

/// Knows it.
pub trait Rules: Send + Sync {
    /// What holds for `tenant` (`None` without TLS). `None` if this node cannot tell now, because
    /// what it knows is too old. Asked for each hint and by the data path, so it waits for nobody.
    fn of(&self, tenant: Option<OrgId>) -> Option<InForce>;
}

/// The same for everybody and for ever: a server without a control plane, and tests.
struct Fixed(InForce);

impl Rules for Fixed {
    fn of(&self, _: Option<OrgId>) -> Option<InForce> {
        Some(self.0)
    }
}

/// Where the rules are, once there are some.
#[derive(Clone, Default)]
pub struct RulesSlot(Arc<OnceLock<Arc<dyn Rules>>>);

impl RulesSlot {
    /// With this budget for everybody.
    #[must_use]
    pub fn fixed(budget: HintBudget) -> Self {
        let slot = Self::default();
        slot.fix(budget);
        slot
    }

    /// As [`Self::fixed`], for a slot that others have already.
    pub fn fix(&self, budget: HintBudget) {
        let holds = InForce {
            budget,
            ..InForce::default()
        };
        self.set(Arc::new(Fixed(holds)));
    }

    /// Only the first ones count.
    pub fn set(&self, rules: Arc<dyn Rules>) {
        let _ = self.0.set(rules);
    }

    /// See [`Rules::of`]. Until there are rules, nobody can tell.
    #[must_use]
    pub fn of(&self, tenant: Option<OrgId>) -> Option<InForce> {
        self.0.get()?.of(tenant)
    }
}
