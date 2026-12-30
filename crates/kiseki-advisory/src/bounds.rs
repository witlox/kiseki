//! What a hint may not ask for (I-WA14, ADR-021 §14 D5): a priority above the highest that the
//! tenant's policy allows, and that content which a retention hold covers goes early.

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use kiseki_common::advisory::{HintBounds, Priority};
use kiseki_common::advisory_policy_kernel::uniform_scope_error_code;
use kiseki_common::ids::{CompositionId, NamespaceId, OrgId};
use kiseki_proto::v1 as pb;
use pb::hint::Body;
use tokio::time::Instant;

use crate::error::AdvisoryError;

/// How long a composition is waited for that is not here yet, as a read waits for the log.
const PATIENCE: Duration = Duration::from_secs(1);

/// By then it is answered that there is none. The last look takes less.
const ANSWERED: Duration = Duration::from_millis(1050);

/// How long all of that may take, and the disk with it.
pub(crate) const LOOK_MAX: Duration = Duration::from_secs(5);

/// How many threads may read from a disk for one tenant. One that hangs is not given back.
pub(crate) const LOOKUPS: usize = 4;

/// Knows the compositions that hints name.
#[tonic::async_trait]
pub trait Compositions: Send + Sync {
    /// Whose this one is, and where. `Ok(None)`: there is none here. It may read from a disk, and
    /// leaves no trace that a later look could find.
    ///
    /// # Errors
    /// This node cannot tell now.
    fn place_of(&self, of: CompositionId) -> Result<Option<(OrgId, NamespaceId)>, Unknown>;

    /// Whether one that is not here may be missing for longer than a moment. It may read from a disk.
    fn may_miss(&self) -> bool;

    /// Returns after a moment.
    async fn a_moment(&self);

    /// Whether a retention hold is on this namespace or on its tenant.
    async fn is_held(&self, tenant: OrgId, namespace: NamespaceId) -> bool;
}

/// This node cannot tell now.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Unknown;

/// Set once by the runtime, when the gateway is there.
pub type CompositionsSlot = Arc<OnceLock<Arc<dyn Compositions>>>;

/// What a hint asks for that a policy or a hold may forbid.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Asks {
    /// Nothing of that.
    Nothing,
    /// This priority.
    Priority(Priority),
    /// That this composition goes early.
    Temp(CompositionId),
}

impl Asks {
    /// `None`: the hint does not say what it is about, or it is nothing that this version knows.
    pub(crate) fn of(hint: &pb::Hint) -> Option<Self> {
        match &hint.body {
            Some(Body::Priority(asked)) => match asked.priority() {
                pb::Priority::Unspecified => None,
                pb::Priority::Interactive => Some(Self::Priority(Priority::Interactive)),
                pb::Priority::Batch => Some(Self::Priority(Priority::Batch)),
                pb::Priority::Bulk => Some(Self::Priority(Priority::Bulk)),
            },
            Some(Body::RetentionIntent(asked)) => match asked.intent() {
                pb::RetentionIntent::Unspecified => None,
                pb::RetentionIntent::Temp => {
                    let named = uuid::Uuid::parse_str(&asked.composition.as_ref()?.value);
                    named.ok().map(|of| Self::Temp(CompositionId(of)))
                }
                pb::RetentionIntent::Working | pb::RetentionIntent::Final => Some(Self::Nothing),
            },
            Some(_) => Some(Self::Nothing),
            None => None,
        }
    }
}

/// Whether `who` may say that `of` can go early. One that is another tenant's is waited for and
/// answered as if there were none (I-WA6).
pub(crate) async fn may_be_temp(
    all: Arc<dyn Compositions>,
    lookups: Arc<tokio::sync::Semaphore>,
    who: Option<OrgId>,
    of: CompositionId,
) -> Result<Result<(), AdvisoryError>, Unknown> {
    let began = Instant::now();
    let (tenant, namespace) = loop {
        let is_last = began.elapsed() >= PATIENCE;
        // It goes with the thread, not with who waits for that.
        let place = Arc::clone(&lookups).acquire_owned().await;
        let look = Arc::clone(&all);
        let looked = tokio::task::spawn_blocking(move || {
            let _place = place;
            look.place_of(of).map(|found| (found, look.may_miss()))
        });
        let (found, may_miss) = looked.await.map_err(|_| Unknown)??;
        // Without TLS nobody says who asks.
        let owns = found.is_some_and(|(owner, _)| who.is_none_or(|who| who == owner));
        match (uniform_scope_error_code(found.is_some(), owns), found) {
            (0, Some(place)) => break place,
            _ if may_miss => return Err(Unknown),
            _ if is_last => {
                tokio::time::sleep_until(began + ANSWERED).await;
                return Ok(Err(AdvisoryError::ScopeNotFound));
            }
            _ => all.a_moment().await,
        }
    };
    let may = HintBounds::allows_temp(all.is_held(tenant, namespace).await);
    Ok(may
        .then_some(())
        .ok_or(AdvisoryError::RetentionPolicyConflict))
}
