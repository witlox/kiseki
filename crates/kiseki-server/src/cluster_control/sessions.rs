//! ADR-059 D4: short-lived S3 keys. A key is given to whom the tenant's provider vouches
//! for; what it stands for is sealed in its session token, and nothing is stored. A pass for
//! NFS goes the same way ([`super::passes`]).

use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use kiseki_common::ids::OrgId;
use kiseki_common::rights::Requester;
use kiseki_composition::sealing::DeltaCodecError;
use kiseki_control::access_keys::session_key_id;
use kiseki_control::control_audit::{AuditPhase, ControlAuditAction, GATEWAY_ACTOR};
use kiseki_control::idp::session::{Over, Session};
use kiseki_gateway::mem_gateway::rights::NoIdentity;
use kiseki_gateway::s3_identity::{FoundKey, GivenKey, NoKey, NotGiven};
use kiseki_gateway::tenant_key_cache::{read_session, TenantKeyMaterial};

use super::access_keys::S3Keys;
use super::identities::Held;

/// How long a session token may be. Proxies limit headers.
pub(super) const MAX_TOKEN: usize = 4 * 1024;

pub(super) fn unix_seconds() -> u64 {
    let now = SystemTime::now().duration_since(UNIX_EPOCH);
    now.map_or(0, |d| d.as_secs())
}

/// A session for whom the provider vouched, with an id that `named` makes.
pub(super) fn a_session(
    named: impl FnOnce([u8; 18]) -> String,
    held: &Held,
    now: u64,
    seconds: Option<u64>,
) -> Result<Session, NotGiven> {
    let mut random = [0; 18];
    aws_lc_rs::rand::fill(&mut random).map_err(|_| NotGiven::Unavailable)?;
    let vouched = (held.who.clone(), held.under.clone());
    Ok(Session::new(named(random), vouched, now, seconds))
}

impl S3Keys {
    /// The key `id` with the session token `session`.
    pub(super) async fn in_session(
        &self,
        id: &str,
        session: &str,
        now: impl Fn() -> u64,
    ) -> Result<FoundKey, NoKey> {
        let session = Some(session).filter(|text| text.len() <= MAX_TOKEN);
        let (token, tenant) = session.and_then(read_session).ok_or(NoKey::Token)?;
        let open = |keys: &TenantKeyMaterial| {
            let (what, secret) = keys.open_session(&token)?;
            let session: Session = postcard::from_bytes(&what).ok()?;
            (session.key == id).then_some((session, secret))
        };
        let (session, secret) = self.that_counts(tenant, open, now).await?;
        Ok((secret, Requester::identified(tenant, session.who)))
    }

    /// What `open` finds with the keys of `tenant`, if the session in it counts.
    pub(super) async fn that_counts<T>(
        &self,
        tenant: OrgId,
        open: impl FnOnce(&TenantKeyMaterial) -> Option<(Session, T)>,
        now: impl Fn() -> u64,
    ) -> Result<(Session, T), NoKey> {
        // Anybody can write a tenant's id: the keyserver is asked only for one that has
        // providers, and the leader for one that has none here at most once a second.
        if !self.has_providers(tenant).await? {
            self.heard_the_latest().await?;
            if !self.has_providers(tenant).await? {
                return Err(NoKey::Token);
            }
        }
        let keys = self.tenant_keys.tenant(tenant).await.map_err(|e| match e {
            DeltaCodecError::TenantShredded => NoKey::Token,
            e => {
                tracing::warn!(error = %e, "a tenant's keys are not to be had");
                NoKey::Unavailable
            }
        })?;
        let (session, with) = open(&keys).ok_or(NoKey::Token)?;
        // From here on it is one that this cluster made.
        let unavailable = |_| NoKey::Unavailable;
        let providers = self.kept.providers_now(tenant).await.map_err(unavailable)?;
        let mut providers = providers.ok_or(NoKey::Token)?;
        if providers.are_older_than(&session.under) {
            // Another node made it under a change that this one has not heard of.
            self.heard_the_latest().await?;
            let latest = self.kept.providers_now(tenant).await.map_err(unavailable)?;
            providers = latest.ok_or(NoKey::Token)?;
        }
        // After the last wait: it can run out during one.
        match session.counts(&providers, now()) {
            Ok(()) => Ok((session, with)),
            Err(Over::Expired) => Err(NoKey::Expired),
            Err(Over::Ended) => Err(NoKey::Token),
        }
    }

    /// A key for whom `token` names. The caller has heard the latest settings since it was
    /// asked for one.
    pub(super) async fn give_session(
        &self,
        tenant: OrgId,
        token: &str,
        seconds: Option<u64>,
        now: impl Fn() -> u64,
    ) -> Result<GivenKey, NotGiven> {
        let (keys, held) = self.for_whom(tenant, token, &now).await?;
        let session = a_session(session_key_id, &held, now(), seconds)?;
        let what = postcard::to_allocvec(&session).map_err(|_| NotGiven::Unavailable)?;
        let text = keys.seal_session(tenant, &what);
        let text = text.map_err(|_| NotGiven::Unavailable)?;
        if text.len() > MAX_TOKEN {
            return Err(NotGiven::TooLong);
        }
        let (_, secret) = read_session(&text)
            .and_then(|(token, _)| keys.open_session(&token))
            .ok_or(NotGiven::Unavailable)?;
        let action = ControlAuditAction::GiveSessionKey {
            tenant,
            id: session.key.clone(),
            provider: session.who.issuer.clone(),
            signing_key: held.who.key.clone(),
        };
        self.recorded(&action).await?;
        Ok(GivenKey {
            id: session.key,
            secret,
            session: text,
            expires: session.expires,
            who: session.who,
        })
    }

    /// Whom `token` names, and the keys of the tenant, which has not been shredded.
    pub(super) async fn for_whom(
        &self,
        tenant: OrgId,
        token: &str,
        now: impl Fn() -> u64,
    ) -> Result<(Arc<TenantKeyMaterial>, Arc<Held>), NotGiven> {
        // Anybody can write a tenant's id. What is remembered for one is only for those that
        // there are, and so is what the keyserver is asked.
        let has_providers = self.has_providers(tenant).await;
        if !has_providers.map_err(|_| NotGiven::Unavailable)? {
            return Err(NotGiven::Refused);
        }
        // The keys in memory may outlive a shred by their TTL.
        let keys = match self.tenant_keys.key_age(tenant).await {
            Ok(_) => self.tenant_keys.tenant(tenant).await,
            Err(e) => Err(e),
        };
        let unavailable = |e: DeltaCodecError| match e {
            DeltaCodecError::TenantShredded => NotGiven::Refused,
            e => {
                tracing::warn!(error = %e, "a tenant's keys are not to be had");
                NotGiven::Unavailable
            }
        };
        let keys = keys.map_err(unavailable)?;
        // Said to nobody: which tenants there are is not told either.
        let refused = |why| match why {
            NoIdentity::Unavailable => NotGiven::Unavailable,
            NoIdentity::Refused(why) => {
                tracing::info!(tenant = %tenant.0, why, "a token was refused");
                NotGiven::Refused
            }
        };
        let held = self.kept.vouched_for(tenant, token, true, &now).await;
        let held = held.map_err(refused)?;
        Ok((keys, held))
    }

    /// I-A7: record what is given, before anybody has it.
    pub(super) async fn recorded(&self, action: &ControlAuditAction) -> Result<(), NotGiven> {
        let recorded = self
            .audit
            .commit(GATEWAY_ACTOR, action, &AuditPhase::Applied);
        recorded.await.map_err(|e| {
            tracing::warn!(error = %e, "a session was not recorded, so nobody gets it");
            NotGiven::Unavailable
        })
    }

    async fn has_providers(&self, tenant: OrgId) -> Result<bool, NoKey> {
        let state = self.copy.recent(super::current::MAX_AGE).await;
        let state = state.map_err(|_| NoKey::Unavailable)?;
        Ok(state.tenant_providers(tenant).await.is_some())
    }

    pub(super) async fn heard_the_latest(&self) -> Result<(), NoKey> {
        let latest = self.copy.confirm_now().await;
        latest.map_err(|_| NoKey::Unavailable)
    }
}

#[cfg(test)]
mod tests;
