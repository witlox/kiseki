//! Leases on files (`I-NG10`, `I-NG12`, ADR-042 §9.1): the shard that has the file keeps them,
//! and its log judges the changes that are made under one.

use std::time::{Duration, Instant};

use kiseki_common::ids::{CompositionId, NamespaceId, ShardId};
use kiseki_common::rights::Requester;
use kiseki_log::error::LogError;
use kiseki_log::leases::{
    AskedLease, Holder, LeaseAnswer, LeaseChange, LeaseProof, LeasedFile, TakenBefore,
};
use kiseki_log::raft_shard_store::{LeaseCall, LeaseSaid};

use super::{composition_error, composition_missing, InMemoryGateway, Route};
use crate::error::GatewayError;
use crate::logged_change::SharedLog;
use crate::ops::LeaseWish;

/// How long a request goes on asking. A file that a split or a merge moves is found within that.
const ASK_WITHIN: Duration = Duration::from_secs(10);
const PAUSE: Duration = Duration::from_millis(100);

/// Begins what stands for a holder. No name of a file has this byte.
const HOLDER: &str = "\0lease holder\0";

impl InMemoryGateway {
    pub(super) fn log_with_leases(&self) -> Result<SharedLog, GatewayError> {
        let log = self.compositions.log().filter(|log| log.keeps_pins());
        log.ok_or_else(|| {
            let why = "leases need a cluster: a server of one node has none";
            GatewayError::OperationNotSupported(why.into())
        })
    }

    /// Who asks, as the shard keeps it. The log gets no identity in clear, nor one that
    /// somebody could guess and compare.
    async fn holder(&self, who: &Requester, ns: NamespaceId) -> Result<Holder, GatewayError> {
        let tenant = who.tenant();
        let key = self.name_key(tenant, ns).await?;
        let key =
            key.ok_or_else(|| GatewayError::AuthenticationFailed("tenant mismatch".into()))?;
        // All of a tenant that name nobody are one.
        let named = who.identity().map_or_else(String::new, |who| {
            format!("{}:{}{}", who.issuer.len(), who.issuer, who.subject)
        });
        // Of the tenant, and not of the namespace: it says who, and not where.
        let who = key.token(NamespaceId(uuid::Uuid::nil()), &format!("{HOLDER}{named}"));
        Ok(Holder { tenant, who: who.0 })
    }

    /// The shard that has the file, as far as this node knows.
    fn shard_with(&self, who: &Requester, file: LeasedFile) -> Result<ShardId, GatewayError> {
        let id = CompositionId(file.file);
        let ns = NamespaceId(file.namespace);
        let now = (self.compositions).with_storage_locked(|s| s.file_lookup(id));
        let now = now.map_err(|e| composition_error(&e.into()))?;
        let now = now.filter(|now| now.ns == ns);
        let object = now.ok_or_else(|| composition_missing(id))?.object;
        self.shard_by(&Route {
            tenant: who.tenant(),
            namespace: ns,
            home: object.shard_id,
            key: object.hashed_key,
        })
    }

    async fn lease_asked(
        &self,
        who: &Requester,
        file: LeasedFile,
        call: &LeaseCall,
    ) -> Result<LeaseSaid, GatewayError> {
        let log = self.log_with_leases()?;
        let until = Instant::now() + ASK_WITHIN;
        loop {
            let shard = self.shard_with(who, file)?;
            let said = log.lease_call(shard, call.clone());
            match tokio::time::timeout_at(until.into(), said).await {
                // The file is on its way to another shard.
                Ok(Ok(LeaseSaid::NotHere | LeaseSaid::Is(LeaseAnswer::LookAgain))) => {}
                Ok(Ok(said)) => return Ok(said),
                Ok(Err(e @ LogError::TenantShredded(_))) => {
                    return Err(super::append_error("lease", &e))
                }
                Ok(Err(e)) => {
                    tracing::debug!(shard = %shard.0, error = %e, "lease: asking again");
                }
                Err(_) => break,
            }
            if Instant::now() + PAUSE >= until {
                break;
            }
            tokio::time::sleep(PAUSE).await;
        }
        let why = "the file's shard does not answer about its lease";
        Err(GatewayError::ServiceUnavailable(why.into()))
    }

    /// [`GatewayOps::change_lease`](crate::ops::GatewayOps::change_lease).
    pub(super) async fn lease_changed(
        &self,
        who: &Requester,
        file: LeasedFile,
        id: uuid::Uuid,
        wish: LeaseWish,
    ) -> Result<LeaseSaid, GatewayError> {
        let holder = self.holder(who, NamespaceId(file.namespace)).await?;
        let asked = AskedLease { id, file, holder };
        let change = match wish {
            LeaseWish::Take(ttl_ms) => LeaseChange::Take(asked, ttl_ms),
            LeaseWish::Renew(ttl_ms) => LeaseChange::Renew(asked, ttl_ms),
            LeaseWish::Release => LeaseChange::Release(asked),
        };
        let call = LeaseCall::Change(change);
        match self.lease_asked(who, file, &call).await? {
            said @ (LeaseSaid::Is(_) | LeaseSaid::Draining { .. }) => Ok(said),
            other => Err(GatewayError::Upstream(format!("lease: {other:?}"))),
        }
    }

    /// [`GatewayOps::judge_leases`](crate::ops::GatewayOps::judge_leases). It looks, and
    /// nothing was asked for: whether something was done before, only its caller can know.
    pub(super) async fn leases_judged(
        &self,
        who: &Requester,
        proofs: &[LeaseProof],
    ) -> Result<(), GatewayError> {
        for proof in proofs {
            let look = LeaseCall::Look(vec![*proof]);
            match self.lease_asked(who, proof.file, &look).await? {
                LeaseSaid::Good => {}
                LeaseSaid::Fenced { current } => {
                    return Err(GatewayError::LeaseFenced {
                        current,
                        taken_before: TakenBefore::NotKnown,
                    })
                }
                other => return Err(GatewayError::Upstream(format!("lease: {other:?}"))),
            }
        }
        Ok(())
    }

    /// `I-NG18`: a change that was made is answered again, if its leases are still good. A file
    /// that is gone has none.
    pub(super) async fn made_before(
        &self,
        who: &Requester,
        proofs: &[LeaseProof],
    ) -> Result<(), GatewayError> {
        for proof in proofs {
            match self.leases_judged(who, std::slice::from_ref(proof)).await {
                Ok(()) | Err(GatewayError::NotFound(_)) => {}
                Err(GatewayError::LeaseFenced { current, .. }) => {
                    return Err(GatewayError::LeaseFenced {
                        current,
                        taken_before: TakenBefore::Yes,
                    })
                }
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }
}
