//! Who may switch the advisory service off, and how much a tenant may ask of it (I-WA7, I-WA12,
//! ADR-021 §14). This is the policy that the control plane keeps, and what it decides about a
//! change; [`kiseki_common::advisory::InForce`] is what a node goes by.

use std::collections::BTreeMap;

use kiseki_common::advisory::{HintBounds, HintBudget, InForce, OptOut, Priority, Profiles};
use kiseki_common::advisory_policy_kernel::budget_child_within_parent;
use kiseki_common::ids::OrgId;
use serde::{Deserialize, Serialize};

/// What an amount is of. New ones go at the end: the control plane's log knows them by position.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
pub enum Amount {
    /// See [`HintBudget::hints_per_sec`].
    HintsPerSec,
    /// See [`HintBudget::max_concurrent_workflows`].
    Workflows,
    /// See [`HintBudget::max_phases_per_workflow`].
    Phases,
    /// See [`HintBudget::prefetch_bytes_per_sec`].
    PrefetchBytesPerSec,
    /// See [`HintBudget::subscriptions`].
    Subscriptions,
}

impl Amount {
    /// All there are.
    pub const ALL: [Self; 5] = [
        Self::HintsPerSec,
        Self::Workflows,
        Self::Phases,
        Self::PrefetchBytesPerSec,
        Self::Subscriptions,
    ];

    /// As an admin writes it.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::HintsPerSec => "hints",
            Self::Workflows => "workflows",
            Self::Phases => "phases",
            Self::PrefetchBytesPerSec => "prefetch-bytes",
            Self::Subscriptions => "subscriptions",
        }
    }

    /// The most that can be said.
    #[must_use]
    pub const fn most(self) -> u64 {
        match self {
            Self::PrefetchBytesPerSec => u64::MAX,
            _ => u32::MAX as u64,
        }
    }
}

/// `budget` with `amount` set to `to`.
fn with(mut budget: HintBudget, amount: Amount, to: u64) -> HintBudget {
    let small = u32::try_from(to).unwrap_or(u32::MAX);
    match amount {
        Amount::HintsPerSec => budget.hints_per_sec = small,
        Amount::Workflows => budget.max_concurrent_workflows = small,
        Amount::Phases => budget.max_phases_per_workflow = small,
        Amount::PrefetchBytesPerSec => budget.prefetch_bytes_per_sec = to,
        Amount::Subscriptions => budget.subscriptions = small,
    }
    budget
}

/// Asks for nothing.
const NOTHING: HintBudget = HintBudget {
    hints_per_sec: 0,
    max_concurrent_workflows: 0,
    max_phases_per_workflow: 0,
    prefetch_bytes_per_sec: 0,
    subscriptions: 0,
};

/// What an admin changes. New ones go at the end, as with [`Amount`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum Change {
    /// Switches the service on or off.
    State(OptOut),
    /// Sets these amounts and no others. `None` is the default again.
    Amounts(Vec<(Amount, Option<u64>)>),
    /// Sets these bounds and no others.
    Bounds(Vec<Bound>),
}

/// What a hint may ask for (I-WA14). `None` is the default again. New ones go at the end, as with
/// [`Amount`].
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum Bound {
    /// The highest priority.
    Priority(Option<Priority>),
    /// The profiles that a workflow may have.
    Profiles(Option<Profiles>),
}

/// Why it was not changed.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum Refused {
    /// I-WA12.
    #[error("the advisory service is {}, and cannot be {} after that", from.name(), to.name())]
    Transition {
        /// What it is.
        from: OptOut,
        /// What was asked for.
        to: OptOut,
    },
    /// I-WA7.
    #[error("exceeds_cluster_ceiling: more than the cluster's admin gives a tenant")]
    AboveCluster,
}

/// What one admin has set.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct Level {
    /// Whether the service is on.
    pub state: OptOut,
    /// How often it was switched off.
    pub times_disabled: u64,
    /// What was set of the amounts.
    pub amounts: BTreeMap<Amount, u64>,
    /// The highest priority, if it was set.
    #[serde(default)]
    pub priority: Option<Priority>,
    /// The profiles, if they were set.
    #[serde(default)]
    pub profiles: Option<Profiles>,
}

impl Level {
    fn budget(&self) -> HintBudget {
        let all = self.amounts.iter();
        all.fold(HintBudget::default(), |budget, (of, to)| {
            with(budget, *of, *to)
        })
    }

    fn bounds(&self) -> HintBounds {
        let all = HintBounds::default();
        HintBounds {
            priority: self.priority.unwrap_or(all.priority),
            profiles: self.profiles.unwrap_or(all.profiles),
        }
    }
}

/// The cluster's and the tenants'.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct Policies {
    /// The most that any tenant is given.
    #[serde(default)]
    pub cluster: Level,
    /// What tenants take of it.
    #[serde(default)]
    pub tenants: BTreeMap<uuid::Uuid, Level>,
}

impl Policies {
    /// `who` changes its own, or a cluster's admin the cluster's.
    ///
    /// # Errors
    /// The change is not allowed, and nothing is changed.
    pub fn change(&mut self, who: Option<OrgId>, change: &Change) -> Result<(), Refused> {
        let (above, bounds) = (self.cluster.budget(), self.cluster.bounds());
        let level = match who {
            None => &mut self.cluster,
            Some(tenant) => self.tenants.entry(tenant.0).or_default(),
        };
        match change {
            Change::State(to) if *to == level.state => {}
            Change::State(to) => {
                let from = level.state;
                if !from.may_become(*to, who.is_none()) {
                    return Err(Refused::Transition { from, to: *to });
                }
                level.state = *to;
                level.times_disabled += u64::from(*to == OptOut::Disabled);
            }
            Change::Amounts(amounts) => {
                // Only what is asked for now is judged: what was set before may be above what
                // the cluster gives today, and is cut to it.
                let asked = amounts.iter().filter_map(|(of, to)| Some((*of, (*to)?)));
                let asked = asked.fold(NOTHING, |budget, (of, to)| with(budget, of, to));
                if who.is_some() && !is_within(&above, &asked) {
                    return Err(Refused::AboveCluster);
                }
                for (of, to) in amounts {
                    match to {
                        Some(to) => level.amounts.insert(*of, *to),
                        None => level.amounts.remove(of),
                    };
                }
            }
            Change::Bounds(all) => {
                let is_within = |bound: &Bound| match *bound {
                    Bound::Priority(to) => to.is_none_or(|to| to <= bounds.priority),
                    Bound::Profiles(to) => to.is_none_or(|to| to.both(bounds.profiles) == to),
                };
                if who.is_some() && !all.iter().all(is_within) {
                    return Err(Refused::AboveCluster);
                }
                for bound in all {
                    match *bound {
                        Bound::Priority(to) => level.priority = to,
                        Bound::Profiles(to) => level.profiles = to,
                    }
                }
            }
        }
        Ok(())
    }

    /// What `who` has set: a tenant, or the cluster's admin.
    #[must_use]
    pub fn level(&self, who: Option<OrgId>) -> Level {
        match who {
            None => self.cluster.clone(),
            Some(tenant) => self.tenants.get(&tenant.0).cloned().unwrap_or_default(),
        }
    }

    /// What holds for `tenant`: the stricter of both. Without TLS nobody says which tenant it is,
    /// and the cluster's alone holds.
    #[must_use]
    pub fn in_force(&self, tenant: Option<OrgId>) -> InForce {
        let (most, bounds) = (self.cluster.budget(), self.cluster.bounds());
        let Some(tenant) = tenant else {
            return InForce {
                state: self.cluster.state,
                times_disabled: [self.cluster.times_disabled, 0],
                budget: most,
                bounds,
            };
        };
        let nothing = Level::default();
        let own = self.tenants.get(&tenant.0).unwrap_or(&nothing);
        let owns = own.bounds();
        InForce {
            state: self.cluster.state.max(own.state),
            times_disabled: [self.cluster.times_disabled, own.times_disabled],
            budget: lower(&most, &own.budget()),
            bounds: HintBounds {
                priority: bounds.priority.min(owns.priority),
                profiles: bounds.profiles.both(owns.profiles),
            },
        }
    }
}

fn is_within(above: &HintBudget, asked: &HintBudget) -> bool {
    budget_child_within_parent(
        above.hints_per_sec,
        above.max_concurrent_workflows,
        above.max_phases_per_workflow,
        above.prefetch_bytes_per_sec,
        asked.hints_per_sec,
        asked.max_concurrent_workflows,
        asked.max_phases_per_workflow,
        asked.prefetch_bytes_per_sec,
    ) && asked.subscriptions <= above.subscriptions
}

fn lower(a: &HintBudget, b: &HintBudget) -> HintBudget {
    HintBudget {
        hints_per_sec: a.hints_per_sec.min(b.hints_per_sec),
        max_concurrent_workflows: a.max_concurrent_workflows.min(b.max_concurrent_workflows),
        max_phases_per_workflow: a.max_phases_per_workflow.min(b.max_phases_per_workflow),
        prefetch_bytes_per_sec: a.prefetch_bytes_per_sec.min(b.prefetch_bytes_per_sec),
        subscriptions: a.subscriptions.min(b.subscriptions),
    }
}

/// Where the policies are kept.
#[tonic::async_trait]
pub trait AdvisoryPolicies: Send + Sync {
    /// Whether this node can change them now.
    ///
    /// # Errors
    /// `FAILED_PRECONDITION`: another node leads the control plane.
    async fn ready(&self) -> Result<(), tonic::Status>;

    /// All of them as they are now.
    ///
    /// # Errors
    /// `UNAVAILABLE`: this node cannot tell now.
    async fn policies(&self) -> Result<Policies, tonic::Status>;

    /// See [`Policies::change`].
    ///
    /// # Errors
    /// `FAILED_PRECONDITION`: refused. `UNAVAILABLE` also if it is not known whether it took
    /// effect.
    async fn change(&self, who: Option<OrgId>, change: Change) -> Result<(), tonic::Status>;
}

#[cfg(test)]
mod tests {
    use super::*;
    use OptOut::{Disabled, Draining, Enabled};

    const T: Option<OrgId> = Some(OrgId(uuid::Uuid::from_u128(7)));
    const OTHER: Option<OrgId> = Some(OrgId(uuid::Uuid::from_u128(8)));

    fn state(to: OptOut) -> Change {
        Change::State(to)
    }

    fn amount(of: Amount, to: impl Into<Option<u64>>) -> Change {
        Change::Amounts(vec![(of, to.into())])
    }

    /// I-WA12. The cluster's admin alone may leave out `draining`.
    #[test]
    fn the_service_is_switched_off_step_by_step() {
        for (who, at_once) in [(T, false), (None, true)] {
            let mut all = Policies::default();
            assert_eq!(all.change(who, &state(Disabled)).is_ok(), at_once);
            let mut all = Policies::default();
            for (to, is_allowed) in [
                (Enabled, true),
                (Draining, true),
                (Draining, true),
                (Enabled, false),
                (Disabled, true),
                (Draining, false),
                (Enabled, true),
            ] {
                let before = all.level(who).state;
                let done = all.change(who, &state(to));
                assert_eq!(done.is_ok(), is_allowed, "{before:?} to {to:?}");
                assert_eq!(all.level(who).state, if is_allowed { to } else { before });
            }
        }
    }

    #[test]
    fn the_stricter_of_both_holds() {
        for (cluster, own, both) in [
            (Enabled, Enabled, Enabled),
            (Enabled, Draining, Draining),
            (Draining, Enabled, Draining),
            (Disabled, Draining, Disabled),
            (Draining, Disabled, Disabled),
        ] {
            let mut all = Policies::default();
            all.cluster.state = cluster;
            all.tenants.entry(T.unwrap().0).or_default().state = own;
            assert_eq!(all.in_force(T).state, both);
            assert_eq!(all.in_force(OTHER).state, cluster, "another tenant");
            assert_eq!(all.in_force(None).state, cluster, "without TLS");
        }
    }

    /// Off and on again is not as if nothing had happened.
    #[test]
    fn it_is_counted_how_often_it_was_off() {
        let mut all = Policies::default();
        let mut seen = vec![all.in_force(T).times_disabled];
        for (who, to) in [
            (T, Draining),
            (T, Disabled),
            (T, Disabled),
            (T, Enabled),
            (None, Disabled),
            (None, Enabled),
        ] {
            all.change(who, &state(to)).unwrap();
            seen.push(all.in_force(T).times_disabled);
        }
        assert_eq!(
            seen,
            [[0, 0], [0, 0], [0, 1], [0, 1], [0, 1], [1, 1], [1, 1]]
        );
        assert_eq!(all.in_force(OTHER).times_disabled, [1, 0]);
    }

    /// I-WA7.
    #[test]
    fn a_tenant_takes_no_more_than_the_cluster_gives() {
        for of in Amount::ALL {
            let mut all = Policies::default();
            let default = HintBudget::default();
            // 256 GiB is more than 5000.
            let (high, low) = if of == Amount::PrefetchBytesPerSec {
                ((256 << 30) + 1, 5000)
            } else {
                (5000, 3)
            };
            assert_eq!(
                all.change(T, &amount(of, high)),
                Err(Refused::AboveCluster),
                "{of:?}"
            );
            assert_eq!(all.in_force(T).budget, default);
            all.change(None, &amount(of, high)).unwrap();
            assert_eq!(all.in_force(T).budget, default, "{of:?}: not asked for");
            all.change(T, &amount(of, high)).unwrap();
            let given = all.in_force(T).budget;
            assert_eq!(given, with(default, of, high));
            assert_eq!(all.in_force(OTHER).budget, default);
            assert_eq!(all.in_force(None).budget, given, "without TLS");
            // The cluster gives less: what the tenant had set is cut, and comes back.
            all.change(None, &amount(of, low)).unwrap();
            assert_eq!(all.in_force(T).budget, with(default, of, low));
            assert_eq!(all.in_force(OTHER).budget, with(default, of, low));
            all.change(None, &amount(of, high)).unwrap();
            assert_eq!(all.in_force(T).budget, given);
            all.change(T, &amount(of, None)).unwrap();
            assert_eq!(all.in_force(T).budget, default);
        }
    }

    /// What was set before may be above what the cluster gives now, and does not stand in the way
    /// of another change. Of a change that is refused nothing is done.
    #[test]
    fn only_what_is_asked_for_is_judged() {
        let mut all = Policies::default();
        all.change(T, &amount(Amount::HintsPerSec, 90)).unwrap();
        all.change(None, &amount(Amount::HintsPerSec, 50)).unwrap();
        all.change(T, &amount(Amount::Phases, 8)).unwrap();
        let budget = all.in_force(T).budget;
        let both = (budget.hints_per_sec, budget.max_phases_per_workflow);
        assert_eq!(both, (50, 8));
        let one_too_high = Change::Amounts(vec![
            (Amount::Phases, Some(9)),
            (Amount::HintsPerSec, Some(51)),
        ]);
        assert_eq!(all.change(T, &one_too_high), Err(Refused::AboveCluster));
        assert_eq!(all.in_force(T).budget, budget);
    }

    /// I-WA14: the lower priority, and the profiles that both allow.
    #[test]
    fn a_tenant_allows_no_more_than_the_cluster_does() {
        use kiseki_common::advisory::WorkloadProfile::{AiTraining, BatchEtl, Interactive};
        let some = |all: &[_]| Some(all.iter().copied().collect::<Profiles>());
        let to = |priority, profiles| {
            Change::Bounds(vec![Bound::Priority(priority), Bound::Profiles(profiles)])
        };
        let mut all = Policies::default();
        assert_eq!(all.in_force(T).bounds, HintBounds::default());
        let given = to(Some(Priority::Batch), some(&[AiTraining, BatchEtl]));
        all.change(None, &given).unwrap();
        let holds = all.in_force(None).bounds;
        assert_eq!(all.in_force(T).bounds, holds, "nothing set");
        for above in [
            to(Some(Priority::Interactive), None),
            to(None, some(&[AiTraining, Interactive])),
            to(Some(Priority::Bulk), some(&[Interactive])),
        ] {
            assert_eq!(all.change(T, &above), Err(Refused::AboveCluster));
            assert_eq!(all.level(T), Level::default(), "nothing of it is done");
        }
        all.change(T, &to(Some(Priority::Bulk), some(&[BatchEtl])))
            .unwrap();
        let own = all.in_force(T).bounds;
        assert_eq!(own.priority, Priority::Bulk);
        assert!(own.profiles.each().eq([BatchEtl]));
        assert_eq!(all.in_force(OTHER).bounds, holds);
        // The cluster allows others now: what is in both is nothing, and it comes back.
        let others = Change::Bounds(vec![Bound::Profiles(some(&[Interactive]))]);
        all.change(None, &others).unwrap();
        assert_eq!(all.in_force(T).bounds.profiles.each().count(), 0);
        all.change(None, &to(None, None)).unwrap();
        assert_eq!(all.in_force(T).bounds, own);
        all.change(T, &to(None, None)).unwrap();
        assert_eq!(all.in_force(T).bounds, HintBounds::default());
    }

    /// A snapshot of the version before has none of this, and one of the next may have more in it.
    #[test]
    fn it_is_kept_as_json() {
        assert_eq!(
            serde_json::from_str::<Policies>("{}").unwrap(),
            Policies::default()
        );
        let mut all = Policies::default();
        all.change(None, &state(Disabled)).unwrap();
        all.change(T, &amount(Amount::Workflows, 2)).unwrap();
        // As it was before there were bounds.
        let before = serde_json::to_string(&all).unwrap();
        let before = before.replace(r#","priority":null,"profiles":null"#, "");
        assert!(!before.contains("priority"), "{before}");
        assert_eq!(serde_json::from_str::<Policies>(&before).unwrap(), all);
        let few = [
            Bound::Priority(Some(Priority::Bulk)),
            Bound::Profiles(Some(Profiles::ALL)),
        ];
        all.change(T, &Change::Bounds(few.to_vec())).unwrap();
        let text = serde_json::to_string(&all).unwrap();
        assert_eq!(serde_json::from_str::<Policies>(&text).unwrap(), all);
    }
}
