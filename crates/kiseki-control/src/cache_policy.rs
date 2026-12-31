//! What a client's cache on disk may do (`I-CC9`, `I-CC10`; ADR-031 §12 K5). A cluster admin sets a
//! policy for the cluster and a tenant's admin one for the tenant, and both hold.

use std::collections::BTreeMap;

use kiseki_common::ids::OrgId;
use serde::{Deserialize, Serialize};

/// The longest that a file which stays open may show what it was before a change, in milliseconds.
/// The floor of an object read (`I-CS2`) comes on top.
pub const TTL_MOST_MS: u64 = 5_000;

/// Which modes a cache may have.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct Modes {
    /// What was fetched before a job stays until it is released.
    pub pinned: bool,
    /// What is read is kept, until there is no room.
    pub organic: bool,
    /// Nothing is kept.
    pub bypass: bool,
}

impl Modes {
    /// What is left of it for a tenant that has set `own`. It may always keep less.
    const fn narrowed(self, own: Self) -> Self {
        Self {
            pinned: self.pinned && own.pinned,
            organic: self.organic && own.organic,
            bypass: own.bypass,
        }
    }

    /// Whether anything may be kept.
    #[must_use]
    pub const fn keeps(self) -> bool {
        self.pinned || self.organic
    }
}

/// What an admin sets. `None`: nothing is set any more. New ones go at the end: the control plane's
/// log knows them by position.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum Setting {
    /// Whether anything is kept at all.
    Enabled(Option<bool>),
    /// The modes.
    Modes(Option<Modes>),
    /// The most that one mount keeps, in bytes.
    MaxBytes(Option<u64>),
    /// See [`TTL_MOST_MS`].
    TtlMs(Option<u64>),
    /// Whether a dataset may be fetched before a job.
    Staging(Option<bool>),
}

/// What one admin has set. Where the cluster's has set nothing the default holds, and what a tenant's
/// has not set does not narrow.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Level {
    /// See [`Setting::Enabled`].
    pub enabled: Option<bool>,
    /// See [`Setting::Modes`].
    pub modes: Option<Modes>,
    /// See [`Setting::MaxBytes`].
    pub max_bytes: Option<u64>,
    /// See [`Setting::TtlMs`].
    pub ttl_ms: Option<u64>,
    /// See [`Setting::Staging`].
    pub staging: Option<bool>,
}

impl Level {
    fn set(&mut self, to: Setting) {
        match to {
            Setting::Enabled(to) => self.enabled = to,
            Setting::Modes(to) => self.modes = to,
            Setting::MaxBytes(to) => self.max_bytes = to,
            Setting::TtlMs(to) => self.ttl_ms = to,
            Setting::Staging(to) => self.staging = to,
        }
    }
}

/// What holds for a mount. The default is where the cluster's admin has set nothing (`I-CC9`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct InForce {
    /// See [`Setting::Enabled`].
    pub enabled: bool,
    /// See [`Setting::Modes`].
    pub modes: Modes,
    /// See [`Setting::MaxBytes`].
    pub max_bytes: u64,
    /// See [`Setting::TtlMs`].
    pub ttl_ms: u64,
    /// See [`Setting::Staging`].
    pub staging: bool,
}

impl Default for InForce {
    fn default() -> Self {
        Self {
            enabled: true,
            modes: Modes {
                organic: true,
                ..Modes::default()
            },
            max_bytes: 10 << 30,
            ttl_ms: TTL_MOST_MS,
            staging: false,
        }
    }
}

impl InForce {
    /// What is left of it for a tenant that has set `own`. It is never more.
    fn narrowed(self, own: Level) -> Self {
        Self {
            enabled: self.enabled && own.enabled.unwrap_or(true),
            modes: own.modes.map_or(self.modes, |own| self.modes.narrowed(own)),
            max_bytes: own
                .max_bytes
                .map_or(self.max_bytes, |own| own.min(self.max_bytes)),
            ttl_ms: own.ttl_ms.map_or(self.ttl_ms, |own| own.min(self.ttl_ms)),
            staging: self.staging && own.staging.unwrap_or(true),
        }
    }

    /// Whether a mount may keep anything.
    #[must_use]
    pub const fn keeps(&self) -> bool {
        self.enabled && self.modes.keeps()
    }
}

/// A tenant's admin asks for more than the cluster's admin gives.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
#[error("exceeds_cluster_ceiling: more than the cluster's admin allows a cache")]
pub struct AboveCluster;

/// The cluster's and the tenants'.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Policies {
    /// It holds for every tenant.
    pub cluster: Level,
    /// The tenants' own.
    pub tenants: BTreeMap<uuid::Uuid, Level>,
}

impl Policies {
    /// Whether nobody has set anything.
    #[must_use]
    pub fn is_unset(&self) -> bool {
        self.cluster == Level::default() && self.tenants.is_empty()
    }

    /// The admin of the tenant `who` changes its policy, or a cluster admin the cluster's.
    ///
    /// # Errors
    /// Nothing is changed.
    pub fn change(&mut self, who: Option<OrgId>, change: &[Setting]) -> Result<(), AboveCluster> {
        let mut level = self.level(who);
        let mut asked = Level::default();
        for setting in change {
            level.set(*setting);
            asked.set(*setting);
        }
        match who {
            None => self.cluster = level,
            Some(tenant) => {
                // Only what is asked for now is judged. What was set before may be above what the
                // cluster gives today, and is cut to it.
                let gets = self.given().narrowed(asked);
                let is_cut = asked.enabled.is_some_and(|asked| asked != gets.enabled)
                    || asked.modes.is_some_and(|asked| asked != gets.modes)
                    || asked.max_bytes.is_some_and(|asked| asked != gets.max_bytes)
                    || asked.ttl_ms.is_some_and(|asked| asked != gets.ttl_ms)
                    || asked.staging.is_some_and(|asked| asked != gets.staging);
                if is_cut {
                    return Err(AboveCluster);
                }
                if level == Level::default() {
                    self.tenants.remove(&tenant.0);
                } else {
                    self.tenants.insert(tenant.0, level);
                }
            }
        }
        Ok(())
    }

    /// What `who` has set: a tenant's admin, or the cluster's.
    #[must_use]
    pub fn level(&self, who: Option<OrgId>) -> Level {
        match who {
            None => self.cluster,
            Some(tenant) => self.tenants.get(&tenant.0).copied().unwrap_or_default(),
        }
    }

    /// What holds for `who`: what the cluster gives, and of that what the tenant allows.
    #[must_use]
    pub fn in_force(&self, who: Option<OrgId>) -> InForce {
        let own = who.map(|_| self.level(who)).unwrap_or_default();
        self.given().narrowed(own)
    }

    /// What the cluster's admin gives a tenant: the default where it has set nothing.
    fn given(&self) -> InForce {
        let (set, all) = (self.cluster, InForce::default());
        InForce {
            enabled: set.enabled.unwrap_or(all.enabled),
            modes: set.modes.unwrap_or(all.modes),
            max_bytes: set.max_bytes.unwrap_or(all.max_bytes),
            // Whatever is set: a node may be of a version that allowed more.
            ttl_ms: set.ttl_ms.unwrap_or(all.ttl_ms).min(TTL_MOST_MS),
            staging: set.staging.unwrap_or(all.staging),
        }
    }
}

/// The policies that the control plane keeps.
#[tonic::async_trait]
pub trait CachePolicies: Send + Sync {
    /// Whether this node can answer: it leads the control plane.
    ///
    /// # Errors
    /// `FAILED_PRECONDITION` where it does not.
    async fn ready(&self) -> Result<(), tonic::Status>;

    /// All, as they are now.
    ///
    /// # Errors
    /// `UNAVAILABLE` if that cannot be told.
    async fn policies(&self) -> Result<Policies, tonic::Status>;

    /// Change one, see [`Policies::change`].
    ///
    /// # Errors
    /// `FAILED_PRECONDITION` if it is refused, `UNAVAILABLE` if it may not have happened.
    async fn change(
        &self,
        tenant: Option<OrgId>,
        change: Vec<Setting>,
    ) -> Result<(), tonic::Status>;
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: Option<OrgId> = Some(OrgId(uuid::Uuid::from_u128(1)));
    const B: Option<OrgId> = Some(OrgId(uuid::Uuid::from_u128(2)));

    const fn modes(pinned: bool, organic: bool, bypass: bool) -> Modes {
        Modes {
            pinned,
            organic,
            bypass,
        }
    }

    /// `I-CC9`: organic, 10 GB, 5 s, and no staging.
    #[test]
    fn where_nothing_is_set_the_defaults_hold() {
        let all = Policies::default();
        for who in [None, A] {
            let holds = all.in_force(who);
            assert_eq!(holds, InForce::default());
            assert_eq!((holds.enabled, holds.staging), (true, false));
            assert_eq!(holds.modes, modes(false, true, false));
            assert_eq!((holds.max_bytes, holds.ttl_ms), (10 << 30, 5000));
        }
        assert!(all.is_unset());
    }

    /// K5: each field is what both allow.
    #[test]
    fn a_tenant_can_only_narrow_what_the_cluster_gives() {
        let mut all = Policies::default();
        let cluster = [
            Setting::Modes(Some(modes(true, true, false))),
            Setting::MaxBytes(Some(100)),
            Setting::TtlMs(Some(3000)),
            Setting::Staging(Some(true)),
        ];
        all.change(None, &cluster).unwrap();
        assert!(!all.is_unset());
        assert_eq!(all.in_force(A).max_bytes, 100);
        assert!(all.in_force(A).staging);

        let more = [Setting::MaxBytes(Some(101)), Setting::TtlMs(Some(3001))];
        let before = all.clone();
        for more in more {
            let both = [Setting::Enabled(Some(false)), more];
            assert_eq!(all.change(A, &both), Err(AboveCluster), "{more:?}");
            assert_eq!(all, before, "nothing of it is changed");
        }
        let less = [
            Setting::Modes(Some(modes(false, true, false))),
            Setting::MaxBytes(Some(99)),
            Setting::TtlMs(Some(0)),
            Setting::Staging(Some(false)),
        ];
        all.change(A, &less).unwrap();
        let holds = all.in_force(A);
        assert_eq!(holds.modes, modes(false, true, false));
        assert_eq!((holds.max_bytes, holds.ttl_ms), (99, 0));
        assert!(!holds.staging && holds.enabled);
        assert_eq!(
            all.in_force(B).max_bytes,
            100,
            "another tenant's is its own"
        );

        // Now the cluster gives less than the tenant had.
        let cut = [
            Setting::MaxBytes(Some(50)),
            Setting::Modes(Some(modes(true, false, false))),
        ];
        all.change(None, &cut).unwrap();
        assert_eq!(all.in_force(A).max_bytes, 50);
        assert_eq!(all.in_force(A).modes, Modes::default());
        assert!(!all.in_force(A).keeps(), "no mode is left");
        assert!(all.in_force(B).keeps());
    }

    /// Where the cluster's admin has set nothing, the default is the most that a tenant gets. So to
    /// take a setting back there never gives more than the default.
    #[test]
    fn a_tenant_does_not_get_above_the_defaults() {
        let mut all = Policies::default();
        let more = [
            Setting::Modes(Some(modes(true, true, false))),
            Setting::MaxBytes(Some((10 << 30) + 1)),
            Setting::Staging(Some(true)),
        ];
        for more in more {
            assert_eq!(all.change(A, &[more]), Err(AboveCluster), "{more:?}");
        }
        assert!(all.is_unset());
        all.change(None, &more).unwrap();
        all.change(A, &more).unwrap();
        assert!(all.in_force(A).staging && all.in_force(A).modes.pinned);
        let back = [
            Setting::Modes(None),
            Setting::MaxBytes(None),
            Setting::Staging(None),
        ];
        all.change(None, &back).unwrap();
        assert_eq!(all.in_force(A), InForce::default());
    }

    /// Who keeps less than it may is not above anything.
    #[test]
    fn a_tenant_may_always_keep_nothing() {
        let mut all = Policies::default();
        let nothing = Setting::Modes(Some(modes(false, false, true)));
        all.change(A, &[nothing]).unwrap();
        assert_eq!(all.in_force(A).modes, modes(false, false, true));
        assert!(!all.in_force(A).keeps() && all.in_force(B).keeps());
        all.change(None, &[nothing]).unwrap();
        for organic in [modes(false, true, false), modes(false, true, true)] {
            let organic = Setting::Modes(Some(organic));
            assert_eq!(all.change(B, &[organic]), Err(AboveCluster));
        }
        assert!(!all.in_force(B).keeps());
    }

    /// Off is off, whoever says it.
    #[test]
    fn either_can_switch_it_off() {
        for who in [None, A] {
            let mut all = Policies::default();
            all.change(who, &[Setting::Enabled(Some(false))]).unwrap();
            assert!(!all.in_force(A).keeps(), "{who:?}");
            assert_eq!(all.in_force(B).keeps(), who.is_some());
        }
        let mut all = Policies::default();
        let off = [Setting::Enabled(Some(false)), Setting::Staging(Some(false))];
        all.change(None, &off).unwrap();
        for on in [Setting::Enabled(Some(true)), Setting::Staging(Some(true))] {
            assert_eq!(all.change(A, &[on]), Err(AboveCluster));
        }
    }

    #[test]
    fn what_is_not_set_any_more_is_the_default_again() {
        let mut all = Policies::default();
        for who in [None, A] {
            all.change(who, &[Setting::MaxBytes(Some(7))]).unwrap();
        }
        all.change(None, &[Setting::MaxBytes(None)]).unwrap();
        assert_eq!(all.in_force(A).max_bytes, 7);
        all.change(A, &[Setting::MaxBytes(None)]).unwrap();
        assert_eq!(all.in_force(A), InForce::default());
        assert!(all.is_unset(), "and nothing is left of it");
    }

    /// K3: a file that stays open never shows an old state for longer, whatever a node was told.
    #[test]
    fn no_setting_makes_it_older_than_five_seconds() {
        let mut all = Policies::default();
        all.change(None, &[Setting::TtlMs(Some(60_000))]).unwrap();
        assert_eq!(all.in_force(None).ttl_ms, TTL_MOST_MS);
        assert_eq!(all.in_force(A).ttl_ms, TTL_MOST_MS);
    }
}
